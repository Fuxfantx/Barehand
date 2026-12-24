//! Messages typed while a turn is still working. Queue entries wait for the turn to finish;
//! steering entries wait for the next model call. Both live above the composer, not in the log.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use barehand_core::config::Language;
use barehand_ui::fonts;
use barehand_ui::icons::IconCache;
use barehand_ui::theme::Palette;
use barehand_ui::widgets::{layout_text, line};
use barehand_ui::{motion, widgets};
use egui::{Color32, Context, CursorIcon, FontId, Id, Pos2, Rect, Sense, Ui, UiBuilder, Vec2};

use super::attachments::AttachmentImages;
use crate::gui::i18n::t;

const SUMMARY_HEIGHT: f32 = 22.0;
const BODY_GAP: f32 = 2.0;
const ROW_GAP: f32 = 2.0;
const BODY_LEFT: f32 = 18.0;
const SCROLL_GUTTER: f32 = 10.0;
const PREVIEW_SIZE: f32 = 13.0;
const BODY_SIZE: f32 = 13.0;
const LINE_HEIGHT: f32 = 20.0;
const IMAGE_SIZE: f32 = 64.0;
const IMAGE_GAP: f32 = 6.0;
const FILE_HEIGHT: f32 = 24.0;
const FILE_GAP: f32 = 2.0;
const ATTACHMENT_GAP: f32 = 6.0;

/// What the person asked the running turn to do with this message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitingMode {
    /// Send as a separate follow-up once the current turn finishes.
    Queue,
    /// Place in the transcript before the running turn's next model call.
    Steer,
}

/// A file attached to a message waiting above the composer.
#[derive(Clone, Debug)]
pub struct QueuedFile {
    pub name: String,
    pub size: u64,
    pub content: QueuedFileContent,
}

#[derive(Clone, Debug)]
pub enum QueuedFileContent {
    Text(String),
    Path(PathBuf),
}

/// An attachment kept with a queued message. Images are already stored in the session's images
/// folder so their thumbnails can be drawn while they wait.
#[derive(Clone, Debug)]
pub enum WaitingAttachment {
    File(Arc<QueuedFile>),
    Image { name: String, stored: String },
}

impl WaitingAttachment {
    pub fn name(&self) -> &str {
        match self {
            Self::File(file) => &file.name,
            Self::Image { name, .. } => name,
        }
    }
}

/// One message waiting above the composer.
#[derive(Clone, Debug)]
pub struct WaitingMessage {
    /// Stable host id, echoed by the agent when a steering message is injected.
    pub id: u64,
    /// Message text.
    pub text: String,
    /// Queue or steering.
    pub mode: WaitingMode,
    /// Images and files to send with the message.
    pub attachments: Vec<WaitingAttachment>,
}

/// What the outbox asks the host to do after it finishes painting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboxAction {
    /// Nothing happened.
    None,
    /// Expand or collapse one message.
    Toggle(u64),
    /// Put one message back into the composer.
    TakeBack(u64),
    /// Insert a text-only queued message into the running turn's next model call.
    SendNow(u64),
}

/// Height of the outbox content at `width`, before the caller applies its viewport cap.
pub fn height(
    ctx: &Context,
    width: f32,
    messages: &[WaitingMessage],
    expanded: &HashSet<u64>,
    language: Language,
) -> f32 {
    let width = (width - SCROLL_GUTTER).max(0.0);
    let widths = action_widths(ctx, language);
    let mut total = 0.0;
    for message in messages {
        total += row_height(ctx, width, message, expanded.contains(&message.id), widths);
    }
    total + ROW_GAP * messages.len().saturating_sub(1) as f32
}

struct SummaryLayout {
    summary: Rect,
    take: Option<Rect>,
    send: Option<Rect>,
    height: f32,
}

fn action_widths(ctx: &Context, language: Language) -> [f32; 2] {
    [t(language, "take back", "取回"), t(language, "send now", "立即发送")].map(|label| {
        line(ctx, label, FontId::new(12.5, fonts::regular()), Color32::WHITE)
            .size()
            .x
            + 12.0
    })
}

