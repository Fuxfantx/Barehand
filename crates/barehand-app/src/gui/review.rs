//! Shared visual vocabulary for the checkpoint and Git inspectors.
use barehand_ui::{fonts, motion, theme::Palette, widgets};
use egui::{Align, Color32, FontId, Galley, Painter, Pos2, Rect, Response, Stroke, Ui, Vec2};
use std::sync::Arc;

use super::workbench_header::LEFT_INSET;

pub(super) const ROW_HEIGHT: f32 = 28.0;
pub(super) const GAP: f32 = 8.0;
pub(super) const BADGE_HEIGHT: f32 = 19.0;
pub(super) const ITEM_PAD: f32 = 8.0;
pub(super) const CHIP_PAD: f32 = 6.0;
pub(super) const NODE_SIZE: f32 = 14.0;
const CARD_PAD: Vec2 = Vec2::new(12.0, 8.0);
const CARD_LINE: f32 = 20.0;
const TRACK_HEIGHT: f32 = 4.0;
pub(super) const OVERVIEW_HEIGHT: f32 = CARD_LINE + GAP + TRACK_HEIGHT + 2.0 * CARD_PAD.y;

pub(super) fn width(full: f32) -> f32 {
    (full - 2.0 * LEFT_INSET).max(0.0)
}

fn inset_x(rect: Rect, padding: f32) -> Rect {
    rect.shrink2(Vec2::new(padding.min(rect.width() * 0.5), 0.0))
}

/// Panel gutter → interactive row → content. Hover and selection always own the full row.
pub(super) fn inset(rect: Rect) -> Rect {
    inset_x(rect, LEFT_INSET)
}

pub(super) fn item(row: Rect) -> Rect {
    inset_x(row, ITEM_PAD)
}

pub(super) fn timeline_columns(row: Rect) -> (Rect, Rect) {
    let mut body = item(row);
    let node = take_left(&mut body, NODE_SIZE, GAP);
    (node, body)
}

pub(super) fn take_left(row: &mut Rect, width: f32, gap: f32) -> Rect {
    let mut head = *row;
    head.max.x = (row.left() + width.max(0.0)).min(row.right());
    row.min.x = (head.right() + gap).min(row.right());
    head
}

pub(super) fn row(ui: &mut Ui, height: f32) -> Rect {
    let (_, rect) = ui.allocate_space(Vec2::new(ui.available_width(), height));
    inset(rect)
}

/// A trailing slot and its gap consume at most the remaining space. Always split
/// the hit boxes and paint clips together, even below the minimum panel width.
pub(super) fn take_right(row: &mut Rect, width: f32, gap: f32) -> Rect {
    let mut tail = *row;
    tail.min.x = (row.right() - width.max(0.0)).max(row.left());
    row.max.x = (tail.left() - gap).max(row.left());
    tail
}

/// Match the actual upper and lower ink edges across proportional, mono and
/// fallback runs. Never let an ellipsis wider than its column overlap a neighbour.
pub(super) fn label(painter: &Painter, slot: Rect, align: Align, galley: Arc<Galley>) {
    if slot.is_positive() {
        let x = slot.left() + (slot.width() - galley.size().x) * align.to_factor();
        let pos = widgets::pixel_ink_top(&galley, x, slot.center().y);
        widgets::paint_galley(&painter.with_clip_rect(slot), pos, galley);
    }
}

pub(super) fn text_row(ui: &mut Ui, width: f32, text: &str, font: FontId, color: Color32, height: Option<f32>) {
    let galley = widgets::layout_text(ui.ctx(), text, font, color, width, height);
    let rect = row(ui, galley.size().y);
    widgets::paint_galley(&ui.painter_at(rect), rect.min, galley);
}

