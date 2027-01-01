//! Messages typed while a turn is still working. Queue entries wait for the turn to finish;
//! steering entries wait for the next model call. Both live above the composer, not in the log.

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::Path;

use barehand_core::config::Language;
use barehand_ui::fonts;
use barehand_ui::icons::IconCache;
use barehand_ui::theme::Palette;
use barehand_ui::widgets::{layout_text, line};
use barehand_ui::{motion, widgets};
use egui::{Color32, Context, CursorIcon, FontId, Id, Pos2, Rect, Sense, Ui, UiBuilder, Vec2};

use super::attachments::{AttachmentImages, PendingAudio, PendingFile};
use crate::gui::i18n::t;
use crate::gui::selectable;

const SUMMARY_HEIGHT: f32 = 28.0;
const STATUS_HEIGHT: f32 = 20.0;
const BODY_GAP: f32 = 2.0;
const ROW_GAP: f32 = 2.0;
const DISCLOSURE_CENTER: f32 = SUMMARY_HEIGHT * 0.5;
const BODY_LEFT: f32 = SUMMARY_HEIGHT;
const SCROLL_GUTTER: f32 = 10.0;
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
    /// Reserve the FIFO position while images are being written to the session.
    Storing,
    /// Send as a separate follow-up once the current turn finishes.
    Queue,
    /// Place in the transcript before the running turn's next model call.
    Steer,
}

impl WaitingMode {
    fn title(self, language: Language) -> &'static str {
        match self {
            Self::Storing => t(language, "Preparing", "准备中"),
            Self::Queue => t(language, "Queued", "已排队"),
            Self::Steer => t(language, "Steer", "插话"),
        }
    }

    fn description(self, language: Language) -> &'static str {
        match self {
            Self::Storing => t(language, "Preparing attachments…", "正在准备附件…"),
            Self::Queue => t(language, "Queued for after this turn", "已排队，本轮结束后发送"),
            Self::Steer => t(language, "Waiting for the next model call", "等待下次模型调用时插入"),
        }
    }
}

/// An attachment kept with a queued message. Images are already stored in the session's images
/// folder so their thumbnails can be drawn while they wait.
#[derive(Debug)]
pub enum WaitingAttachment {
    File(PendingFile),
    Image { name: String, stored: String },
    Audio(PendingAudio),
}

impl WaitingAttachment {
    pub fn name(&self) -> &str {
        match self {
            Self::File(file) => &file.name,
            Self::Image { name, .. } => name,
            Self::Audio(audio) => &audio.name,
        }
    }
}

/// One message waiting above the composer.
#[derive(Debug)]
pub struct WaitingMessage {
    /// Stable host id, echoed by the agent when a steering message is injected.
    pub id: u64,
    /// Keep the editor's whitespace for take-back and failed sends.
    pub text: String,
    /// Queue or steering.
    pub mode: WaitingMode,
    /// Images and files to send with the message.
    pub attachments: Vec<WaitingAttachment>,
}

impl WaitingMessage {
    pub fn prompt(&self) -> &str {
        self.text.trim()
    }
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
    /// Insert a queued message into the running turn's next model call.
    SendNow(u64),
}

/// Settled height, before the viewport cap. Never feed an animated measurement
/// into the dock's own easing: it would retarget every frame and lag the body.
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
    for group in groups(messages) {
        total += STATUS_HEIGHT;
        for message in group {
            total += row_height(ctx, width, message, expanded.contains(&message.id), widths);
        }
    }
    total + ROW_GAP * messages.len().saturating_sub(1) as f32
}

fn groups(messages: &[WaitingMessage]) -> impl Iterator<Item = &[WaitingMessage]> {
    messages.chunk_by(|a, b| a.mode == b.mode)
}

struct SummaryLayout {
    summary: Rect,
    take: Option<Rect>,
    send: Option<Rect>,
    height: f32,
}

fn action_widths(ctx: &Context, language: Language) -> [f32; 2] {
    [t(language, "Take back", "取回"), t(language, "Send now", "立即发送")].map(|label| {
        line(ctx, label, fonts::font_named(12.5, fonts::READING), Color32::WHITE)
            .size()
            .x
            + 12.0
    })
}

