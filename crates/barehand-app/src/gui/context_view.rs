//! The model's context viewer: the transcript it reads, item by item, for looking at only.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use barehand_core::config::Language;
use barehand_core::transcript;
use barehand_ui::fonts;
use barehand_ui::icons::IconCache;
use barehand_ui::theme::Palette;
use barehand_ui::widgets::{self, layout_text};
use egui::{Color32, CursorIcon, FontId, Pos2, Rect, Sense, Ui, Vec2};
use serde_json::Value;

use crate::gui::background;
use crate::gui::i18n::t;
use super::workbench_header;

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

/// Full text for rows the person actually opened. The overview keeps every row's preview and
/// token count; only an expanded row pays for its complete text, and collapsing it releases that
/// text again. Reads run one at a time on the workbench worker, so opening the viewer or a long
/// transcript never loads anything the person cannot see.
#[derive(Default)]
struct FullText {
    loaded: HashMap<usize, String>,
    failed: HashSet<usize>,
    loading: Option<usize>,
}

impl FullText {
    fn forget(&mut self, index: usize) {
        self.loaded.remove(&index);
        self.failed.remove(&index);
        if self.loading == Some(index) {
            self.loading = None;
        }
    }

    fn clear(&mut self) {
        self.loaded.clear();
        self.failed.clear();
        self.loading = None;
    }

    fn requested(&self, index: usize) -> bool {
        self.loaded.contains_key(&index) || self.failed.contains(&index)
    }
}

/// What the worker read from a session's transcript.
struct Readout {
    items: Vec<ContextItem>,
    tokens: u64,
    path: PathBuf,
    /// Why nothing could be read, already worded for the panel.
    error: Option<String>,
}

pub(crate) struct ContextState {
    session: Option<PathBuf>,
    pub(crate) needs_refresh: bool,
    items: Vec<ContextItem>,
    expanded: HashSet<usize>,
    full: FullText,
    tokens: u64,
    transcript_path: Option<PathBuf>,
    error: Option<String>,
    /// Where a queued read stores its readout; empty while nothing is running.
    slot: background::Slot<Result<Readout, String>>,
    /// A single expanded-row full-text read, tagged with the transcript generation it read.
    full_slot: background::Slot<(u64, usize, Option<String>)>,
    /// Bumped whenever the item list is replaced, so an older full-text answer is discarded.
    generation: u64,
}

impl Default for ContextState {
    fn default() -> Self {
        Self {
            session: None,
            needs_refresh: false,
            items: Vec::new(),
            expanded: HashSet::new(),
            full: FullText::default(),
            tokens: 0,
            transcript_path: None,
            error: None,
            slot: background::Slot::empty(),
            full_slot: background::Slot::empty(),
            generation: 0,
        }
    }
}

impl ContextState {
    /// Mark this viewer stale; the next frame rereads the transcript on the worker.
    pub(crate) fn request_refresh(&mut self) {
        self.needs_refresh = true;
    }

    /// Point the viewer at this conversation. Only a real change resets it.
    pub(crate) fn set_context(&mut self, session: Option<&Path>) {
        if session == self.session.as_deref() {
            return;
        }
        self.session = session.map(Path::to_path_buf);
        self.slot = background::Slot::empty();
        self.full_slot = background::Slot::empty();
        self.items.clear();
        self.expanded.clear();
        self.full.clear();
        self.generation = self.generation.wrapping_add(1);
        self.tokens = 0;
        self.transcript_path = None;
        self.error = None;
        self.request_refresh();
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
        queue.push(Box::new(move || {
            land(Ok(read_transcript(session, language)));
        }));
    }

    /// Queue the full text of the first expanded row that does not have it yet. At most one read
    /// is in flight; later expanded rows are served on later frames, and collapsed rows are never
    /// requested or stored.
    pub(crate) fn request_full(&mut self, queue: &mut background::Queue) {
        if self.full.loading.is_some() {
            return;
        }
        let Some(index) = self
            .expanded
            .iter()
            .copied()
            .filter(|index| !self.full.requested(*index))
            .min()
        else {
            return;
        };
        let Some(session) = self.session.clone() else {
            return;
        };
        let generation = self.generation;
        let land = self.full_slot.fill();
        queue.push(Box::new(move || {
            let path = session.join("transcript.json");
            let text = transcript::load(&path)
                .ok()
                .and_then(|document| document.items.get(index).map(item_text));
            land((generation, index, text));
        }));
        self.full.loading = Some(index);
    }