pub(super) fn timeline(ui: &Ui, response: &Response, selected: bool, first: bool, last: bool, palette: Palette) {
    let rect = response.rect;
    widgets::paint_selection_row(ui, rect, response, selected, palette, palette.select);
    let (node, _) = timeline_columns(rect);
    if !node.is_positive() {
        return;
    }
    let active = motion::row_selected(ui.ctx(), response.id.with("node"), selected);
    let center = node.center();
    let gap = ui.spacing().item_spacing.y * 0.5;
    let painter = ui.painter_at(rect.expand2(Vec2::new(0.0, gap)));
    let top = if first { center.y } else { rect.top() - gap };
    let bottom = if last { center.y } else { rect.bottom() + gap };
    painter.vline(center.x, top..=bottom, Stroke::new(1.0, palette.edge));
    let ink = palette.faint.lerp_to_gamma(palette.violet, active);
    painter.circle_filled(
        center,
        4.0 + active * 3.0,
        palette.bg.lerp_to_gamma(palette.violet.gamma_multiply(0.16), active),
    );
    painter.circle_filled(center, 3.0 + active, ink);
    painter.circle_filled(center, 1.75 * (1.0 - active), palette.bg);
}

pub(super) fn badge_font() -> FontId {
    FontId::new(11.0, fonts::named(fonts::MONO))
}

pub(super) fn badge_width(ui: &Ui, text: &str) -> f32 {
    widgets::line(ui.ctx(), text, badge_font(), Color32::WHITE)
        .size()
        .x
        .ceil()
        + 2.0 * CHIP_PAD
}

pub(super) fn badge(painter: &Painter, slot: Rect, text: &str, ink: Color32) {
    if !slot.is_positive() {
        return;
    }
    let galley = widgets::truncated_line(painter.ctx(), text, badge_font(), ink, slot.width());
    badge_label(painter, slot, galley, ink);
}

pub(super) fn badge_label(painter: &Painter, slot: Rect, galley: Arc<Galley>, ink: Color32) {
    if !slot.is_positive() {
        return;
    }
    let rect = Rect::from_center_size(slot.center(), Vec2::new(slot.width(), BADGE_HEIGHT.min(slot.height())));
    painter.rect_filled(rect, 5.0, ink.gamma_multiply(0.11));
    label(painter, rect, Align::Center, galley);
}

/// Keep the leaf identifiable even when the common repository prefix is much wider than the panel.
pub(super) fn path(painter: &egui::Painter, rect: Rect, path: &str, palette: Palette) -> bool {
    if !rect.is_positive() {
        return true;
    }
    let font = FontId::new(12.5, fonts::regular());
    let prefix = path.rfind(['/', '\\']).map_or(0, |i| i + 1);
    let (dir, leaf) = path.split_at(prefix);
    if dir.is_empty() {
        let galley = widgets::truncated_line(painter.ctx(), leaf, font, palette.ink, rect.width());
        let elided = galley.elided;
        label(painter, rect, Align::Min, galley);
        return elided;
    }
    let mut job = egui::text::LayoutJob::default();
    job.append(dir, 0.0, egui::TextFormat::simple(font.clone(), palette.muted));
    job.append(leaf, 0.0, egui::TextFormat::simple(font.clone(), palette.ink));
    job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width().max(0.0));
    let mut galley = painter.layout_job(job);
    let elided = galley.elided;
    if elided && !leaf.is_empty() {
        galley = widgets::truncated_line(painter.ctx(), leaf, font, palette.ink, rect.width());
    }
    label(painter, rect, Align::Min, galley);
    elided
}

pub(super) fn section(ui: &mut Ui, text: &str, count: usize, palette: Palette) {
    let rect = row(ui, 26.0);
    let painter = ui.painter_at(rect);
    let count = count.to_string();
    let width = badge_width(ui, &count).min(rect.width());
    let mut slot = rect;
    take_right(&mut slot, width, GAP);
    let title = widgets::truncated_line(
        ui.ctx(),
        text,
        FontId::new(12.0, fonts::named(fonts::SEMIBOLD)),
        palette.soft,
        slot.width(),
    );
    let start = (slot.left() + title.size().x.min(slot.width()) + GAP).min(rect.right() - width);
    label(&painter, slot, Align::Min, title);
    let badge_slot = Rect::from_min_size(Pos2::new(start, rect.top()), Vec2::new(width, rect.height()));
    badge(&painter, badge_slot, &count, palette.muted);
    if badge_slot.right() + GAP < rect.right() {
        painter.hline(
            badge_slot.right() + GAP..=rect.right(),
            rect.center().y,
            Stroke::new(1.0, palette.hair),
        );
    }
}

