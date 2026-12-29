//! The model's context viewer: the transcript it reads, item by item, for looking at only.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::TryRecvError;

use barehand_core::config::Language;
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
    const ALL: [Self; 5] = [Self::User, Self::Assistant, Self::Call, Self::Result, Self::Note];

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
    tokens: u64,
    preview: String,
    images: usize,
}

/// One body per open or closing row. A closing fold keeps exactly what it painted until rest.
type FullText = HashMap<usize, Body>;

#[derive(Debug, PartialEq, Eq)]
enum Body {
    Loading,
    Text(String),
    Failed,
}

/// What the worker read from a session's transcript.
struct Readout {
    items: Vec<ContextItem>,
    full: FullText,
    tokens: u64,
    path: PathBuf,
    /// Why nothing could be read, already worded for the panel.
    error: Option<String>,
}

#[derive(Default)]
pub(crate) struct ContextState {
    session: Option<PathBuf>,
    pub(crate) needs_refresh: bool,
    items: Vec<ContextItem>,
    expanded: HashSet<usize>,
    full: FullText,
    tokens: u64,
    transcript_path: Option<PathBuf>,
    error: Option<String>,
    slot: background::Slot<Readout>,
    full_worker: Option<background::Worker<FullText>>,
}

impl ContextState {
    /// Mark this viewer stale; the next frame rereads the transcript on the worker.
    pub(crate) fn request_refresh(&mut self) {
        self.needs_refresh = true;
    }

    /// The transcript changed outside the viewer (a turn finished, a turn was rewound): drop the
    /// loaded items, previews and full-text bodies and ask the next frame to reread the file on
    /// the worker. The workbench only queues that read while the Context tab is open, so a
    /// hidden panel simply stays dirty until it is shown. Rows that are still expanded load
    /// their text again from the new transcript; replacing the slots drops stale answers.
    /// `request_refresh` is the lighter alternative: it keeps the current rows visible until the
    /// next read lands and replaces them (and clears the full-text bodies) then.
    pub(crate) fn transcript_changed(&mut self) {
        if self.session.is_none() {
            return;
        }
        self.slot = background::Slot::empty();
        self.cancel_full();
        self.items.clear();
        self.full.clear();
        self.tokens = 0;
        self.error = None;
        self.needs_refresh = true;
    }

    /// Point the viewer at this conversation. Only a real change resets it.
    pub(crate) fn set_context(&mut self, session: Option<&Path>) {
        if session == self.session.as_deref() {
            return;
        }
        self.cancel_full();
        *self = Self {
            session: session.map(Path::to_path_buf),
            needs_refresh: true,
            full_worker: self.full_worker.take(),
            ..Self::default()
        };
    }

    fn cancel_full(&self) {
        // The JSON parser cannot be interrupted. Retain the cancelled worker
        // until it exits so fast navigation never stacks independent parses.
        if let Some(worker) = &self.full_worker {
            worker.cancel();
        }
    }

    /// Read the transcript on the workbench worker.
    pub(crate) fn request(&mut self, queue: &mut background::Queue, language: Language) {
        let Some(session) = self.session.clone() else {
            self.error = Some(
                t(
                    language,
                    "Start or reopen a conversation to look inside its context.",
                    "请先开始或重新打开一个对话，再查看它的上下文。",
                )
                .to_owned(),
            );
            return;
        };
        let land = self.slot.fill();
        let expanded = self.expanded.clone();
        queue.push(Box::new(move || {
            land(read_transcript(&session, language, &expanded));
        }));
    }