    /// Publish the readout the worker stored, if one arrived. Called once per frame first.
    pub(crate) fn collect(&mut self) {
        if let Some((generation, index, text)) = self.full_slot.take()
            && generation == self.generation
            && self.full.loading == Some(index)
        {
            self.full.loading = None;
            if self.expanded.contains(&index) {
                match text {
                    Some(text) => {
                        self.full.loaded.insert(index, text);
                    }
                    None => {
                        self.full.failed.insert(index);
                    }
                }
            }
        }
        match self.slot.take() {
            Some(Ok(readout)) => {
                // A refreshed transcript can change any index. Keep open rows open, but drop
                // their bodies so request_full refills them from the new transcript.
                self.full.clear();
                self.generation = self.generation.wrapping_add(1);
                self.expanded.retain(|index| *index < readout.items.len());
                self.items = readout.items;
                self.tokens = readout.tokens;
                self.transcript_path = Some(readout.path);
                self.error = readout.error;
            }
            Some(Err(error)) => self.error = Some(error),
            None => {}
        }
    }
}

/// Read and summarize one transcript. Each item is summarized once, here, never per frame.
fn read_transcript(session: PathBuf, language: Language) -> Readout {
    let path = session.join("transcript.json");
    let empty = |error: String| Readout {
        items: Vec::new(),
        tokens: 0,
        path: path.clone(),
        error: Some(error),
    };
    if !path.is_file() {
        return empty(
            t(
                language,
                "The transcript has not been written yet.",
                "对话记录尚未写入。",
            )
            .to_owned(),
        );
    }
    match transcript::load(&path) {
        Ok(doc) => {
            let items: Vec<ContextItem> = doc.items.iter().map(summarize).collect();
            Readout {
                tokens: items.iter().map(|item| item.tokens).sum(),
                items,
                path,
                error: None,
            }
        }
        Err(error) => empty(match language {
            Language::Chinese => format!("无法读取对话记录：{error}"),
            Language::English => format!("The transcript could not be read: {error}"),
        }),
    }
}