fn summary_layout(row: Rect, message: &WaitingMessage, widths: [f32; 2]) -> SummaryLayout {
    let can_take = message.mode == WaitingMode::Queue;
    let can_send = can_take && message.attachments.is_empty();
    let actions_width = if can_take {
        widths[0] + if can_send { widths[1] + 6.0 } else { 0.0 }
    } else {
        0.0
    };
    let stacked = can_take && row.width() < BODY_LEFT + 80.0 + 6.0 + actions_width;
    let summary_right = if stacked || !can_take {
        row.right()
    } else {
        row.right() - actions_width - 6.0
    };
    let summary = Rect::from_min_size(
        row.min,
        Vec2::new((summary_right - row.left()).max(0.0), SUMMARY_HEIGHT),
    );
    let action_row = Rect::from_min_size(
        Pos2::new(
            (row.right() - actions_width).max(row.left()),
            row.top() + if stacked { SUMMARY_HEIGHT + BODY_GAP } else { 0.0 },
        ),
        Vec2::new(actions_width.min(row.width()).max(0.0), SUMMARY_HEIGHT),
    );
    let (send, take) = if can_send {
        let columns = widgets::fitted_columns(action_row, &[widths[1], widths[0]], 6.0);
        (Some(columns[0]), Some(columns[1]))
    } else {
        (None, can_take.then_some(action_row))
    };
    SummaryLayout {
        summary,
        take,
        send,
        height: SUMMARY_HEIGHT + if stacked { SUMMARY_HEIGHT + BODY_GAP } else { 0.0 },
    }
}

fn row_height(ctx: &Context, width: f32, message: &WaitingMessage, expanded: bool, widths: [f32; 2]) -> f32 {
    let header = summary_layout(
        Rect::from_min_size(Pos2::ZERO, Vec2::new(width, SUMMARY_HEIGHT)),
        message,
        widths,
    )
    .height;
    header
        + if expanded {
            BODY_GAP + body_height(ctx, width, message) + BODY_GAP
        } else {
            0.0
        }
}

fn body_height(ctx: &Context, width: f32, message: &WaitingMessage) -> f32 {
    let inner = (width - BODY_LEFT).max(0.0);
    let mut height = 0.0;
    if !message.text.is_empty() {
        height += layout_text(
            ctx,
            &message.text,
            FontId::new(BODY_SIZE, fonts::regular()),
            Color32::WHITE,
            inner,
            Some(LINE_HEIGHT),
        )
        .size()
        .y;
    }
    let images = image_count(message);
    if images > 0 {
        if height > 0.0 {
            height += ATTACHMENT_GAP;
        }
        height += image_rows_height(images, inner);
    }
    let files = file_count(message);
    if files > 0 {
        if height > 0.0 {
            height += ATTACHMENT_GAP;
        }
        height += files as f32 * FILE_HEIGHT + files.saturating_sub(1) as f32 * FILE_GAP;
    }
    height
}

fn image_count(message: &WaitingMessage) -> usize {
    message
        .attachments
        .iter()
        .filter(|attachment| matches!(attachment, WaitingAttachment::Image { .. }))
        .count()
}

fn file_count(message: &WaitingMessage) -> usize {
    message
        .attachments
        .iter()
        .filter(|attachment| matches!(attachment, WaitingAttachment::File(_)))
        .count()
}

fn images_per_row(width: f32) -> usize {
    (((width + IMAGE_GAP) / (IMAGE_SIZE + IMAGE_GAP)).floor().max(1.0)) as usize
}

fn image_rows_height(count: usize, width: f32) -> f32 {
    let rows = count.div_ceil(images_per_row(width));
    rows as f32 * IMAGE_SIZE.min(width.max(0.0)) + rows.saturating_sub(1) as f32 * IMAGE_GAP
}

/// The line shown when a queued message is collapsed.
pub fn preview(message: &WaitingMessage, language: Language) -> String {
    let first = message.text.lines().next().unwrap_or("").trim();
    if !first.is_empty() {
        return first.to_owned();
    }
    let mut names = Vec::new();
    for attachment in &message.attachments {
        if matches!(attachment, WaitingAttachment::File(_)) {
            names.push(attachment.name());
        }
    }
    for attachment in &message.attachments {
        if matches!(attachment, WaitingAttachment::Image { .. }) {
            names.push(attachment.name());
        }
    }
    if names.is_empty() {
        t(language, "Attached files", "已附加文件").to_owned()
    } else {
        names.join(", ")
    }
}