pub(super) fn two_line_card(ui: &mut Ui, palette: Palette, border: Color32) -> (Rect, Rect, Rect) {
    let (rect, mut top) = card(ui, 2.0 * (CARD_LINE + CARD_PAD.y), palette, border);
    top.max.y = top.center().y;
    (rect, top, top.translate(Vec2::new(0.0, CARD_LINE)))
}

fn card(ui: &mut Ui, height: f32, palette: Palette, border: Color32) -> (Rect, Rect) {
    let rect = row(ui, height);
    widgets::card(&ui.painter_at(rect), rect, 11.0, palette.raised, border);
    let inner = rect.shrink2(CARD_PAD.min(rect.size() * 0.5));
    (rect, inner)
}

pub(super) fn patch_frame(ui: &mut Ui, width: f32, palette: Palette, draw: impl FnOnce(&mut Ui, f32)) {
    if width < 1.0 {
        return;
    }
    let padding = 10.min(((width - 1.0) * 0.5) as i8);
    let inner = width - 2.0 * f32::from(padding);
    egui::Frame::new()
        .outer_margin(egui::Margin::symmetric(LEFT_INSET as i8, 0))
        .fill(palette.codebg)
        .corner_radius(barehand_ui::theme::ROW_RADIUS)
        .inner_margin(egui::Margin::symmetric(padding, 8))
        .show(ui, |ui| {
            ui.set_width(inner);
            draw(ui, inner);
        });
}

/// Give the two measures their natural widths. On narrow panels they share a second
/// line rather than competing with the title for fixed percentages of the same row.
pub(super) fn overview(ui: &mut Ui, title: &str, values: [(u64, String, Color32); 2], palette: Palette) -> Rect {
    let value_font = FontId::new(11.5, fonts::named(fonts::SEMIBOLD));
    let title_font = FontId::new(12.5, fonts::named(fonts::SEMIBOLD));
    let measure = |s: &str, font| widgets::line(ui.ctx(), s, font, Color32::WHITE).size().x.ceil();
    let widths = values.each_ref().map(|(_, text, _)| measure(text, value_font.clone()));
    let needed = widths.iter().sum::<f32>() + GAP;
    let available = (width(ui.available_width()) - 2.0 * CARD_PAD.x).max(0.0);
    let stacked = measure(title, title_font.clone()) + GAP + needed > available;
    let height = OVERVIEW_HEIGHT + if stacked { CARD_LINE } else { 0.0 };
    let (rect, inner) = card(ui, height, palette, palette.hair);
    let painter = ui.painter_at(rect);
    if !inner.is_positive() {
        return rect;
    }
    let mut heading = Rect::from_min_size(inner.min, Vec2::new(inner.width(), CARD_LINE));
    let amounts = if stacked {
        heading.translate(Vec2::new(0.0, heading.height()))
    } else {
        take_right(&mut heading, needed, GAP)
    };
    let title = widgets::truncated_line(ui.ctx(), title, title_font, palette.ink, heading.width());
    label(&painter, heading, Align::Min, title);
    let slots = widgets::fitted_columns(amounts, &widths, GAP);
    for (slot, (_, text, ink)) in slots.into_iter().zip(&values) {
        let galley = widgets::truncated_line(ui.ctx(), text, value_font.clone(), *ink, slot.width());
        label(&painter, slot, if stacked { Align::Center } else { Align::Max }, galley);
    }
    let track = Rect::from_min_size(
        inner.left_bottom() - Vec2::new(0.0, TRACK_HEIGHT),
        Vec2::new(inner.width(), TRACK_HEIGHT),
    );
    painter.rect_filled(track, 2.0, palette.hair);
    let weights = values.each_ref().map(|(count, _, _)| *count as f32);
    let gap = if weights.iter().all(|&w| w > 0.0) { 1.0 } else { 0.0 };
    for (slot, (count, _, ink)) in widgets::fitted_columns(track, &weights, gap).into_iter().zip(values) {
        if count > 0 && slot.is_positive() {
            painter.rect_filled(slot, 2.0, ink);
        }
    }
    rect
}

pub(super) fn stripe(painter: &egui::Painter, rect: Rect, ink: Color32) {
    painter.rect_filled(Rect::from_min_size(rect.min, Vec2::new(2.0, rect.height())), 0.0, ink);
}