/// The full text one transcript item contributes. Classification and preview are separate so the
/// overview never has to keep this text; only an expanded row asks for it again on the worker.
fn item_text(item: &Value) -> String {
    let object = item.as_object();
    let typ = object
        .and_then(|object| object.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if typ == "function_call" {
        let name = object
            .and_then(|object| object.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let arguments = object
            .and_then(|object| object.get("arguments"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let command = serde_json::from_str::<Value>(arguments)
            .ok()
            .and_then(|value| value.get("command").and_then(Value::as_str).map(str::to_owned));
        format!("{name} {}", command.unwrap_or_else(|| arguments.to_owned()))
    } else if typ == "function_call_output" {
        object
            .and_then(|object| object.get("output"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    } else {
        transcript::text_of(item)
    }
}

/// Rough token count of one item: four characters per token, or the UTF-8 size for text, so
/// no item is serialized again just to measure it.
fn token_estimate(text: &str) -> u64 {
    (text.len() as u64).div_ceil(4)
}

fn summarize(item: &Value) -> ContextItem {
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
    let text = item_text(item);
    let preview: String = text
        .split_whitespace()
        .enumerate()
        .flat_map(|(index, word)| (index > 0).then_some(' ').into_iter().chain(word.chars()))
        .take(160)
        .collect();
    if kind == Kind::User && preview.starts_with("[harness]") {
        kind = Kind::Note;
    }
    let tokens = token_estimate(&text);
    ContextItem {
        kind,
        tokens,
        preview,
        images: transcript::images_of(item).len(),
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
        title: t(language, "The model's context", "模型上下文"),
        leading_icon: None,
        subtitle: None,
        text_action: state.transcript_path.as_ref().map(|_| t(language, "Copy path", "复制路径")),
        icon: "refresh",
        tooltip: t(language, "Refresh", "刷新"),
    }.draw(ui, icons, palette);
    if head.text_clicked && let Some(path) = &state.transcript_path {
        ui.ctx().copy_text(path.display().to_string());
    }
    if head.icon.clicked() {
        state.needs_refresh = true;
    }
    if let Some(error) = &state.error {
        paragraph(ui, width, error, palette.muted, 12.5, palette);
        return;
    }
    let count = state.items.len();
    let window = window.map(|window| format!(" of {}", format_tokens(u64::from(window))));
    let lede = match language {
        Language::Chinese => format!(
            "{} 项，约 {} 个 token{}。这是模型每一步都会读取并自行编辑的记录：不再需要的内容会被它裁掉。此处不会做任何修改。",
            count,
            format_tokens(state.tokens),
            window.as_deref().unwrap_or("")
        ),
        Language::English => format!(
            "{} {}, about {} tokens{}. This is the transcript the model reads on every step and edits itself: when something is no longer needed, it cuts it out. Nothing here changes it.",
            count,
            if count == 1 { "item" } else { "items" },
            format_tokens(state.tokens),
            window.as_deref().unwrap_or("")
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
    ui.add_space(24.0);
}

fn paragraph(ui: &mut Ui, width: f32, text: &str, color: Color32, size: f32, palette: Palette) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(18.0);
        let galley = layout_text(
            ui.ctx(),
            text,
            FontId::new(size, fonts::regular()),
            color,
            width,
            Some(size * 1.55),
        );
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, galley.size().y.max(size * 1.55)), Sense::hover());
        ui.painter().galley(rect.min, galley, Color32::PLACEHOLDER);
    });
    let _ = palette;
}

fn draw_strip(ui: &mut Ui, items: &[ContextItem], width: f32, palette: Palette) {
    let total = items.iter().map(|item| item.tokens.max(1)).sum::<u64>().max(1);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(18.0);
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 12.0), Sense::hover());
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
    });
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

/// Reserve the disclosure gutter first, then fit all three columns inside the actual row.
fn table_columns(width: f32) -> [f32; 3] {
    let content = (width - 22.0).max(0.0);
    let scale = (content / 250.0).min(1.0);
    let kind = 92.0 * scale;
    let tokens = 78.0 * scale;
    [kind, tokens, (content - kind - tokens).max(0.0)]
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
    let [kind_width, token_width, preview_width] = table_columns(width);
    let previous_spacing_y = ui.spacing().item_spacing.y;
    ui.spacing_mut().item_spacing.y = 0.0;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(18.0);
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 24.0), Sense::hover());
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
                (column - 6.0).max(0.0),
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
    for (index, item) in items.iter().enumerate() {
        let was_expanded = expanded.contains(&index);
        let row_id = ui.make_persistent_id(("context-row", index));
        let mut toggle = false;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.add_space(18.0);
            let (row, _) = ui.allocate_exact_size(Vec2::new(width, 28.0), Sense::hover());
            // Every item opens, whatever its length: the disclosure is the consistent affordance
            // for inspecting, selecting and copying its complete text.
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
                    (kind_width - 6.0).max(0.0),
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
                    (token_width - 6.0).max(0.0),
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
                    std::borrow::Cow::Owned(format!(
                        "{}  [{} image{}]",
                        item.preview,
                        item.images,
                        if item.images == 1 { "" } else { "s" }
                    ))
                } else {
                    std::borrow::Cow::Borrowed(item.preview.as_str())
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
            toggle = response.clicked();
        });
        if toggle {
            if was_expanded {
                expanded.remove(&index);
                full.forget(index);
            } else {
                expanded.insert(index);
            }
        }
        if expanded.contains(&index) {
            let loaded = full.loaded.get(&index).map(String::as_str);
            let loading = full.loading == Some(index);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.add_space(18.0);
                ui.scope(|ui| {
                    ui.set_width(width);
                    if let Some(text) = loaded {
                        ui.add(
                            egui::Label::new(egui::RichText::new(text).size(12.0).color(palette.muted))
                                .wrap()
                                .selectable(true),
                        );
                    } else if loading {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(t(language, "Loading the full text…", "正在加载全文…"))
                                    .size(12.0)
                                    .color(palette.faint),
                            )
                            .wrap()
                            .selectable(false),
                        );
                    } else {
                        // A failed read, or a frame before the worker picked the row up, shows
                        // the preview the overview already has rather than an empty body.
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(item.preview.as_str())
                                    .size(12.0)
                                    .color(palette.muted),
                            )
                            .wrap()
                            .selectable(true),
                        );
                    }
                });
            });
            ui.add_space(8.0);
        }
    }
    ui.spacing_mut().item_spacing.y = previous_spacing_y;
}