/// Paint the waiting list and return the one action a click requested this frame.
#[allow(clippy::too_many_arguments)]
pub fn draw(
    ui: &mut Ui,
    ctx: &Context,
    rect: Rect,
    session_id: &str,
    messages: &[WaitingMessage],
    expanded: &HashSet<u64>,
    icons: &mut IconCache,
    palette: Palette,
    language: Language,
    images_dir: &Path,
    images: &mut AttachmentImages,
) -> OutboxAction {
    if messages.is_empty() || rect.height() <= 0.0 {
        return OutboxAction::None;
    }
    let mut action = OutboxAction::None;
    let widths = action_widths(ctx, language);
    ui.scope_builder(
        UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::top_down(egui::Align::Min)),
        |ui| {
            ui.set_clip_rect(rect.intersect(ui.clip_rect()));
            // Keep one fixed gutter: scrollbar appearance must not rewrap a measured queue.
            ui.spacing_mut().scroll.floating = true;
            ui.spacing_mut().scroll.floating_allocated_width = 0.0;
            egui::ScrollArea::vertical()
                .id_salt(("outbox", session_id))
                .max_height(rect.height())
                .min_scrolled_height(0.0)
                .content_margin(egui::Margin::ZERO)
                .auto_shrink([false, false])
                .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let width = (rect.width() - SCROLL_GUTTER).max(0.0);
                    for (index, message) in messages.iter().enumerate() {
                        if index > 0 {
                            ui.add_space(ROW_GAP);
                        }
                        let expanded = expanded.contains(&message.id);
                        let height = row_height(ctx, width, message, expanded, widths);
                        let (row, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
                        if !ui.is_rect_visible(row) {
                            continue;
                        }
                        let painter = ui.painter().with_clip_rect(row.intersect(ui.clip_rect()));
                        let layout = summary_layout(row, message, widths);
                        let summary_id = Id::unique(("outbox-toggle", session_id, message.id));
                        let summary = ui.interact(layout.summary, summary_id, Sense::click());
                        let tint =
                            motion::row_hover(ctx, summary_id.with("tint"), summary.hovered() || summary.has_focus());
                        widgets::paint_button(ui, layout.summary, &summary, widgets::ButtonKind::Quiet, palette);
                        widgets::disclosure(
                            ui,
                            &painter,
                            summary_id,
                            Pos2::new(row.left() + 6.0, layout.summary.center().y),
                            expanded,
                            palette.faint.lerp_to_gamma(palette.muted, tint),
                        );
                        if summary.clicked() {
                            action = OutboxAction::Toggle(message.id);
                        }
                        summary
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .on_hover_text(match message.mode {
                                WaitingMode::Queue => {
                                    t(language, "Queued for after this turn", "已排队，本轮结束后发送")
                                }
                                WaitingMode::Steer => t(language, "Waiting to be sent", "等待发送"),
                            });
                        if !expanded {
                            let text = widgets::truncated_line(
                                ctx,
                                &preview(message, language),
                                FontId::new(PREVIEW_SIZE, fonts::regular()),
                                Color32::WHITE,
                                (layout.summary.width() - BODY_LEFT - 4.0).max(0.0),
                            );
                            let position = widgets::text_band_centered_top(
                                &text,
                                row.left() + BODY_LEFT,
                                layout.summary.center().y,
                            );
                            painter
                                .with_clip_rect(layout.summary.intersect(ui.clip_rect()))
                                .galley_with_override_text_color(
                                    position,
                                    text,
                                    palette.muted.lerp_to_gamma(palette.ink, tint),
                                );
                        } else {
                            let inner_left = row.left() + BODY_LEFT;
                            let inner_width = (row.width() - BODY_LEFT).max(0.0);
                            let body_top = row.top() + layout.height + BODY_GAP;
                            let mut y = body_top;
                            if !message.text.is_empty() {
                                let galley = layout_text(
                                    ctx,
                                    &message.text,
                                    FontId::new(BODY_SIZE, fonts::regular()),
                                    palette.ink,
                                    inner_width,
                                    Some(LINE_HEIGHT),
                                );
                                y += galley.size().y;
                                painter.galley(Pos2::new(inner_left, body_top), galley, Color32::PLACEHOLDER);
                            }
                            let images_count = image_count(message);
                            if images_count > 0 {
                                if y > body_top {
                                    y += ATTACHMENT_GAP;
                                }
                                let per_row = images_per_row(inner_width);
                                let size = IMAGE_SIZE.min(inner_width);
                                for (index, stored) in message
                                    .attachments
                                    .iter()
                                    .filter_map(|attachment| {
                                        if let WaitingAttachment::Image { stored, .. } = attachment {
                                            Some(stored)
                                        } else {
                                            None
                                        }
                                    })
                                    .enumerate()
                                {
                                    let tile = Rect::from_min_size(
                                        Pos2::new(
                                            inner_left + (index % per_row) as f32 * (size + IMAGE_GAP),
                                            y + (index / per_row) as f32 * (size + IMAGE_GAP),
                                        ),
                                        Vec2::splat(size),
                                    );
                                    if painter.clip_rect().intersects(tile) {
                                        draw_queued_image(
                                            &painter,
                                            ctx,
                                            QueuedImage {
                                                images: &mut *images,
                                                images_dir,
                                                stored: stored.as_str(),
                                            },
                                            tile,
                                            palette,
                                            language,
                                        );
                                    }
                                }
                                y += image_rows_height(images_count, inner_width);
                            }
                            if file_count(message) > 0 {
                                if y > body_top {
                                    y += ATTACHMENT_GAP;
                                }
                                for attachment in &message.attachments {
                                    let WaitingAttachment::File(file) = attachment else {
                                        continue;
                                    };
                                    let tile = Rect::from_min_size(
                                        Pos2::new(inner_left, y),
                                        Vec2::new(inner_width, FILE_HEIGHT),
                                    );
                                    if painter.clip_rect().intersects(tile) {
                                        widgets::card(
                                            &painter,
                                            tile,
                                            barehand_ui::theme::control_radius(FILE_HEIGHT),
                                            palette.side,
                                            palette.hair,
                                        );
                                        icons.paint_optical(
                                            ctx,
                                            &painter,
                                            "file",
                                            Rect::from_center_size(
                                                Pos2::new(tile.left() + 15.0, tile.center().y),
                                                Vec2::splat(14.0),
                                            ),
                                            palette.muted,
                                        );
                                        let name = widgets::truncated_line(
                                            ctx,
                                            &file.name,
                                            FontId::new(12.5, fonts::regular()),
                                            palette.soft,
                                            (inner_width - 36.0).max(0.0),
                                        );
                                        widgets::paint_galley_text_band_centered(
                                            &painter.with_clip_rect(tile.intersect(ui.clip_rect())),
                                            tile.left() + 28.0,
                                            tile.center().y,
                                            name,
                                        );
                                    }
                                    y += FILE_HEIGHT + FILE_GAP;
                                }
                            }
                        }
                        for (target, verb, label, hint, requested) in [
                            (
                                layout.take,
                                "take",
                                t(language, "take back", "取回"),
                                t(language, "Edit this message", "编辑此消息"),
                                OutboxAction::TakeBack(message.id),
                            ),
                            (
                                layout.send,
                                "send",
                                t(language, "send now", "立即发送"),
                                t(language, "Insert before the next model call", "在下一次模型调用前插入"),
                                OutboxAction::SendNow(message.id),
                            ),
                        ] {
                            let Some(target) = target else {
                                continue;
                            };
                            let response = ui.interact(target, summary_id.with(verb), Sense::click());
                            widgets::paint_button(ui, target, &response, widgets::ButtonKind::Quiet, palette);
                            let emphasis = motion::hover(
                                ctx,
                                response.id.with("tint"),
                                response.hovered() || response.has_focus(),
                            );
                            let text = widgets::truncated_line(
                                ctx,
                                label,
                                FontId::new(12.5, fonts::regular()),
                                Color32::WHITE,
                                (target.width() - 12.0).max(0.0),
                            );
                            let position = widgets::text_band_centered_top(
                                &text,
                                target.center().x - text.size().x * 0.5,
                                target.center().y,
                            );
                            painter
                                .with_clip_rect(target.intersect(ui.clip_rect()))
                                .galley_with_override_text_color(
                                    position,
                                    text,
                                    palette.violet.lerp_to_gamma(palette.ink, emphasis),
                                );
                            if response.clicked() {
                                action = requested;
                            }
                            response.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(hint);
                        }
                    }
                });
        },
    );
    action
}