    /// One parse for all newly expanded rows. A pending overview already includes open rows.
    /// Runs on its own worker rather than the shared drawer queue: re-reading a large
    /// `transcript.json` for one expanded row must not stall Git, Files or Changes reads.
    pub(crate) fn request_full(&mut self, ctx: &egui::Context) {
        if self.slot.pending() || self.full_worker.is_some() || self.expanded.is_empty() {
            return;
        }
        let Some(session) = &self.session else { return };
        let mut indices = Vec::new();
        for &index in &self.expanded {
            if !matches!(self.full.get(&index), Some(Body::Text(_) | Body::Failed)) {
                indices.push(index);
                self.full.insert(index, Body::Loading);
            }
        }
        if indices.is_empty() {
            return;
        }
        let path = session.join("transcript.json");
        match background::Worker::spawn(ctx, "barehand-context-full", move |cancel, sender| {
            if cancel.is_cancelled() {
                return;
            }
            let doc = transcript::load(&path).ok();
            let mut full = FullText::with_capacity(indices.len());
            for index in indices {
                if cancel.is_cancelled() {
                    return;
                }
                let item = doc.as_ref().and_then(|doc| doc.items.get(index));
                full.insert(
                    index,
                    item.map_or(Body::Failed, |item| Body::Text(item_text(item).into_owned())),
                );
            }
            let _ = sender.send(full);
        }) {
            Ok(worker) => self.full_worker = Some(worker),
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

    /// Publish the readout the worker stored, if one arrived. Called once per frame first.
    pub(crate) fn collect(&mut self) {
        if let Some(readout) = self.slot.take() {
            self.cancel_full();
            self.expanded.retain(|index| *index < readout.items.len());
            self.full = readout.full;
            self.full.retain(|index, _| self.expanded.contains(index));
            self.items = readout.items;
            self.tokens = readout.tokens;
            self.transcript_path = Some(readout.path);
            self.error = readout.error;
        }
        if let Some(worker) = &self.full_worker {
            let result = worker.try_recv();
            if matches!(result, Err(TryRecvError::Empty)) {
                return;
            }
            if !worker.cancelled() {
                match result {
                    Ok(rows) => self
                        .full
                        .extend(rows.into_iter().filter(|(index, _)| self.expanded.contains(index))),
                    Err(_) => self.fail_loading(),
                }
            }
            self.full_worker = None;
        }
    }
}

/// Read and summarize one transcript. Each item is summarized once, here, never per frame.
fn read_transcript(session: &Path, language: Language, expanded: &HashSet<usize>) -> Readout {
    let path = session.join("transcript.json");
    let empty = |error: String| Readout {
        items: Vec::new(),
        full: FullText::new(),
        tokens: 0,
        path: path.clone(),
        error: Some(error),
    };
    match transcript::load(&path) {
        Ok(doc) => {
            let mut full = FullText::with_capacity(expanded.len());
            let mut total = transcript::TokenEstimate::default();
            let items = doc
                .items
                .iter()
                .enumerate()
                .map(|(index, item)| {
                    let text = item_text(item);
                    let estimate = transcript::token_estimate(std::slice::from_ref(item));
                    total += estimate;
                    let summary = summarize_item(item, &text, estimate.tokens());
                    if expanded.contains(&index) {
                        full.insert(index, Body::Text(text.into_owned()));
                    }
                    summary
                })
                .collect();
            Readout {
                tokens: total.tokens(),
                items,
                full,
                path,
                error: None,
            }
        }
        Err(barehand_core::Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => empty(
            t(
                language,
                "The transcript has not been written yet.",
                "对话记录尚未写入。",
            )
            .into(),
        ),
        Err(error) => empty(match language {
            Language::Chinese => format!("无法读取对话记录：{error}"),
            Language::English => format!("The transcript could not be read: {error}"),
        }),
    }
}

/// The full text one transcript item contributes. Classification and preview are separate so the
/// overview never has to keep this text; only an expanded row asks for it again on the worker.
fn item_text(item: &Value) -> Cow<'_, str> {
    match item.get("type").and_then(Value::as_str) {
        Some("function_call") => {
            let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
            let args = item.get("arguments").and_then(Value::as_str).unwrap_or_default();
            let parsed = serde_json::from_str::<Value>(args).ok();
            let command = parsed
                .as_ref()
                .and_then(|value| value.get("command"))
                .and_then(Value::as_str)
                .unwrap_or(args);
            format!("{name} {command}").into()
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
    summarize_item(
        item,
        &item_text(item),
        transcript::estimate_tokens(std::slice::from_ref(item)),
    )
}

fn summarize_item(item: &Value, text: &str, tokens: u64) -> ContextItem {
    let object = item.as_object();
    let typ = object
        .and_then(|object| object.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let role = object
        .and_then(|object| object.get("role"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut kind = if typ == "function_call" {
        Kind::Call
    } else if typ == "function_call_output" {
        Kind::Result
    } else if role == "user" {
        Kind::User
    } else if role == "assistant" {
        Kind::Assistant
    } else {
        Kind::Note
    };
    let preview: String = crate::compact_chars(text).take(160).collect();
    if kind == Kind::User && preview.starts_with(transcript::NOTE_PREFIX) {
        kind = Kind::Note;
    }
    ContextItem {
        kind,
        tokens,
        preview,
        images: transcript::image_parts(item).count(),
    }
}

pub(crate) fn draw(
    ui: &mut Ui,
    icons: &mut IconCache,
    state: &mut ContextState,
    session: Option<&Path>,
    window: Option<u32>,
    palette: Palette,
    language: Language,
) {
    state.set_context(session);
    let width = (ui.available_width() - 36.0).max(0.0);
    let head = workbench_header::Header {
        site: "context",
        title: t(language, "The model's context", "模型上下文"),
        leading_icon: None,
        subtitle: None,
        text_action: state
            .transcript_path
            .as_ref()
            .map(|_| t(language, "Copy path", "复制路径")),
        icon: "refresh",
        tooltip: t(language, "Refresh", "刷新"),
    }
    .draw(ui, icons, palette);
    if head.text_clicked
        && let Some(path) = &state.transcript_path
    {
        ui.ctx().copy_text(path.display().to_string());
    }
    if head.icon.clicked() {
        state.request_refresh();
    }
    if let Some(error) = &state.error {
        paragraph(ui, width, error, palette.muted, 12.5, palette);
        return;
    }
    let count = state.items.len();
    let window = window.map(|window| format_tokens(u64::from(window)));
    let (window_en, window_zh) = match &window {
        Some(window) => (format!(" of {window}"), format!("，共 {window}")),
        None => (String::new(), String::new()),
    };
    let lede = match language {
        Language::Chinese => format!(
            "{} 项，约 {} 个 token{}。这是模型每一步都会读取并自行编辑的记录：不再需要的内容会被它裁掉。此处不会做任何修改。",
            count,
            format_tokens(state.tokens),
            window_zh
        ),
        Language::English => format!(
            "{} {}, about {} tokens{}. This is the transcript the model reads on every step and edits itself: when something is no longer needed, it cuts it out. Nothing here changes it.",
            count,
            if count == 1 { "item" } else { "items" },
            format_tokens(state.tokens),
            window_en
        ),
    };
    paragraph(ui, width, &lede, palette.soft, 12.5, palette);
    ui.add_space(12.0);
    if state.items.is_empty() {
        paragraph(
            ui,
            width,
            t(language, "The transcript is empty.", "对话记录为空。"),
            palette.muted,
            12.5,
            palette,
        );
        return;
    }
    draw_strip(ui, &state.items, width, palette);
    ui.add_space(8.0);
    draw_legend(ui, &state.items, palette, language);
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
    // The drawer's scroll area already ends every page with its own 24 px bottom inset.
}

fn paragraph(ui: &mut Ui, width: f32, text: &str, color: Color32, size: f32, palette: Palette) {
    // A top-down row as tall as the text itself: `ui.horizontal` would reserve the theme's 34 px
    // interact height, leaving 16 px of blank under a one-line paragraph.
    let galley = layout_text(
        ui.ctx(),
        text,
        FontId::new(size, fonts::regular()),
        color,
        width,
        Some(size * 1.55),
    );
    let height = galley.size().y.max(size * 1.55);
    let (row, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), height), Sense::hover());
    ui.painter()
        .galley(Pos2::new(row.left() + 18.0, row.top()), galley, Color32::PLACEHOLDER);
    let _ = palette;
}

fn draw_strip(ui: &mut Ui, items: &[ContextItem], width: f32, palette: Palette) {
    let total = items.iter().map(|item| item.tokens.max(1)).sum::<u64>().max(1);
    // The 12 px track is its own row; a horizontal wrapper would make the row 34 px tall and open
    // 22 px of empty space between the lede and the legend.
    let (row, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 12.0), Sense::hover());
    let rect = Rect::from_min_size(Pos2::new(row.left() + 18.0, row.top()), Vec2::new(width, 12.0));
    let painter = ui.painter().clone();
    painter.rect_filled(rect, 6.0, palette.side);
    let mut x = rect.left();
    for group in items.chunk_by(|a, b| items.len() > 160 && a.kind == b.kind) {
        let kind = group[0].kind;
        let weight = group.iter().map(|item| item.tokens.max(1)).sum::<u64>();
        let segment = rect.width() * weight as f32 / total as f32;
        let fill = Rect::from_min_size(
            Pos2::new(x, rect.top()),
            Vec2::new((segment - 1.0).max(0.5), rect.height()),
        );
        painter.rect_filled(fill, 3.0, kind.color());
        x += segment;
    }
}

fn draw_legend(ui: &mut Ui, items: &[ContextItem], palette: Palette, language: Language) {
    let mut sums = [0u64; 5];
    for item in items {
        let index = Kind::ALL.iter().position(|kind| *kind == item.kind).unwrap_or(4);
        sums[index] = sums[index].saturating_add(item.tokens.max(1));
    }
    // Commands and their outputs are two halves of one tool interaction. Keeping them as
    // separate legend items pushes the legend onto a second line; one `Tool a · b` group (with the
    // call/result dots side by side) keeps the whole legend on one line and reads as a pair.
    let mut groups: Vec<(Vec<Color32>, String)> = Vec::new();
    for index in [0usize, 1usize] {
        if sums[index] > 0 {
            let kind = Kind::ALL[index];
            groups.push((
                vec![kind.color()],
                format!("{} {}", kind.label(language), format_tokens(sums[index])),
            ));
        }
    }
    if sums[2] > 0 || sums[3] > 0 {
        groups.push((
            vec![Kind::Call.color(), Kind::Result.color()],
            format!(
                "{} {} \u{b7} {}",
                t(language, "Tool", "工具"),
                format_tokens(sums[2]),
                format_tokens(sums[3])
            ),
        ));
    }
    if sums[4] > 0 {
        groups.push((
            vec![Kind::Note.color()],
            format!("{} {}", Kind::Note.label(language), format_tokens(sums[4])),
        ));
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(18.0);
        for (dots, label) in groups {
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
            let painter = ui.painter().clone();
            for (index, color) in dots.into_iter().enumerate() {
                painter.circle_filled(
                    Pos2::new(rect.left() + 5.0 + index as f32 * dot_pitch, rect.center().y),
                    3.0,
                    color,
                );
            }
            // Dots and labels share the row's optical midline: the label's main body (ink top to
            // baseline) is centred on the same axis as the dots, so descenders hang below instead
            // of lifting one label above its neighbours.
            widgets::paint_galley_midline_centered(&painter, rect.left() + label_x, rect.center().y, galley);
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
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(18.0);
        // The heading box matches the 28 px data rows, so both share one horizontal centre rather
        // than the heading floating 2 px above the first row.
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 28.0), Sense::hover());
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
    });
    let slot_width = ui.available_width();
    let clip = ui.clip_rect();
    let flush_skipped = |ui: &mut Ui, skipped: &mut usize| {
        if *skipped > 0 {
            ui.allocate_space(Vec2::new(slot_width, *skipped as f32 * 28.0));
            *skipped = 0;
        }
    };
    let mut skipped = 0usize;
    let mut index = 0usize;
    while index < items.len() {
        let item = &items[index];
        let was_expanded = expanded.contains(&index);
        // Rows that are neither open nor mid-close occupy an exact 28 px slot and `fold_body`
        // paints nothing for them; offscreen runs advance the cursor in one allocation.
        if !was_expanded && !full.contains_key(&index) {
            let row_top = ui.cursor().top() + skipped as f32 * 28.0;
            if row_top + 28.0 <= clip.top() || row_top >= clip.bottom() {
                skipped += 1;
                index += 1;
                continue;
            }
        }
        flush_skipped(ui, &mut skipped);
        let (slot, _) = ui.allocate_exact_size(Vec2::new(slot_width, 28.0), Sense::hover());
        let row = Rect::from_min_size(Pos2::new(slot.left() + 18.0, slot.top()), Vec2::new(width, 28.0));
        let row_id = ui.make_persistent_id(("context-row", index));
        let response = ui
            .interact(row, row_id, Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand);
        let painter = ui.painter();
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
                &format_tokens(item.tokens),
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
            let preview = if item.images > 0 {
                Cow::Owned(match language {
                    Language::Chinese => format!("{}  [{} 张图片]", item.preview, item.images),
                    Language::English => format!(
                        "{}  [{} image{}]",
                        item.preview,
                        item.images,
                        if item.images == 1 { "" } else { "s" }
                    ),
                })
            } else {
                Cow::Borrowed(item.preview.as_str())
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
            Id::unique(("context-row-body", index)),
            expanded.contains(&index),
            width,
            0.0,
            true,
            |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    ui.add_space(18.0);
                    ui.scope(|ui| {
                        ui.set_width(width);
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
                            None => (item.preview.as_str(), false),
                        };
                        ui.add(
                            egui::Label::new(egui::RichText::new(body).size(12.0).color(if loading_line {
                                palette.faint
                            } else {
                                palette.muted
                            }))
                            .wrap()
                            .selectable(!loading_line),
                        );
                    });
                });
                ui.add_space(8.0);
            },
        );
        if painted.is_none() {
            full.remove(&index);
        }
        index += 1;
    }
    flush_skipped(ui, &mut skipped);
    ui.spacing_mut().item_spacing.y = previous_spacing_y;
}