fn format_tokens(tokens: u64) -> String {
    let text = tokens.to_string();
    let mut out = String::new();
    for (index, ch) in text.chars().rev().enumerate() {
        if index > 0 && index % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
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
                title: "The model's context", leading_icon: None, subtitle: None,
                text_action: Some("Copy path"), icon: "refresh", tooltip: "Refresh",
            }.draw(ui, &mut IconCache::new(), Palette::dark());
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
    fn context_columns_fit_even_below_the_old_minimum_width() {
        for width in [0.0, 22.0, 64.0, 120.0, 164.0, 200.0, 280.0, 600.0] {
            let columns = table_columns(width);
            assert!(columns.iter().all(|column| *column >= 0.0));
            assert!(columns.iter().sum::<f32>() <= width + 0.001);
            assert!(columns.iter().sum::<f32>() + 22.0 <= width.max(22.0) + 0.001);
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
    fn the_viewer_loads_a_transcript_and_counts_tokens() {
        let root = std::env::temp_dir().join(format!(
            "barehand-context-view-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let doc = TranscriptDocument::new(vec![
            transcript::system_message("instructions"),
            transcript::user_message("hello", &[]),
            transcript::assistant_message("hi"),
        ]);
        transcript::save(&root.join("transcript.json"), &doc).unwrap();
        let readout = read_transcript(root.clone(), Language::English);
        assert!(readout.error.is_none(), "{:?}", readout.error);
        assert_eq!(readout.items.len(), 3);
        assert!(readout.tokens > 0);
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
        let root = std::env::temp_dir().join(format!(
            "barehand-context-lazy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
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
            state.full.loaded.is_empty(),
            "loading the overview must keep only previews, never full text"
        );
        state.expanded.insert(0);
        state.request_full(&mut queue);
        assert_eq!(state.full.loading, Some(0));
        while !state.full.loaded.contains_key(&0) && std::time::Instant::now() < deadline {
            state.collect();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(state.full.loaded.get(&0).map(String::as_str), Some(long.as_str()));
        assert!(!state.full.loaded.contains_key(&1), "a collapsed row is not loaded");
        state.expanded.remove(&0);
        state.full.forget(0);
        assert!(state.full.loaded.is_empty(), "collapsing releases the full text again");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_short_row_keeps_the_lazy_full_text_lifecycle() {
        let root = std::env::temp_dir().join(format!(
            "barehand-context-short-lazy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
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
        assert!(!state.full.requested(0), "a closed short row keeps only its preview");
        state.expanded.insert(0);
        state.request_full(&mut queue);
        assert_eq!(
            state.full.loading,
            Some(0),
            "an open short row still asks for its full text"
        );
        while !state.full.loaded.contains_key(&0) && std::time::Instant::now() < deadline {
            state.collect();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(state.full.loaded.get(&0).map(String::as_str), Some(message));
        state.expanded.remove(&0);
        state.full.forget(0);
        assert!(state.full.loaded.is_empty() && state.full.failed.is_empty());
        assert_eq!(state.full.loading, None);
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
                    text.pos.y + widgets::midline_center(&text.galley),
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
        let effective_gap = lede - title.2;
        assert!(
            effective_gap >= 8.0,
            "Context title-to-content effective gap {effective_gap} should leave air below the header row"
        );
        assert!(title.1 >= workbench_header::TOP_INSET);
        output.textures_delta.clear();
    }
}