/// One stored queued image and the cache and folder it loads through.
struct QueuedImage<'a> {
    images: &'a mut AttachmentImages,
    images_dir: &'a Path,
    stored: &'a str,
}

fn draw_queued_image(
    painter: &egui::Painter,
    ctx: &Context,
    image: QueuedImage,
    rect: Rect,
    palette: Palette,
    language: Language,
) {
    let QueuedImage {
        images,
        images_dir,
        stored,
    } = image;
    if let Some((texture, size)) = images.texture(ctx, &images_dir.join(stored)) {
        let uv = cover_uv(size, rect.size());
        let shape = egui::epaint::RectShape::filled(rect, 6.0, Color32::WHITE).with_texture(texture, uv);
        painter.add(shape);
        painter.rect_stroke(
            rect,
            6.0,
            egui::Stroke::new(1.0, palette.hair),
            egui::StrokeKind::Inside,
        );
    } else {
        painter.rect_filled(rect, 6.0, palette.fill);
        painter.rect_stroke(
            rect,
            6.0,
            egui::Stroke::new(1.0, palette.hair),
            egui::StrokeKind::Inside,
        );
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            t(language, "Unavailable", "不可用"),
            FontId::new(10.0, fonts::regular()),
            palette.muted,
        );
    }
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_actions_stack_without_overlapping_summary_or_leaving_the_row() {
        for mode in [WaitingMode::Queue, WaitingMode::Steer] {
            let message = WaitingMessage {
                id: 1,
                text: "draft".into(),
                mode,
                attachments: vec![],
            };
            for width in [0.0, 20.0, 80.0, 150.0, 240.0, 420.0, 760.0] {
                let row = Rect::from_min_size(Pos2::new(30.0, 40.0), Vec2::new(width, 100.0));
                let layout = summary_layout(row, &message, [75.0, 82.0]);
                for target in [Some(layout.summary), layout.take, layout.send].into_iter().flatten() {
                    assert!(row.contains_rect(target), "width {width}, {target:?}");
                }
                if let Some(take) = layout.take {
                    assert!(take.left() >= layout.summary.right() || take.top() >= layout.summary.bottom());
                }
                if let (Some(send), Some(take)) = (layout.send, layout.take) {
                    assert!(send.right() <= take.left());
                    assert_eq!(send.center().y, take.center().y);
                }
                if width < 265.0 && mode == WaitingMode::Queue {
                    assert_eq!(layout.height, 46.0);
                }
            }
        }
    }

    #[test]
    fn queue_measurement_matches_paint_for_languages_and_expansion() {
        let ctx = Context::default();
        fonts::install(&ctx);
        motion::set_enabled(&ctx, false);
        for language in [Language::English, Language::Chinese] {
            for width in [120.0, 240.0, 420.0] {
                let messages = vec![WaitingMessage {
                    id: 7,
                    text: "long draft ".repeat(30),
                    mode: WaitingMode::Queue,
                    attachments: vec![],
                }];
                for expanded in [HashSet::new(), HashSet::from([7])] {
                    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                        let measured = height(&ctx, width, &messages, &expanded, language);
                        assert_eq!(
                            measured,
                            row_height(
                                &ctx,
                                (width - SCROLL_GUTTER).max(0.0),
                                &messages[0],
                                expanded.contains(&7),
                                action_widths(&ctx, language)
                            )
                        );
                        let rect = Rect::from_min_size(Pos2::new(12.0, 12.0), Vec2::new(width, measured));
                        assert_eq!(
                            draw(
                                ui,
                                &ctx,
                                rect,
                                "fixture",
                                &messages,
                                &expanded,
                                &mut IconCache::new(),
                                Palette::dark(),
                                language,
                                Path::new("."),
                                &mut AttachmentImages::default()
                            ),
                            OutboxAction::None
                        );
                    });
                    output.textures_delta.clear();
                }
            }
        }
        assert_eq!(image_rows_height(3, 20.0), 72.0);
    }

    #[test]
    fn preview_uses_file_names_then_image_names_when_text_is_empty() {
        let message = WaitingMessage {
            id: 1,
            text: String::new(),
            mode: WaitingMode::Queue,
            attachments: vec![
                WaitingAttachment::Image {
                    name: "photo.png".to_owned(),
                    stored: "0001.png".to_owned(),
                },
                WaitingAttachment::File(Arc::new(QueuedFile {
                    name: "notes.txt".to_owned(),
                    size: 12,
                    content: QueuedFileContent::Text("hello".to_owned()),
                })),
            ],
        };
        assert_eq!(preview(&message, Language::English), "notes.txt, photo.png");
        let plain = WaitingMessage {
            id: 2,
            text: "first line\nsecond line".to_owned(),
            mode: WaitingMode::Queue,
            attachments: Vec::new(),
        };
        assert_eq!(preview(&plain, Language::English), "first line");
        let empty = WaitingMessage {
            id: 3,
            text: String::new(),
            mode: WaitingMode::Queue,
            attachments: Vec::new(),
        };
        assert_eq!(preview(&empty, Language::English), "Attached files");
        assert_eq!(preview(&empty, Language::Chinese), "已附加文件");
    }

    #[test]
    fn image_grid_wraps_to_the_available_width() {
        assert_eq!(images_per_row(200.0), 2);
        assert_eq!(image_rows_height(3, 200.0), 134.0);
        assert_eq!(image_rows_height(0, 200.0), 0.0);
    }
}