#[cfg(test)]
mod tests {
    use super::*;
    use barehand_core::transcript::TranscriptDocument;
    use serde_json::json;

    #[test]
    fn context_action_measurement_keeps_the_complete_copy_label() {
        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(170.0);
            workbench_header::Header {
                site: "context-test",
                title: "The model's context",
                leading_icon: None,
                subtitle: None,
                text_action: Some("Copy path"),
                icon: "refresh",
                tooltip: "Refresh",
            }
            .draw(ui, &mut IconCache::new(), Palette::dark());
        });
        let labels: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| {
                if let egui::Shape::Text(text) = &shape.shape {
                    Some(&text.galley)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(labels.len(), 2);
        assert_eq!(labels[1].text(), "Copy path");
        assert!(!labels[1].elided);
        output.textures_delta.clear();
    }

    #[test]
    fn context_header_puts_the_icon_refresh_to_the_right_of_copy_path() {
        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        for width in [520.0, 170.0] {
            let mut icons = IconCache::new();
            let mut state = ContextState {
                transcript_path: Some(PathBuf::from(r"C:\tmp\transcript.json")),
                ..ContextState::default()
            };
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.set_width(width);
                draw(
                    ui,
                    &mut icons,
                    &mut state,
                    None,
                    None,
                    Palette::dark(),
                    Language::English,
                );
            });
            let mut copy = None;
            let mut refresh_text = false;
            let mut icon_bounds = None;
            for shape in &output.shapes {
                match &shape.shape {
                    egui::Shape::Text(text) => {
                        if text.galley.text() == "Copy path" {
                            copy = Some(text.pos.x + text.galley.size().x);
                        }
                        if text.galley.text() == "Refresh" {
                            refresh_text = true;
                        }
                    }
                    egui::Shape::Mesh(mesh) => {
                        let bounds = mesh.vertices.iter().fold(Rect::NOTHING, |bounds, vertex| {
                            bounds.union(Rect::from_min_max(vertex.pos, vertex.pos))
                        });
                        icon_bounds = Some(icon_bounds.map_or(bounds, |current: Rect| current.union(bounds)));
                    }
                    _ => {}
                }
            }
            let copy_right = copy.unwrap_or_else(|| panic!("no Copy path label at width {width}"));
            let icon = icon_bounds.unwrap_or_else(|| panic!("no refresh icon at width {width}"));
            assert!(!refresh_text, "Refresh must not be a text label at width {width}");
            assert!(
                icon.left() >= copy_right,
                "refresh icon {icon:?} sits left of the Copy path label ending at {copy_right} (width {width})"
            );
            assert!(
                icon.width() <= 16.0 && icon.height() <= 16.0,
                "refresh icon should be a small glyph, got {icon:?}"
            );
            output.textures_delta.clear();
        }
    }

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
                    let id = ui.make_persistent_id(("context-row", 0usize));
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
                kind,
                tokens,
                preview: String::new(),
                images: 0,
            });
        }
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(420.0);
            draw_legend(ui, &items, Palette::dark(), Language::English);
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
            kind,
            tokens,
            preview: String::new(),
            images: 0,
        })
        .collect();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(420.0);
            draw_legend(ui, &items, Palette::dark(), Language::English);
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
    fn the_viewer_loads_a_transcript_and_counts_tokens() {
        let root = crate::test_support::temp_dir("context-view");
        let doc = TranscriptDocument::new(vec![
            transcript::system_message("instructions"),
            transcript::user_message("hello", &[]),
            transcript::assistant_message("hi"),
        ]);
        transcript::save(&root.join("transcript.json"), &doc).unwrap();
        let readout = read_transcript(&root, Language::English, &HashSet::from([0, 2]));
        assert!(readout.error.is_none(), "{:?}", readout.error);
        assert_eq!(readout.items.len(), 3);
        assert_eq!(readout.tokens, transcript::estimate_tokens(&doc.items));
        assert_eq!(readout.full.len(), 2);
        assert_eq!(readout.full[&0], Body::Text("instructions".into()));
        assert_eq!(readout.full[&2], Body::Text("hi".into()));
        let [note, user, assistant] = &readout.items[..] else {
            panic!("three items");
        };
        assert!(note.kind == Kind::Note);
        assert!(user.kind == Kind::User);
        assert!(assistant.kind == Kind::Assistant);
        assert_eq!(readout.path, root.join("transcript.json"));
        let _ = std::fs::remove_dir_all(root);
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
        let (wake, _woken) = std::sync::mpsc::channel();
        let mut queue = background::Queue::start(std::sync::Arc::new(move || {
            let _ = wake.send(());
        }))
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut state = ContextState::default();
        state.set_context(Some(&root));
        state.request(&mut queue, Language::English);
        while state.items.is_empty() && std::time::Instant::now() < deadline {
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
        assert_eq!(state.full[&0], Body::Text(long));
        assert!(!state.full.contains_key(&1), "a collapsed row is not loaded");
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
    fn a_short_row_keeps_the_lazy_full_text_lifecycle() {
        let root = crate::test_support::temp_dir("context-short-lazy");
        let message = "hi";
        let document = TranscriptDocument::new(vec![transcript::user_message(message, &[])]);
        transcript::save(&root.join("transcript.json"), &document).unwrap();
        let (wake, _woken) = std::sync::mpsc::channel();
        let mut queue = background::Queue::start(std::sync::Arc::new(move || {
            let _ = wake.send(());
        }))
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut state = ContextState::default();
        state.set_context(Some(&root));
        state.request(&mut queue, Language::English);
        while state.items.is_empty() && std::time::Instant::now() < deadline {
            state.collect();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(state.items.len(), 1);
        assert_eq!(state.items[0].preview, message);
        assert!(state.full.is_empty(), "a closed short row keeps only its preview");
        state.expanded.insert(0);
        state.request_full(&egui::Context::default());
        assert_eq!(
            state.full[&0],
            Body::Loading,
            "an open short row still asks for its full text"
        );
        while state.full[&0] == Body::Loading && std::time::Instant::now() < deadline {
            state.collect();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(state.full[&0], Body::Text(message.into()));
        state.set_context(None);
        assert!(state.full.is_empty() && state.full_worker.is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn context_header_keeps_the_compact_top_inset_and_following_gap() {
        let ctx = egui::Context::default();
        barehand_ui::fonts::install(&ctx);
        let mut icons = IconCache::new();
        let mut state = ContextState::default();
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
                    None,
                    Palette::dark(),
                    Language::English,
                );
            },
        );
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
        output.textures_delta.clear();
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
                None,
                Some(200_000),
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
        let items = vec![
            summarize(&json!({"role":"assistant", "content":[
                {"type":"output_text", "text":"the full body text ".repeat(12)}
            ]})),
            summarize(&json!({"role":"assistant", "content":[
                {"type":"output_text", "text":"second row ".repeat(6)}
            ]})),
        ];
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
    fn transcript_changed_invalidates_items_and_asks_for_a_new_read() {
        let root = crate::test_support::temp_dir("context-invalidate");
        let document = TranscriptDocument::new(vec![
            transcript::user_message("hello", &[]),
            transcript::assistant_message("hi"),
        ]);
        transcript::save(&root.join("transcript.json"), &document).unwrap();
        let readout = read_transcript(&root, Language::English, &HashSet::new());
        let mut state = ContextState::default();
        state.set_context(Some(&root));
        let land = state.slot.fill();
        land(readout);
        state.expanded.insert(0);
        state.collect();
        assert_eq!(state.items.len(), 2);
        assert!(state.tokens > 0);
        state.needs_refresh = false;
        state.full.insert(0, Body::Text("full".into()));
        let (start, wait) = std::sync::mpsc::channel();
        state.full_worker = Some(
            background::Worker::spawn(&egui::Context::default(), "stale-full", move |_, tx| {
                wait.recv().unwrap();
                let _ = tx.send(HashMap::from([(0, Body::Text("outdated".into()))]));
            })
            .unwrap(),
        );

        state.transcript_changed();
        assert!(state.needs_refresh, "the next frame must reread the transcript");
        assert!(
            state.items.is_empty() && state.tokens == 0,
            "stale items are dropped at once"
        );
        assert!(state.full_worker.as_ref().unwrap().cancelled());
        start.send(()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while state.full_worker.is_some() {
            state.collect();
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert!(state.full.is_empty());
        assert!(
            state.expanded.contains(&0),
            "open rows stay open and refill on the next read"
        );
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
        let fold = Id::unique(("context-row-body", 0usize)).with("progress");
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