fn summary_layout(row: Rect, message: &WaitingMessage, widths: [f32; 2]) -> SummaryLayout {
    let queued = message.mode == WaitingMode::Queue;
    let actions_width = if queued { widths[0] + widths[1] + 6.0 } else { 0.0 };
    let stacked = queued && row.width() < BODY_LEFT + 2.0 * SUMMARY_HEIGHT + 6.0 + actions_width;
    let summary_right = if stacked || !queued {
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
    let (send, take) = if queued {
        let [send, take] = widgets::fitted_columns(action_row, &[widths[1], widths[0]], 6.0);
        (Some(send), Some(take))
    } else {
        (None, None)
    };
    SummaryLayout {
        summary,
        take,
        send,
        height: SUMMARY_HEIGHT + if stacked { SUMMARY_HEIGHT + BODY_GAP } else { 0.0 },
    }
}

fn header_height(width: f32, message: &WaitingMessage, widths: [f32; 2]) -> f32 {
    summary_layout(
        Rect::from_min_size(Pos2::ZERO, Vec2::new(width, SUMMARY_HEIGHT)),
        message,
        widths,
    )
    .height
}

fn row_height(ctx: &Context, width: f32, message: &WaitingMessage, expanded: bool, widths: [f32; 2]) -> f32 {
    header_height(width, message, widths)
        + if expanded {
            body_height(ctx, width, message) + BODY_GAP * 2.0
        } else {
            0.0
        }
}

/// The eased row height and the fraction of the body it shows (0 = collapsed, 1 = fully open).
/// The body and dock ease on the same clock, with a matching preview crossfade.
fn row_layout(ctx: &Context, width: f32, message: &WaitingMessage, expanded: bool, widths: [f32; 2]) -> (f32, f32) {
    let header = header_height(width, message, widths);
    let full_height = || BODY_GAP + body_height(ctx, width, message) + BODY_GAP;
    let target = if expanded { full_height() } else { 0.0 };
    let opened = motion::scalar_with(
        ctx,
        Id::unique(("outbox-body", message.id)),
        target,
        motion::CALM_SECONDS,
    );
    if opened <= 0.0 {
        return (header, 0.0);
    }
    // Only a closing animation needs the otherwise-hidden message's wrapped body.
    let body = if expanded { target } else { full_height() };
    (header + opened, (opened / body).clamp(0.0, 1.0))
}

fn body_height(ctx: &Context, width: f32, message: &WaitingMessage) -> f32 {
    let inner = (width - BODY_LEFT).max(0.0);
    let mut height = 0.0;
    if !message.text.is_empty() {
        height += layout_text(
            ctx,
            &message.text,
            fonts::font_named(BODY_SIZE, fonts::READING),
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
    let files = message.attachments.len() - images;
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

fn images_per_row(width: f32) -> usize {
    (((width + IMAGE_GAP) / (IMAGE_SIZE + IMAGE_GAP)).floor().max(1.0)) as usize
}

fn image_rows_height(count: usize, width: f32) -> f32 {
    let rows = count.div_ceil(images_per_row(width));
    rows as f32 * IMAGE_SIZE.min(width.max(0.0)) + rows.saturating_sub(1) as f32 * IMAGE_GAP
}

/// The line shown when a queued message is collapsed.
pub fn preview(message: &WaitingMessage, language: Language) -> Cow<'_, str> {
    let first = message.prompt().lines().next().unwrap_or("").trim_end();
    if !first.is_empty() {
        return first.into();
    }
    // Match the order in which queued attachments are submitted. Only joining
    // two or more file names requires an owned preview.
    let mut names: Option<Cow<'_, str>> = None;
    for group in [0, 1, 2] {
        for attachment in &message.attachments {
            let kind = match attachment {
                WaitingAttachment::File(_) => 0,
                WaitingAttachment::Image { .. } => 1,
                WaitingAttachment::Audio(_) => 2,
            };
            if group == kind {
                match &mut names {
                    None => names = Some(Cow::Borrowed(attachment.name())),
                    Some(names) => {
                        let names = names.to_mut();
                        names.push_str(", ");
                        names.push_str(attachment.name());
                    }
                }
            }
        }
    }
    names.unwrap_or_else(|| t(language, "Attached files", "已附加文件").into())
}

pub(super) struct QueueView<'a> {
    pub session_id: &'a str,
    pub messages: &'a [WaitingMessage],
    pub expanded: &'a HashSet<u64>,
    pub can_steer: bool,
    pub images_dir: &'a Path,
}

/// Keep the log covered even while the empty dock retracts after the last acknowledgement.
pub(super) fn backdrop(ui: &Ui, rect: Rect, gap: f32, palette: Palette) {
    let mut mask = rect.expand2(Vec2::new(0.0, gap));
    ui.interact(mask, Id::unique("outbox-mask"), Sense::click_and_drag());
    // Keep the mask's sides straight until the composer's top corners end. Its own
    // bottom corners round off another radius below that, outside the hit shield.
    let radius = barehand_ui::theme::PANEL_RADIUS;
    mask.max.y += 2.0 * f32::from(radius);
    ui.painter().add(
        egui::Shadow {
            offset: [0, 0],
            blur: 16,
            spread: 1,
            color: palette.bg,
        }
        .as_shape(mask, radius),
    );
    ui.painter().rect_filled(mask, radius, palette.bg);
}

/// Paint the waiting list and return the one action a click requested this frame.
pub fn draw(
    ui: &mut Ui,
    rect: Rect,
    view: QueueView<'_>,
    icons: &mut IconCache,
    palette: Palette,
    language: Language,
    images: &mut AttachmentImages,
) -> OutboxAction {
    let QueueView {
        session_id,
        messages,
        expanded,
        images_dir,
        can_steer,
    } = view;
    if messages.is_empty() || rect.height() <= 0.0 {
        return OutboxAction::None;
    }
    let mut action = OutboxAction::None;
    let widths = action_widths(ui.ctx(), language);
    ui.scope_builder(
        UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::top_down(egui::Align::Min)),
        |ui| {
            ui.set_clip_rect(rect.intersect(ui.clip_rect()));
            // Keep one fixed gutter: scrollbar appearance must not rewrap a measured queue.
            ui.spacing_mut().scroll.floating = true;
            ui.spacing_mut().scroll.floating_allocated_width = 0.0;
            let scroll = egui::ScrollArea::vertical()
                .id_salt(("outbox", session_id))
                .stick_to_bottom(!messages.iter().any(|message| expanded.contains(&message.id)))
                .max_height(rect.height())
                .min_scrolled_height(0.0)
                .content_margin(egui::Margin::ZERO)
                .auto_shrink([false, false])
                .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
                .show(ui, |ui| {
                    let ctx = &ui.ctx().clone();
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let width = (rect.width() - SCROLL_GUTTER).max(0.0);
                    let mut first = true;
                    for group in groups(messages) {
                        for message in group {
                            if !first {
                                ui.add_space(ROW_GAP);
                            }
                            first = false;
                            let expanded = expanded.contains(&message.id);
                            let (height, opened) = row_layout(ctx, width, message, expanded, widths);
                            let (row, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
                            if !ui.is_rect_visible(row) && !ui.selection_rect().intersects(row) {
                                continue;
                            }
                            let painter = ui.painter().with_clip_rect(row.intersect(ui.clip_rect()));
                            crate::gui::conversation::user_bubble(&painter, row, palette, true);
                            let layout = summary_layout(row, message, widths);
                            let summary_id = Id::unique(("outbox-toggle", session_id, message.id));
                            let summary = ui.interact(layout.summary, summary_id, Sense::click());
                            let description = message.mode.description(language);
                            widgets::disclosure_info(&summary, description, expanded);
                            if summary.gained_focus() {
                                summary.scroll_to_me(None);
                            }
                            let tint = motion::row_hover(
                                ctx,
                                summary_id.with("tint"),
                                summary.contains_pointer() || summary.has_focus(),
                            );
                            widgets::focus_ring(ui, summary_id, layout.summary, 4.0, summary.has_focus(), palette);
                            widgets::disclosure_at(
                                &painter,
                                Pos2::new(row.left() + DISCLOSURE_CENTER, layout.summary.center().y),
                                opened,
                                palette.faint.lerp_to_gamma(palette.ink, tint),
                            );
                            if summary.clicked() {
                                action = OutboxAction::Toggle(message.id);
                            }
                            summary
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .on_hover_text(description);
                            let preview_left = row.left() + BODY_LEFT;
                            if opened > 0.0 {
                                let title = widgets::truncated_line(
                                    ctx,
                                    message.mode.title(language),
                                    fonts::font_named(12.5, fonts::READING_HEADING),
                                    palette.amber.gamma_multiply(opened),
                                    (layout.summary.right() - preview_left).max(0.0),
                                );
                                widgets::paint_label(
                                    &painter.with_clip_rect(layout.summary),
                                    preview_left,
                                    layout.summary.center().y,
                                    title,
                                );
                            }
                            let preview_alpha = 1.0 - opened;
                            if preview_alpha > 0.0 && preview_left + 4.0 < layout.summary.right() {
                                let text = widgets::truncated_line(
                                    ctx,
                                    &preview(message, language),
                                    fonts::font_named(BODY_SIZE, fonts::READING),
                                    Color32::PLACEHOLDER,
                                    layout.summary.right() - preview_left - 4.0,
                                );
                                let position = widgets::label_body_top(&text, preview_left, layout.summary.center().y);
                                // Let the label own drags, forwarding only a plain click to disclosure.
                                let response = ui
                                    .push_id(summary_id.with("preview"), |ui| {
                                        ui.shrink_clip_rect(layout.summary);
                                        ui.multiply_opacity(preview_alpha);
                                        ui.visuals_mut().override_text_color = Some(palette.ink);
                                        selectable::galley_at(ui, position, text)
                                    })
                                    .inner;
                                if response.clicked() {
                                    action = OutboxAction::Toggle(message.id);
                                }
                            }
                            if opened > 0.0 {
                                let body_top = row.top() + layout.height + BODY_GAP;
                                let body_clip = Rect::from_min_max(row.min, Pos2::new(row.right(), row.top() + height))
                                    .intersect(ui.clip_rect());
                                let mut body_painter = painter.with_clip_rect(body_clip);
                                body_painter.set_opacity(opened);
                                let inner_left = row.left() + BODY_LEFT;
                                let inner_width = (row.width() - BODY_LEFT).max(0.0);
                                let mut y = body_top;
                                if !message.text.is_empty() {
                                    let galley = layout_text(
                                        ctx,
                                        &message.text,
                                        fonts::font_named(BODY_SIZE, fonts::READING),
                                        palette.ink,
                                        inner_width,
                                        Some(LINE_HEIGHT),
                                    );
                                    y += galley.size().y;
                                    let position = Pos2::new(inner_left, body_top);
                                    ui.push_id(summary_id.with("body"), |ui| {
                                        ui.shrink_clip_rect(body_clip);
                                        ui.multiply_opacity(opened);
                                        selectable::galley_at(ui, position, galley);
                                    });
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
                                        if body_painter.clip_rect().intersects(tile) {
                                            draw_queued_image(
                                                &body_painter,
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
                                if message.attachments.len() > images_count {
                                    if y > body_top {
                                        y += ATTACHMENT_GAP;
                                    }
                                    for attachment in &message.attachments {
                                        let (name, icon) = match attachment {
                                            WaitingAttachment::File(file) => (file.name.as_str(), "file"),
                                            WaitingAttachment::Audio(audio) => (audio.name.as_str(), "microphone"),
                                            WaitingAttachment::Image { .. } => continue,
                                        };
                                        let tile = Rect::from_min_size(
                                            Pos2::new(inner_left, y),
                                            Vec2::new(inner_width, FILE_HEIGHT),
                                        );
                                        if body_painter.clip_rect().intersects(tile) {
                                            widgets::card(
                                                &body_painter,
                                                tile,
                                                barehand_ui::theme::control_radius(FILE_HEIGHT),
                                                palette.side,
                                                palette.hair,
                                            );
                                            icons.paint_optical(
                                                ctx,
                                                &body_painter,
                                                icon,
                                                Rect::from_center_size(
                                                    Pos2::new(tile.left() + 15.0, tile.center().y),
                                                    Vec2::splat(14.0),
                                                ),
                                                palette.muted,
                                            );
                                            let name = widgets::truncated_line(
                                                ctx,
                                                name,
                                                fonts::font_named(12.5, fonts::READING),
                                                palette.soft,
                                                (inner_width - 36.0).max(0.0),
                                            );
                                            widgets::paint_label(
                                                &body_painter.with_clip_rect(tile.intersect(ui.clip_rect())),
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
                                    layout.send,
                                    "send",
                                    t(language, "Send now", "立即发送"),
                                    t(language, "Insert before the next model call", "在下一次模型调用前插入"),
                                    OutboxAction::SendNow(message.id),
                                ),
                                (
                                    layout.take,
                                    "take",
                                    t(language, "Take back", "取回"),
                                    t(language, "Edit this message", "编辑此消息"),
                                    OutboxAction::TakeBack(message.id),
                                ),
                            ] {
                                let Some(target) = target else {
                                    continue;
                                };
                                let enabled = can_steer || matches!(requested, OutboxAction::TakeBack(_));
                                let response =
                                    ui.interact_enabled(target, summary_id.with(verb), Sense::click(), enabled);
                                response.widget_info(|| {
                                    egui::WidgetInfo::labeled(egui::Role::Button, response.enabled(), label)
                                });
                                if response.gained_focus() {
                                    response.scroll_to_me(None);
                                }
                                let ink = widgets::paint_button(
                                    ui,
                                    target,
                                    &response,
                                    widgets::ButtonKind::Quiet,
                                    Palette {
                                        muted: palette.amber,
                                        ..palette
                                    },
                                );
                                let text = widgets::truncated_line(
                                    ctx,
                                    label,
                                    fonts::font_named(12.5, fonts::READING),
                                    Color32::WHITE,
                                    (target.width() - 4.0).max(0.0),
                                );
                                let position = widgets::label_body_top(
                                    &text,
                                    target.center().x - text.size().x * 0.5,
                                    target.center().y,
                                );
                                painter
                                    .with_clip_rect(target.intersect(ui.clip_rect()))
                                    .galley_with_override_text_color(
                                        position,
                                        text,
                                        if response.enabled() { ink } else { palette.faint },
                                    );
                                if response.clicked() {
                                    action = requested;
                                }
                                if response.enabled() {
                                    response.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(hint);
                                } else {
                                    response.on_disabled_hover_text(t(
                                        language,
                                        "Waiting for the current turn to be ready",
                                        "等待本轮准备就绪",
                                    ));
                                }
                            }
                        }
                        let (status, _) = ui.allocate_exact_size(Vec2::new(width, STATUS_HEIGHT), Sense::hover());
                        if ui.is_rect_visible(status) {
                            let text = widgets::truncated_line(
                                ctx,
                                group[0].mode.description(language),
                                fonts::font_named(12.5, fonts::READING),
                                palette.muted,
                                (width - BODY_LEFT).max(0.0),
                            );
                            widgets::paint_label(
                                &ui.painter().with_clip_rect(status),
                                status.left() + BODY_LEFT,
                                status.center().y,
                                text,
                            );
                        }
                    }
                });
            widgets::paint_scroll_fades(ui.painter(), &scroll, palette.bg);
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
        let uv = barehand_ui::widgets::cover_uv(size, rect.size());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_contiguous_delivery_mode_has_one_caption_in_fifo_order() {
        use WaitingMode::*;
        let messages = [Queue, Queue, Steer, Storing, Storing, Queue].map(|mode| WaitingMessage {
            id: 1,
            text: String::new(),
            mode,
            attachments: vec![],
        });
        assert_eq!(
            groups(&messages)
                .map(|chunk| (chunk[0].mode, chunk.len()))
                .collect::<Vec<_>>(),
            [(Queue, 2), (Steer, 1), (Storing, 2), (Queue, 1)]
        );
    }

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
                if width <= 240.0 && mode == WaitingMode::Queue {
                    assert_eq!(layout.height, 2.0 * SUMMARY_HEIGHT + BODY_GAP);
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
            for mode in [WaitingMode::Storing, WaitingMode::Queue, WaitingMode::Steer] {
                for width in [120.0, 240.0, 420.0] {
                    let messages = vec![WaitingMessage {
                        id: 7,
                        text: "地面 draft ".repeat(12),
                        mode,
                        attachments: vec![],
                    }];
                    for expanded in [HashSet::new(), HashSet::from([7])] {
                        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                            let measured = height(&ctx, width, &messages, &expanded, language);
                            assert_eq!(
                                measured,
                                STATUS_HEIGHT
                                    + row_height(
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
                                    rect,
                                    QueueView {
                                        session_id: "fixture",
                                        messages: &messages,
                                        expanded: &expanded,
                                        can_steer: true,
                                        images_dir: Path::new(".")
                                    },
                                    &mut IconCache::new(),
                                    Palette::dark(),
                                    language,
                                    &mut AttachmentImages::default()
                                ),
                                OutboxAction::None
                            );
                        });
                        if mode == WaitingMode::Queue && expanded.is_empty() && width >= 240.0 {
                            let atlas = ctx.fonts(|f| f.image());
                            let mut axes = Vec::new();
                            for shape in &output.shapes {
                                if let egui::Shape::Text(text) = &shape.shape {
                                    let action =
                                        [t(language, "Take back", "取回"), t(language, "Send now", "立即发送")]
                                            .contains(&text.galley.text());
                                    let axis = crate::test_support::text_body(text, &atlas, 1.0).center().y;
                                    let row = Rect::from_min_size(
                                        Pos2::new(12., 12.),
                                        Vec2::new(width - SCROLL_GUTTER, SUMMARY_HEIGHT),
                                    );
                                    let layout = summary_layout(row, &messages[0], action_widths(&ctx, language));
                                    let expected = if action {
                                        layout.take.unwrap()
                                    } else if text.galley.text() == mode.description(language) {
                                        Rect::from_min_size(
                                            row.min + Vec2::new(0., layout.height),
                                            Vec2::new(row.width(), STATUS_HEIGHT),
                                        )
                                    } else {
                                        layout.summary
                                    };
                                    axes.push((axis, expected.center().y));
                                }
                            }
                            output.textures_delta.clear();
                            assert_eq!(axes.len(), 4, "{language:?} {width}: {axes:?}");
                            assert!(
                                axes.iter().all(|(a, b)| (a - b).abs() <= 0.51),
                                "{language:?} {width}: {axes:?}"
                            );
                        }
                        assert!(output.shapes.iter().any(|s| matches!(&s.shape,
                            egui::Shape::Rect(panel) if panel.fill == Palette::dark().side)));
                        if width >= 240.0 {
                            assert!(output.shapes.iter().any(|s| matches!(&s.shape,
                                egui::Shape::Text(label) if label.galley.text() == mode.description(language))));
                            assert!(output.shapes.iter().any(|s| matches!(&s.shape,
                            egui::Shape::Text(label) if label.galley.text().starts_with('地') &&
                            label.galley.job.sections[0].format.font_id.family == fonts::named(fonts::READING))));
                        }
                        output.textures_delta.clear();
                    }
                }
            }
        }
        assert_eq!(image_rows_height(3, 20.0), 72.0);
    }

    #[test]
    fn dragging_waiting_text_copies_without_toggling_the_row() {
        use egui::{Event, Modifiers, PointerButton};
        for opened in [false, true] {
            let ctx = Context::default();
            fonts::install(&ctx);
            motion::set_enabled(&ctx, false);
            let mut messages = vec![WaitingMessage {
                id: 7,
                text: "before select after".into(),
                mode: WaitingMode::Steer,
                attachments: vec![],
            }];
            if opened {
                messages.extend((8..14).map(|id| WaitingMessage {
                    id,
                    text: format!("queued {id}"),
                    mode: WaitingMode::Queue,
                    attachments: vec![],
                }));
            }
            let expanded = if opened { HashSet::from([7]) } else { HashSet::new() };
            ctx.run_ui(Default::default(), |_| {}).textures_delta.clear();
            let full_height = height(&ctx, 360.0, &messages, &expanded, Language::English);
            let size = Vec2::new(360.0, full_height.min(140.0));
            let rect = Rect::from_min_size(Pos2::new(12.0, 40.0), size);
            let frame = |events| {
                let mut out = ctx.run_ui(
                    egui::RawInput {
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        backdrop(ui, rect, 8.0, Palette::dark());
                        let view = QueueView {
                            session_id: "a",
                            messages: &messages,
                            expanded: &expanded,
                            can_steer: true,
                            images_dir: Path::new("."),
                        };
                        assert_eq!(
                            draw(
                                ui,
                                rect,
                                view,
                                &mut IconCache::new(),
                                Palette::dark(),
                                Language::English,
                                &mut AttachmentImages::default()
                            ),
                            OutboxAction::None
                        );
                    },
                );
                out.textures_delta.clear();
                out
            };
            let output = frame(vec![]);
            assert!(
                output.shapes.iter().any(|shape| matches!(&shape.shape,
                    egui::Shape::Rect(panel) if panel.fill == Palette::dark().bg
                        && panel.corner_radius.nw == barehand_ui::theme::PANEL_RADIUS
                        && panel.rect.x_range() == rect.x_range()
                        && panel.rect.bottom() - f32::from(panel.corner_radius.sw)
                            >= rect.bottom() + 8.0 + f32::from(barehand_ui::theme::PANEL_RADIUS)
                )),
                "the queue must cover the composer's rounded top corners"
            );
            let text = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(label) if label.galley.text() == messages[0].text => Some(label),
                    _ => None,
                })
                .unwrap();
            let pos = |i| {
                text.pos
                    + text
                        .galley
                        .pos_from_cursor(egui::text::CCursor::new(i))
                        .center()
                        .to_vec2()
            };
            let button = |pos, pressed| Event::PointerButton {
                pos,
                pressed,
                button: PointerButton::Primary,
                modifiers: Modifiers::NONE,
            };
            frame(vec![Event::PointerMoved(pos(7)), button(pos(7), true)]);
            frame(vec![Event::PointerMoved(pos(13))]);
            frame(vec![button(pos(13), false)]);
            let copied = frame(vec![Event::Copy]).platform_output.commands;
            assert!(
                copied
                    .iter()
                    .any(|cmd| matches!(cmd, egui::OutputCommand::CopyText(s) if s == "select")),
                "opened={opened}: {copied:?}"
            );
        }
    }

    #[test]
    fn preparing_media_blocks_send_now_but_keeps_take_back_and_disclosure_accessible() {
        let ctx = Context::default();
        fonts::install(&ctx);
        motion::set_enabled(&ctx, false);
        let message = WaitingMessage {
            id: 80,
            text: "ready".into(),
            mode: WaitingMode::Queue,
            attachments: vec![],
        };
        let id = Id::unique(("outbox-toggle", "Q", message.id));
        let frame = |can_steer, events| {
            let mut action = OutboxAction::None;
            let input = egui::RawInput {
                events,
                ..Default::default()
            };
            ctx.run_ui(input, |ui| {
                action = draw(
                    ui,
                    Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 60.0)),
                    QueueView {
                        session_id: "Q",
                        messages: std::slice::from_ref(&message),
                        expanded: &HashSet::new(),
                        images_dir: Path::new("."),
                        can_steer,
                    },
                    &mut IconCache::new(),
                    Palette::dark(),
                    Language::English,
                    &mut AttachmentImages::default(),
                );
            })
            .drop_without_applying_deltas();
            action
        };
        for can_steer in [true, false, true] {
            assert_eq!(frame(can_steer, vec![]), OutboxAction::None);
            assert!(ctx.read_response(id).unwrap().enabled());
            assert!(ctx.read_response(id.with("take")).unwrap().enabled());
            let send = ctx.read_response(id.with("send")).unwrap();
            assert_eq!(send.enabled(), can_steer);
            let pos = send.rect.center();
            let button = |pressed| egui::Event::PointerButton {
                pos,
                pressed,
                button: egui::PointerButton::Primary,
                modifiers: egui::Modifiers::NONE,
            };
            assert_eq!(
                frame(can_steer, vec![egui::Event::PointerMoved(pos), button(true)]),
                OutboxAction::None
            );
            let expected = if can_steer {
                OutboxAction::SendNow(message.id)
            } else {
                OutboxAction::None
            };
            assert_eq!(frame(can_steer, vec![button(false)]), expected);
        }
    }

    #[test]
    fn expanding_a_queued_message_eases_its_row_height() {
        let ctx = Context::default();
        fonts::install(&ctx);
        motion::set_enabled(&ctx, true);
        let message = WaitingMessage {
            id: 11,
            text: "a queue item whose body takes a few lines to paint".into(),
            mode: WaitingMode::Queue,
            attachments: vec![],
        };
        let mut widths = [0.0, 0.0];
        let mut output = ctx.run_ui(egui::RawInput::default(), |_| {
            widths = action_widths(&ctx, Language::English);
        });
        output.textures_delta.clear();
        let row = |expanded: bool, time: f64, ctx: &Context| {
            let mut height = 0.0;
            let mut opened = 0.0;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    ..Default::default()
                },
                |_| {
                    (height, opened) = row_layout(ctx, 320.0, &message, expanded, widths);
                },
            );
            output.textures_delta.clear();
            (height, opened)
        };
        let (collapsed, opened_collapsed) = row(false, 0.0, &ctx);
        assert_eq!(
            opened_collapsed, 0.0,
            "a collapsed row shows no body and a full preview"
        );
        // The frame that flips the state starts the transition from the collapsed height; the
        // following frames ease toward the full body.
        let (started, opened_started) = row(true, 0.02, &ctx);
        assert!((started - collapsed).abs() < 0.01);
        assert!(opened_started <= 0.05, "the body has not appeared on the click frame");
        let (early, opened_early) = row(true, 0.06, &ctx);
        assert!(early > collapsed, "the body starts growing");
        assert!(
            opened_early > 0.0 && opened_early < 1.0,
            "the preview/body crossfade is under way"
        );
        let (mid, opened_mid) = row(true, 0.10, &ctx);
        assert!(mid > early, "the row height eases over the slide clock");
        assert!(
            opened_mid > opened_early,
            "the crossfade advances with the eased height"
        );
        let (settled, opened_settled) = row(true, 1.0, &ctx);
        assert!(settled > mid);
        assert_eq!(opened_settled, 1.0, "a settled row shows the full body and no preview");
        // A settled row is exactly the header plus the measured body: no residual offset.
        let mut measured_body = 0.0;
        let mut output = ctx.run_ui(egui::RawInput::default(), |_| {
            measured_body = body_height(&ctx, 320.0, &message);
        });
        output.textures_delta.clear();
        assert!((settled - collapsed - (BODY_GAP * 2.0 + measured_body)).abs() < 0.01);
        // Collapsing reverses on the same clock and ends back at the header only.
        let (closing, opened_closing) = row(false, 1.06, &ctx);
        assert!(closing < settled && closing >= collapsed);
        assert!(opened_closing < 1.0, "the body fades as the preview returns");
        let (closed, opened_closed) = row(false, 2.0, &ctx);
        assert!((closed - collapsed).abs() < 0.01);
        assert_eq!(opened_closed, 0.0);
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
                WaitingAttachment::File(PendingFile {
                    name: "notes.txt".to_owned(),
                    size: 12,
                    content: super::super::attachments::PendingFileContent::Text("hello".to_owned(), None),
                }),
            ],
        };
        assert_eq!(preview(&message, Language::English), "notes.txt, photo.png");
        let mut message = message;
        message.attachments.pop();
        assert!(matches!(
            preview(&message, Language::English),
            Cow::Borrowed("photo.png")
        ));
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
