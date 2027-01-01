//! Small painting helpers shared by the window's screens.

use std::sync::Arc;

#[cfg(test)]
use egui::epaint::text::LayoutJob;
use egui::epaint::text::{TextFormat, TextWrapping};
use egui::scroll_area::ScrollBarVisibility;
use egui::{Color32, Context, FontId, Galley, Id, Painter, Pos2, Rect, Response, Stroke, StrokeKind, Ui, Vec2};

use crate::{
    fonts,
    icons::IconCache,
    motion,
    theme::{self, Palette},
};

/// The event filter for a text field that keeps its focus on a bare Escape, so the screen can
/// read the key and decide what it means (close the filter, dismiss a completion, restore the
/// address) instead of egui blurring the field before any code runs.
///
/// `TextEdit::event_filter` replaces the field's filter wholesale, and `EventFilter::default()`
/// has every key `false`. Starting from it would also take the arrow keys away from the caret and
/// hand them to egui's focus navigation, so this keeps the editor's own defaults and adds Escape.
pub fn escape_owning_filter() -> egui::EventFilter {
    egui::EventFilter {
        escape: true,
        horizontal_arrows: true,
        vertical_arrows: true,
        ..Default::default()
    }
}

pub const EDGE_FADE: f32 = 14.0;

/// Leave the first and last rows clear at the scroll limits. The two distances
/// also work for virtual lists that own their offset instead of using ScrollArea.
pub fn paint_edge_fades(painter: &Painter, view: Rect, background: Color32, above: f32, below: f32) {
    let height = EDGE_FADE.min(view.height() * 0.25);
    if height <= 0.0 || view.width() <= 0.0 || (above <= 0.0 && below <= 0.0) {
        return;
    }
    let mut mesh = egui::Mesh::default();
    for (y, direction, overflow) in [(view.top(), 1.0, above), (view.bottom(), -1.0, below)] {
        if overflow <= 0.0 {
            continue;
        }
        let strength = motion::smoothstep((overflow / height).min(1.0));
        for step in 0..=6 {
            let t = step as f32 / 6.0;
            let color = background.gamma_multiply(strength * motion::smoothstep(1.0 - t));
            let y = y + direction * height * t;
            let n = mesh.vertices.len() as u32;
            mesh.colored_vertex(Pos2::new(view.left(), y), color);
            mesh.colored_vertex(Pos2::new(view.right(), y), color);
            if step > 0 {
                mesh.add_triangle(n - 2, n - 1, n);
                mesh.add_triangle(n, n - 1, n + 1);
            }
        }
    }
    painter.add(mesh);
}

pub fn paint_scroll_fades<R>(painter: &Painter, scroll: &egui::scroll_area::ScrollAreaOutput<R>, background: Color32) {
    let view = scroll.inner_rect;
    let above = scroll.state.clamped_offset().y;
    paint_edge_fades(
        painter,
        view,
        background,
        above,
        scroll.content_size.y - view.height() - above,
    );
}

/// Shared by the pickers and menubar. Reserve icon space inside the field, not by
/// squeezing a themed text edit into a smaller, independently painted rectangle.
pub const SEARCH_HEIGHT: f32 = 36.0;
pub const SEARCH_INSET: egui::Margin = egui::Margin {
    left: 29,
    right: 10,
    top: 0,
    bottom: 0,
};

pub fn search_edit<'a>(
    value: &'a mut String,
    id: Id,
    hint: &'static str,
    palette: Palette,
    inset: egui::Margin,
) -> egui::TextEdit<'a> {
    egui::TextEdit::singleline(value)
        .id(id)
        .hint_text(hint)
        .font(FontId::new(13.0, crate::fonts::regular()))
        .text_color(palette.ink)
        .frame(
            egui::Frame::new()
                .fill(palette.fill)
                .corner_radius(theme::INPUT_RADIUS)
                .inner_margin(inset),
        )
        .align(egui::Align2::LEFT_CENTER)
        .min_size(Vec2::new(0.0, SEARCH_HEIGHT))
        .desired_width(f32::INFINITY)
}

pub fn place_search(
    ui: &mut Ui,
    icons: &mut IconCache,
    rect: Rect,
    edit: egui::TextEdit<'_>,
    palette: Palette,
) -> egui::Response {
    let response = ui.place(rect, edit);
    focus_ring(
        ui,
        response.id.with("field"),
        rect.shrink(0.5),
        f32::from(theme::INPUT_RADIUS),
        response.has_focus(),
        palette,
    );
    icons.paint_optical(
        ui.ctx(),
        ui.painter(),
        "search",
        Rect::from_center_size(Pos2::new(rect.left() + 16.0, rect.center().y), Vec2::splat(14.0)),
        palette.muted,
    );
    response
}

pub fn picker_search(
    ui: &mut Ui,
    value: &mut String,
    id: Id,
    hint: &'static str,
    palette: Palette,
    trailing: f32,
) -> Response {
    ui.add_sized(
        [(ui.available_width() - trailing).max(0.0), SEARCH_HEIGHT],
        search_edit(value, id, hint, palette, egui::Margin::symmetric(10, 0)),
    )
}

/// Lay out text with an explicit line box. Passing `line_height: None` uses the font's own metrics.
pub fn layout_text(
    ctx: &Context,
    text: &str,
    font_id: FontId,
    color: Color32,
    wrap_width: f32,
    line_height: Option<f32>,
) -> Arc<Galley> {
    let format = TextFormat {
        line_height,
        ..TextFormat::simple(font_id, color)
    };
    let wrap = TextWrapping {
        max_width: wrap_width,
        ..Default::default()
    };
    ctx.fonts_mut(|fonts| fonts.layout_text(text, format, wrap, true))
}

/// Lay out a single line with no wrapping and the font's own metrics.
pub fn line(ctx: &Context, text: &str, font_id: FontId, color: Color32) -> Arc<Galley> {
    layout_text(ctx, text, font_id, color, f32::INFINITY, None)
}

/// Format short measurements without allocating a temporary String on each paint.
pub fn value_line(ctx: &Context, value: impl std::fmt::Display, font: FontId, ink: Color32) -> Arc<Galley> {
    use std::io::Write as _;
    let mut bytes = [0; 32];
    let mut buf = bytes.as_mut_slice();
    if write!(buf, "{value}").is_err() {
        return line(ctx, &value.to_string(), font, ink);
    }
    let remaining = buf.len();
    let text = str::from_utf8(&bytes[..bytes.len() - remaining]).expect("Display writes UTF-8");
    line(ctx, text, font, ink)
}

/// Paint an already laid-out galley at a top-left point.
pub fn paint_galley(painter: &Painter, pos: Pos2, galley: Arc<Galley>) {
    painter.galley(pos, galley, Color32::PLACEHOLDER);
}

/// The optical band of a one-line label. The lower guide is the baseline; the upper guide is
/// placed so the band's centre is the centre of the font's logical line box. The top is therefore
/// independent of which glyphs the label happens to contain: measuring the rendered ink top made
/// a lowercase-only label such as `ace` sit visibly lower than `Typing`, and made the axis move
/// with pixel rounding at fractional scaling. Descenders still hang below the baseline.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextBand {
    pub top: f32,
    pub bottom: f32,
}

impl TextBand {
    pub fn center(self) -> f32 {
        (self.top + self.bottom) * 0.5
    }
}

/// Measure the line-box band of the first row. `y` is relative to the galley top.
pub fn text_band(galley: &Galley) -> Option<TextBand> {
    let row = galley.rows.first()?;
    let first = row.glyphs.first();
    let baseline = first
        .map(|glyph| row.pos.y + glyph.pos.y)
        .unwrap_or(row.pos.y + row.size.y * 0.7);
    // Use the font's logical line height, not the pixel-rounded row bounds or the glyph ink:
    // both change with the label's characters and with the current pixels-per-point.
    let line_height = if row.glyphs.is_empty() {
        row.size.y
    } else {
        row.glyphs
            .iter()
            .map(|glyph| glyph.line_height)
            .fold(galley.job.first_row_min_height, f32::max)
    };
    let center = row.pos.y + line_height * 0.5;
    let top = 2.0 * center - baseline;
    Some(TextBand { top, bottom: baseline })
}

/// A one-line label uses the shared logical axis. A wrapped label must center its entire
/// measured block; centering just the first row puts the last lines outside the control.
pub fn text_band_centered_top(galley: &Galley, x: f32, center_y: f32) -> Pos2 {
    if galley.rows.len() > 1 {
        return Pos2::new(x, center_y - galley.size().y * 0.5);
    }
    let band = text_band(galley).unwrap_or_else(|| {
        let ink = ink_bounds(galley);
        TextBand {
            top: ink.top(),
            bottom: ink.bottom(),
        }
    });
    Pos2::new(x, center_y - band.center())
}

/// Align by line box for controls whose baseline should not depend on their content.
pub fn paint_galley_text_band_centered(painter: &Painter, x: f32, center_y: f32, galley: Arc<Galley>) {
    painter.galley(
        text_band_centered_top(&galley, x, center_y),
        galley,
        Color32::PLACEHOLDER,
    );
}

/// A convenience for one-line chrome labels: lay out at the font's own metrics, paint, return the
/// occupied rect.
pub fn text(painter: &Painter, pos: Pos2, text: &str, font_id: FontId, color: Color32) -> Rect {
    let galley = line(painter.ctx(), text, font_id, color);
    let rect = Rect::from_min_size(pos, galley.size());
    painter.galley(pos, galley, color);
    rect
}

/// One line, with an ellipsis inside the caller's actual constraint. Unlike iterative string
/// trimming this performs one text layout and never splits UTF-8.
pub fn truncated_line(ctx: &Context, text: &str, font_id: FontId, color: Color32, width: f32) -> Arc<Galley> {
    let single;
    let text = if text.contains(['\n', '\r']) {
        single = text.replace(['\n', '\r'], " ");
        &single
    } else {
        text
    };
    let format = TextFormat::simple(font_id, color);
    let wrap = TextWrapping::truncate_at_width(width.max(0.0));
    ctx.fonts_mut(|fonts| fonts.layout_text(text, format, wrap, false))
}

/// A bounded chrome label whose regular and semibold faces share a baseline band. Keep the
/// animated tint and opacity out of the layout cache, and lay out only the visible weights.
pub fn paint_weighted_label(
    painter: &Painter,
    slot: Rect,
    label: &str,
    size: f32,
    align: egui::Align,
    ink: Color32,
    weight: f32,
) {
    paint_weights(painter, slot, label, size, ink, weight, |galley| {
        let x = slot.left() + align.to_factor() * (slot.width() - galley.size().x);
        label_body_top(galley, x, slot.center().y)
    });
}

fn paint_weights(
    painter: &Painter,
    slot: Rect,
    label: &str,
    size: f32,
    ink: Color32,
    weight: f32,
    position: impl Fn(&Galley) -> Pos2,
) -> bool {
    if !slot.is_positive() || !painter.clip_rect().intersects(slot) {
        return false;
    }
    let painter = painter.with_clip_rect(slot);
    let mut elided = false;
    for (bold, opacity) in [(false, 1.0 - weight), (true, weight)] {
        if opacity <= 0.001 {
            continue;
        }
        let family = if bold {
            crate::fonts::named(crate::fonts::SEMIBOLD)
        } else {
            crate::fonts::regular()
        };
        let galley = truncated_line(
            painter.ctx(),
            label,
            FontId::new(size, family),
            Color32::WHITE,
            slot.width(),
        );
        elided |= galley.elided;
        let pos = position(&galley);
        painter.add(egui::Shape::Text(
            egui::epaint::TextShape::new(pos, galley, Color32::PLACEHOLDER)
                .with_override_text_color(ink)
                .with_opacity_factor(opacity),
        ));
    }
    elided
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonKind {
    Secondary,
    Highlight,
    Quiet,
    Primary,
    /// Destructive action with a short-lived, reversible confirmation state.
    ConfirmDanger(bool),
    Danger,
    DangerPrimary,
}

/// A single state palette for hand-painted buttons across sheets, dialogs and workbench tools.
pub fn button_colors(palette: Palette, kind: ButtonKind, emphasis: f32) -> (Color32, Color32, bool) {
    let emphasis = emphasis.clamp(0.0, 1.0);
    match kind {
        ButtonKind::Secondary => (
            palette.fill.lerp_to_gamma(palette.fill_strong, emphasis),
            palette.ink,
            true,
        ),
        ButtonKind::Highlight => (palette.hover.lerp_to_gamma(palette.press, emphasis), palette.ink, false),
        ButtonKind::Quiet => (
            Color32::TRANSPARENT.lerp_to_gamma(palette.hover, emphasis),
            palette.muted.lerp_to_gamma(palette.ink, emphasis),
            false,
        ),
        ButtonKind::Primary => (
            palette.ink.lerp_to_gamma(palette.bg, 0.12 * emphasis),
            palette.bg,
            false,
        ),
        ButtonKind::ConfirmDanger(true) => (
            palette.ok.lerp_to_gamma(palette.ink, 0.10 * emphasis),
            if palette.dark { palette.bg } else { Color32::WHITE },
            false,
        ),
        ButtonKind::Danger | ButtonKind::ConfirmDanger(false) => {
            (palette.fill.lerp_to_gamma(palette.del, emphasis), palette.red, true)
        }
        ButtonKind::DangerPrimary => (
            palette.red.lerp_to_gamma(palette.ink, 0.10 * emphasis),
            if palette.dark { palette.bg } else { Color32::WHITE },
            false,
        ),
    }
}

/// The shared segmented pill grammar: one outer pill track, one sliding inner plate and
/// optically centered labels. Used by Settings, Usage and the model picker's effort control.
#[derive(Clone, Copy, Debug)]
pub struct SegMetrics {
    pub font_size: f32,
    pub padding_x: f32,
    pub gap: f32,
    pub outer_padding: f32,
    pub border: f32,
}

impl SegMetrics {
    pub fn settings() -> Self {
        Self {
            font_size: 13.5,
            padding_x: 9.0,
            gap: 1.0,
            outer_padding: 3.0,
            border: 1.0,
        }
    }

    pub fn usage() -> Self {
        Self {
            font_size: 12.5,
            padding_x: 9.0,
            gap: 1.0,
            outer_padding: 2.0,
            border: 1.0,
        }
    }

    /// Compact pill for narrow popovers such as the model picker's effort bar.
    pub fn compact() -> Self {
        Self {
            font_size: 12.0,
            padding_x: 8.0,
            gap: 1.0,
            outer_padding: 2.0,
            border: 1.0,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SegOption<'a> {
    pub label: &'a str,
    pub glyph: Option<&'a str>,
}

/// Immutable contents and stable identity of a segmented control.
pub struct SegControl<'a> {
    pub options: &'a [SegOption<'a>],
    pub selected: usize,
    pub metrics: SegMetrics,
    pub id: &'static str,
}

/// How a segmented pill uses the rect it is given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SegFit {
    /// Keep the measured label widths and hug the rect's right edge, as Settings rows do.
    Natural,
    /// Stretch the segments across the whole rect, so the pill reads as one full-width control
    /// (the model picker's reasoning-effort bar).
    Fill,
    /// Full-width navigation. Keep icon + title groups together; collapse the whole
    /// track to titles, then icons with accessible names, as the space runs out.
    FillIconLabels,
    /// Reserve half of one equal share for a trailing symbol. Give the text labels
    /// the rest, with even spacing around their measured widths.
    FillHalfLast,
}

const SEG_ICON: f32 = 16.0;
const SEG_PREFIX: f32 = SEG_ICON + 4.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SegmentFace {
    Icon,
    Label,
    Both,
}

fn segment_title_width(ui: &Ui, title: &str, size: f32) -> f32 {
    [fonts::regular(), fonts::named(fonts::SEMIBOLD)]
        .into_iter()
        .map(|family| {
            line(ui.ctx(), title, FontId::new(size, family), Color32::WHITE)
                .size()
                .x
        })
        .fold(0.0, f32::max)
}

fn segment_width(ui: &Ui, option: SegOption<'_>, metrics: SegMetrics, fit: SegFit) -> f32 {
    if option.glyph.is_some() {
        return 38.0;
    }
    if fit == SegFit::Natural {
        return segment_title_width(ui, option.label, metrics.font_size).ceil() + metrics.padding_x * 2.0;
    }
    // Filled tracks distribute spare space themselves. Keep fractional advances.
    let font = FontId::new(metrics.font_size, fonts::named(fonts::SEMIBOLD));
    line(ui.ctx(), option.label, font, Color32::WHITE).size().x
}

pub fn seg_width(ui: &Ui, options: &[SegOption], metrics: SegMetrics) -> f32 {
    options
        .iter()
        .map(|&option| segment_width(ui, option, metrics, SegFit::Natural))
        .sum::<f32>()
        + options.len().saturating_sub(1) as f32 * metrics.gap
        + (metrics.outer_padding + metrics.border) * 2.0
}

pub fn seg_thumb_color(palette: Palette) -> Color32 {
    if palette.dark {
        Color32::from_rgb(0x3b, 0x3b, 0x42)
    } else {
        Color32::WHITE
    }
}

/// Paint the segmented pill and return a newly clicked option's index. With [`SegFit::Natural`] a
/// pill narrower than `rect` hugs the caller's right edge. Filled controls keep equal
/// shares while the labels fit, then give unused space to longer labels.
pub fn paint_segmented(
    ui: &Ui,
    rect: Rect,
    control: SegControl<'_>,
    palette: Palette,
    mut icons: Option<&mut IconCache>,
    fit: SegFit,
) -> Option<usize> {
    let SegControl {
        options,
        selected,
        metrics,
        id,
    } = control;
    let id = Id::unique(id);
    if options.is_empty() || !rect.is_positive() {
        return None;
    }
    let painter = ui.painter();
    let inset = metrics.outer_padding + metrics.border;
    let navigation = fit == SegFit::FillIconLabels;
    let size = options.len() * if navigation { 2 } else { 1 };
    let mut common = [0.0; 24];
    let mut custom;
    let scratch = if let Some(scratch) = common.get_mut(..size) {
        scratch
    } else {
        custom = vec![0.0; size];
        &mut custom[..]
    };
    let (widths, titles) = scratch.split_at_mut(options.len());
    // Snap the two track edges first. Independent rounding of the plate, glyphs and
    // text when the parent scrolls can otherwise put them on different pixel axes.
    let (rect, padding) = if navigation {
        use egui::emath::GuiRounding as _;
        let scale = ui.ctx().pixels_per_point();
        let mut track = rect;
        track.min.y = track.top().round_to_pixels(scale);
        track.max.y = track.bottom().round_to_pixels(scale);
        (track, Vec2::new(inset, inset.round_to_pixels(scale)))
    } else {
        (rect, Vec2::splat(inset))
    };
    let inner = rect.shrink2(padding);
    let face = if navigation {
        // Reserve the larger weight so the glyph doesn't slide as the label crossfades.
        let room = inner.width() - metrics.gap * (widths.len() - 1) as f32;
        for ((width, title), option) in widths.iter_mut().zip(titles.iter_mut()).zip(options) {
            *title = segment_title_width(ui, option.label, metrics.font_size).ceil();
            *width = *title + 2.0 * metrics.padding_x;
        }
        let needed = widths.iter().sum::<f32>();
        if icons.is_none() || options.iter().any(|option| option.glyph.is_none()) {
            SegmentFace::Label
        } else if needed + widths.len() as f32 * SEG_PREFIX <= room {
            for width in &mut *widths {
                *width += SEG_PREFIX;
            }
            SegmentFace::Both
        } else if needed <= room {
            SegmentFace::Label
        } else {
            widths.fill(SEG_ICON);
            SegmentFace::Icon
        }
    } else {
        for (width, &option) in widths.iter_mut().zip(options) {
            let glyph = option.glyph.filter(|_| icons.is_some());
            *width = segment_width(ui, SegOption { glyph, ..option }, metrics, fit);
        }
        if icons.is_some() {
            SegmentFace::Icon
        } else {
            SegmentFace::Label
        }
    };
    let inner = fit_segments(inner, widths, metrics.gap, fit, metrics.padding_x);
    if !inner.is_positive() {
        return None;
    }
    let rect = inner.expand2(padding);
    let columns = column_rects(inner, widths, metrics.gap);
    let radius = rect.height() * 0.5;
    painter.rect_filled(rect, radius, palette.fill);
    painter.rect_stroke(
        rect,
        radius,
        Stroke::new(metrics.border, palette.hair),
        StrokeKind::Inside,
    );
    if selected < options.len()
        && let Some(target) = columns.clone().nth(selected)
    {
        // Animate inside the track. Moving a parent (e.g. an expanding picker) must not
        // make the plate chase its own control or clip it out of sight.
        let origin = inner.min.to_vec2();
        let mut plate = motion::selection_rect(ui.ctx(), id.with("seg-plate"), target.translate(-origin))
            .translate(origin)
            .intersect(inner);
        // Only the horizontal span slides. A DPI or height change takes effect immediately.
        plate.min.y = inner.top();
        plate.max.y = inner.bottom();
        if plate.is_positive() {
            painter.rect_filled(plate, inner.height() * 0.5, seg_thumb_color(palette));
        }
    }
    let mut clicked = None;
    for (index, (option, button)) in options.iter().zip(columns).enumerate() {
        if !button.is_positive() {
            continue;
        }
        let response = ui
            .interact(button, id.with(("seg", index)), egui::Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        focus_ring(
            ui,
            response.id.with("focus"),
            button,
            button.height() * 0.5,
            response.has_focus(),
            palette,
        );
        response.widget_info(|| {
            egui::WidgetInfo::selected(
                egui::Role::RadioButton,
                response.enabled(),
                selected == index,
                option.label,
            )
        });
        let selected_t = motion::toggle(ui.ctx(), response.id.with("label-selected"), index == selected);
        let hover = motion::hover(ui.ctx(), response.id.with("label-hover"), response.hovered());
        let color = palette.muted.lerp_to_gamma(palette.ink, selected_t.max(hover));
        let glyph = option.glyph.filter(|_| face != SegmentFace::Label);
        let icon_only = glyph.is_some() && face == SegmentFace::Icon;
        let axis = inner.center().y;
        let mut title = button;
        if let (Some(glyph), Some(icons)) = (glyph, icons.as_deref_mut()) {
            let mut center = Pos2::new(button.center().x, axis);
            if !icon_only {
                let width = titles[index];
                let left = center.x - (width + SEG_PREFIX) * 0.5;
                center.x = left + SEG_ICON * 0.5;
                title.min.x = left + SEG_PREFIX;
                title.max.x = title.min.x + width;
            }
            let size = if navigation { SEG_ICON } else { 17.0 };
            icons.paint_optical(
                ui.ctx(),
                &painter.with_clip_rect(button),
                glyph,
                Rect::from_center_size(center, Vec2::splat(size)),
                color,
            );
        }
        let needs_tip = icon_only
            || paint_weights(
                painter,
                title,
                option.label,
                metrics.font_size,
                color,
                selected_t,
                |galley| {
                    let left = title.center().x - galley.size().x * 0.5;
                    if navigation {
                        pixel_ink_top(galley, left, axis)
                    } else {
                        label_body_top(galley, left, title.center().y)
                    }
                },
            );
        if needs_tip {
            if response.has_focus() && !response.hovered() {
                response.show_tooltip_text(option.label);
            } else {
                response.clone().on_hover_text(option.label);
            }
        }
        if response.clicked() {
            clicked = Some(index);
        }
    }
    clicked
}

/// List rows share a fixed trailing hit target. Only the ink travels;
/// neither the hit box nor the neighbouring label changes width on hover.
pub fn trailing_action(ui: &Ui, row: &Response, id: Id) -> Response {
    use egui::emath::GuiRounding as _;
    let axis = row.rect.center().y.round_to_pixels(ui.ctx().pixels_per_point());
    let rect = Rect::from_center_size(Pos2::new(row.rect.right() - 15.0, axis), Vec2::splat(24.0));
    // A draggable parent must not claim a drag that starts on its menu button.
    let sense = if row.sense.senses_drag() {
        egui::Sense::click_and_drag()
    } else {
        egui::Sense::click()
    };
    ui.interact(rect, id, sense)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Slide the resting mark out as the action slides in, including keyboard focus.
pub fn trailing_reveal(row: &Response, button: &Response, keep_open: bool) -> f32 {
    let show = row.hovered() || row.has_focus() || button.hovered() || button.has_focus() || keep_open;
    motion::slide_hover(&row.ctx, button.id.with("reveal"), show)
}

/// One slot for a resting label and its menu. Reserve the wider face even at
/// the ends of the animation. Never ellipsize a measurement (it can lose its unit).
pub struct TrailingMenu {
    pub button: Response,
    meta: Option<(f32, Arc<Galley>)>,
}

impl TrailingMenu {
    pub fn new(ui: &Ui, row: &Response) -> Self {
        Self {
            button: trailing_action(ui, row, row.id.with("more")),
            meta: None,
        }
    }

    pub fn set_label(&mut self, label: Arc<Galley>, min_left: f32) {
        let x = self.button.rect.right() - 5.0 - label.size().x;
        self.meta = (x >= min_left).then_some((x, label));
    }

    pub fn left(&self) -> f32 {
        let edge = self.button.rect.left();
        self.meta.as_ref().map_or(edge, |(x, _)| edge.min(*x))
    }

    pub fn paint(
        self,
        ui: &Ui,
        painter: &Painter,
        icons: &mut IconCache,
        row: &Response,
        keep_open: bool,
        palette: Palette,
    ) -> Response {
        let button = self.button;
        let rect = button.rect;
        let reveal = trailing_reveal(row, &button, keep_open);
        let rest = 1.0 - reveal;
        if rest > 0.0
            && let Some((x, label)) = self.meta
        {
            let pos = label_body_top(&label, x, rect.center().y - motion::RISE_FROM * reveal);
            painter.galley_with_override_text_color(pos, label, palette.faint.gamma_multiply(rest));
        }
        let tint = paint_button(ui, rect, &button, ButtonKind::Quiet, palette);
        icons.paint_icon_faded(
            ui.ctx(),
            painter,
            "more",
            Rect::from_center_size(
                rect.center() + Vec2::new(0.0, motion::RISE_FROM * rest),
                Vec2::splat(16.0),
            ),
            tint,
            reveal,
        );
        button
    }
}

/// Paint the surface and return its text/icon colour. Focus, hover, press, disabled and radius
/// are handled here, not independently by each screen.
pub fn paint_button(ui: &Ui, rect: Rect, response: &Response, kind: ButtonKind, palette: Palette) -> Color32 {
    let hovered = response.enabled() && (response.hovered() || response.has_focus());
    let hover = motion::hover(ui.ctx(), response.id.with("hover"), hovered);
    let press = motion::hover(
        ui.ctx(),
        response.id.with("press"),
        response.enabled() && response.is_pointer_button_down_on(),
    );
    let emphasis = hover.max(press);
    let (fill, ink, outline) = if let ButtonKind::ConfirmDanger(armed) = kind {
        // Share one reversible clock for the plate, ink and hairline, not the deletion deadline.
        let t = motion::toggle(ui.ctx(), response.id.with("armed"), armed);
        let (fill, ink, _) = button_colors(palette, ButtonKind::Danger, emphasis);
        let (ok, on_ok, _) = button_colors(palette, ButtonKind::ConfirmDanger(true), emphasis);
        (fill.lerp_to_gamma(ok, t), ink.lerp_to_gamma(on_ok, t), 1.0 - t)
    } else {
        let (fill, ink, outlined) = button_colors(palette, kind, emphasis);
        (fill, ink, f32::from(outlined))
    };
    // FreeHand's `.btn:active` scales by 0.96 around the centre; scale is proportional so wide
    // and square buttons give the same visual feedback, and corner radius scales with it.
    let scale = 1.0 - 0.04 * press;
    let visual = Rect::from_center_size(rect.center(), rect.size() * scale);
    let radius = theme::control_radius(rect.height()) * scale;
    let mut painter = ui.painter().clone();
    let ink = if !response.enabled() && ui.is_enabled() {
        let opacity = ui.visuals().disabled_alpha();
        painter.multiply_opacity(opacity);
        ink.gamma_multiply(opacity)
    } else {
        ink
    };
    painter.rect_filled(visual, radius, fill);
    if outline > 0.0 {
        painter.rect_stroke(
            visual,
            radius,
            Stroke::new(1.0, palette.hair.gamma_multiply(outline)),
            StrokeKind::Inside,
        );
    }
    let focused = response.enabled() && response.has_focus();
    let focus = motion::row_hover(ui.ctx(), response.id.with("focus-ring"), focused);
    if focus > 0.0 {
        painter.rect_stroke(
            rect.expand(2.0),
            radius + 2.0,
            Stroke::new(1.5, palette.accent.gamma_multiply(focus)),
            StrokeKind::Inside,
        );
    }
    ink
}

/// Icon-only actions share the standard button target, surface and optical centering.
pub fn icon_button(
    ui: &Ui,
    icons: &mut IconCache,
    rect: Rect,
    id: Id,
    (glyph, size): (&str, f32),
    kind: ButtonKind,
    palette: Palette,
) -> Response {
    let response = button_target(ui, rect, id, true);
    let ink = paint_button(ui, rect, &response, kind, palette);
    let icon = Rect::from_center_size(rect.center(), Vec2::splat(size));
    icons.paint_optical(ui.ctx(), ui.painter(), glyph, icon, ink);
    response
}

pub const BUTTON_LABEL_PADDING: f32 = 20.0;

/// Natural width of a single-line action with the insets used by `paint_button_label`.
pub fn button_label_width(ctx: &Context, label: &str, font: FontId) -> f32 {
    let line = truncated_line(ctx, label, font, Color32::WHITE, f32::INFINITY);
    line.size().x.ceil() + BUTTON_LABEL_PADDING
}

pub const BUTTON_ICON: f32 = 18.0;
pub const BUTTON_ICON_GAP: f32 = 8.0;

pub fn button_font() -> FontId {
    FontId::new(theme::CONTROL_FONT, fonts::named(fonts::SEMIBOLD))
}

pub fn button_width(ui: &Ui, label: &str, icon: Option<&str>) -> f32 {
    let width = button_label_width(ui.ctx(), label, button_font());
    if icon.is_some() {
        width + BUTTON_ICON + BUTTON_ICON_GAP
    } else {
        width
    }
}

pub fn button_at(ui: &Ui, rect: Rect, label: &str, kind: ButtonKind, id: Id, palette: Palette) -> bool {
    button_at_enabled(ui, rect, label, kind, id, palette, true)
}

/// [`button_at`] for a control that is temporarily not available: the same paint and label
/// geometry, but no click or hover cursor while `enabled` is false.
pub fn button_at_enabled(
    ui: &Ui,
    rect: Rect,
    label: &str,
    kind: ButtonKind,
    id: Id,
    palette: Palette,
    enabled: bool,
) -> bool {
    let response = button_response(ui, rect, label, kind, id, palette, enabled);
    enabled && response.clicked()
}

pub fn button_target(ui: &Ui, rect: Rect, id: Id, enabled: bool) -> Response {
    let response = ui.interact_enabled(rect, id, egui::Sense::click(), enabled);
    if response.enabled() {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}

pub fn button_response(
    ui: &Ui,
    rect: Rect,
    label: &str,
    kind: ButtonKind,
    id: Id,
    palette: Palette,
    enabled: bool,
) -> egui::Response {
    let response = button_target(ui, rect, id, enabled);
    paint_button_label(ui, rect, &response, label, button_font(), kind, palette);
    response
}

pub fn small_button(ui: &mut Ui, label: &str, kind: ButtonKind, palette: Palette) -> bool {
    small_button_sized(ui, label, kind, palette, 26.0)
}

pub fn small_button_sized(ui: &mut Ui, label: &str, kind: ButtonKind, palette: Palette, height: f32) -> bool {
    let font = FontId::new(12.0, crate::fonts::regular());
    let width = button_label_width(ui.ctx(), label, font.clone()).min(ui.max_rect().width());
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, height.max(26.0)), egui::Sense::click());
    paint_button_label(ui, rect, &response, label, font, kind, palette);
    response.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

/// A semantic button label shares the icon/chip optical midline, not the font's leading box.
pub fn paint_button_label(
    ui: &Ui,
    rect: Rect,
    response: &Response,
    label: &str,
    font: FontId,
    kind: ButtonKind,
    palette: Palette,
) {
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, response.enabled(), label));
    if response.gained_focus() {
        response.scroll_to_me(None);
    }
    let color = paint_button(ui, rect, response, kind, palette);
    paint_action_content(ui, rect, label, font, color, 0.0, |_, _| {});
}

/// Center the whole action, including an optional leading icon. Latin labels share a
/// cap-height reference so neither ascenders nor descenders shift a sibling's baseline.
pub fn paint_action_content(
    ui: &Ui,
    rect: Rect,
    label: &str,
    font: FontId,
    color: Color32,
    prefix: f32,
    paint_prefix: impl FnOnce(&Painter, Pos2),
) {
    use egui::emath::GuiRounding as _;
    let galley = truncated_line(
        ui.ctx(),
        label,
        font,
        Color32::WHITE,
        (rect.width() - BUTTON_LABEL_PADDING - prefix).max(0.0),
    );
    let painter = ui.painter().with_clip_rect(rect);
    let axis = rect.center().y.round_to_pixels(galley.pixels_per_point);
    let left = rect.center().x - (prefix + galley.size().x) * 0.5;
    paint_prefix(&painter, Pos2::new(left, axis));
    let center = if label.is_ascii() {
        galley.size().y * 0.5 + egui::text_edit::galley_cap_ink_rise(&painter, &galley)
    } else {
        label_body_center(&galley)
    };
    painter.galley_with_override_text_color(Pos2::new(left + prefix, axis - center), galley, color);
}

/// The shared focus outline for the Workbench's filled fields: a one-pixel accent stroke that
/// fades on the control clock. Callers keep their resting fill and hairline; this only adds the
/// focus state, so every field focuses the same way.
pub fn focus_ring(ui: &Ui, id: Id, rect: Rect, radius: f32, focused: bool, palette: Palette) {
    let focus = motion::toggle(ui.ctx(), id.with("focus-ring"), focused);
    if focus > 0.01 {
        ui.painter().rect_stroke(
            rect,
            radius,
            Stroke::new(1.0, palette.accent.gamma_multiply(focus)),
            StrokeKind::Inside,
        );
    }
}

/// Reveal a keyboard-selected row immediately. Keyboard stepping is not travel; egui's
/// distance-based default scroll clock belongs to no Barehand surface. Real travel is driven by
/// `motion::travel`.
pub fn scroll_to_me_now(response: &Response, align: egui::Align) {
    response.scroll_to_me_animation(Some(align), egui::style::ScrollAnimation::none());
}

/// [`scroll_to_me_now`] for a rectangle rather than a widget response.
pub fn scroll_to_rect_now(ui: &Ui, rect: Rect, align: egui::Align) {
    ui.scroll_to_rect_animation(rect, Some(align), egui::style::ScrollAnimation::none());
}

/// Reveal a fixed-height option even when `ScrollArea::show_rows` has not built its widget.
/// Call at the start of the row callback, before the first visible item advances the cursor.
pub fn reveal_virtual_row(ui: &Ui, first: usize, target: usize, height: f32) {
    let dy = (target as f32 - first as f32) * (height + ui.spacing().item_spacing.y);
    let row = Rect::from_min_size(
        ui.cursor().min + Vec2::new(0.0, dy),
        Vec2::new(ui.available_width(), height),
    );
    ui.scroll_to_rect_animation(row, None, egui::style::ScrollAnimation::none());
}

/// A quiet navigation/list row. Selection and hover share the same restrained surface;
/// tinting at paint time keeps text layouts reusable throughout the animation.
pub fn paint_row(ui: &Ui, rect: Rect, response: &Response, selected: bool, palette: Palette) -> Color32 {
    paint_selection_row(ui, rect, response, selected, palette, palette.press)
}

/// Navigation, segmented views and file lists vary only in the selected surface.
pub fn paint_selection_row(
    ui: &Ui,
    rect: Rect,
    response: &Response,
    selected: bool,
    palette: Palette,
    surface: Color32,
) -> Color32 {
    let hover = motion::row_hover(
        ui.ctx(),
        response.id.with("row-hover"),
        response.enabled() && (response.hovered() || response.has_focus()),
    );
    let selected = motion::row_selected(ui.ctx(), response.id.with("row-selected"), selected);
    let down = motion::hover(
        ui.ctx(),
        response.id.with("row-press"),
        response.enabled() && response.is_pointer_button_down_on(),
    );
    let fill = surface
        .gamma_multiply(selected)
        .blend(palette.hover.gamma_multiply(hover))
        .blend(palette.press.gamma_multiply(down));
    let radius = theme::ROW_RADIUS;
    ui.painter().rect_filled(rect, radius, fill);
    let focused = response.enabled() && response.has_focus();
    let focus = motion::row_hover(ui.ctx(), response.id.with("focus-ring"), focused);
    if focus > 0.0 {
        ui.painter().rect_stroke(
            rect.shrink(1.0),
            theme::nested_radius(radius, 1.0),
            Stroke::new(1.0, palette.accent.gamma_multiply(focus)),
            StrokeKind::Inside,
        );
    }
    palette.soft.lerp_to_gamma(palette.ink, hover.max(selected))
}

/// A quick disclosure for standalone controls. Timeline arrows travel with their `Fold`.
pub fn disclosure(ui: &Ui, painter: &Painter, id: egui::Id, center: Pos2, open: bool, color: Color32) {
    disclosure_at(painter, center, motion::toggle(ui.ctx(), id.with("open"), open), color);
}

pub fn disclosure_at(painter: &Painter, center: Pos2, progress: f32, color: Color32) {
    let angle = progress * std::f32::consts::FRAC_PI_2;
    let (sin, cos) = angle.sin_cos();
    let rotate = |x: f32, y: f32| center + Vec2::new(x * cos - y * sin, x * sin + y * cos);
    painter.add(egui::Shape::line(
        vec![rotate(-2.0, -4.0), rotate(2.0, 0.0), rotate(-2.0, 4.0)],
        Stroke::new(1.2, color),
    ));
}

/// Draw a disclosure body in a real layout region whose height eases between collapsed and its
/// measured content height. Expansion and collapse are the same clip/fade of the same measured
/// body, so the rows below move with it instead of jumping when the fold state flips. `lift`
/// raises the painted body while it closes (and lets it settle from that offset when it opens)
/// without leaving a second, independently positioned copy of the body around.
///
/// Call it every frame, open or closed: a closed disclosure keeps a zero target registered so its
/// first open starts at zero instead of jumping straight to the fully open layout.
pub fn fold_body<R>(
    ui: &mut Ui,
    id: Id,
    open: bool,
    width: f32,
    lift: f32,
    trim_trailing: bool,
    draw: impl FnOnce(&mut Ui) -> R,
) -> Option<R> {
    let progress = motion::fraction(ui.ctx(), id.with("progress"), f32::from(open));
    Fold { id, open, progress }.show(ui, width, lift, trim_trailing, draw)
}

/// Custom-painted fold headers still have the same semantics as an egui CollapsingHeader.
/// Report the logical state, never the eased (and possibly reversing) arrow angle.
pub fn disclosure_info(response: &Response, label: &str, open: bool) {
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::DisclosureTriangle, response.enabled(), label));
    response
        .ctx
        .accesskit_node_builder(response.id, |node| node.set_expanded(open));
}

/// One sample drives the node's arrow, body clip, layout and opacity, even on reversal.
pub struct Fold {
    id: Id,
    open: bool,
    progress: f32,
}

pub fn fold_arrow(icons: &mut IconCache, painter: &Painter, center: Pos2, color: Color32, progress: f32) {
    icons.paint_rotated(
        painter.ctx(),
        painter,
        "chev",
        Rect::from_center_size(center, Vec2::splat(16.0)),
        color,
        progress * std::f32::consts::FRAC_PI_2,
    );
}

impl Fold {
    pub fn timeline(ctx: &Context, id: Id, open: bool, seconds: f32) -> Self {
        let progress = motion::fold_progress(ctx, id.with("progress"), f32::from(open), open, seconds);
        Self { id, open, progress }
    }

    pub fn describe(&self, response: &Response, label: &str) {
        disclosure_info(response, label, self.open);
    }

    pub fn arrow(&self, icons: &mut IconCache, painter: &Painter, center: Pos2, color: Color32) {
        fold_arrow(icons, painter, center, color, self.progress);
    }

    pub fn show<R>(
        self,
        ui: &mut Ui,
        width: f32,
        lift: f32,
        trim_trailing: bool,
        draw: impl FnOnce(&mut Ui) -> R,
    ) -> Option<R> {
        let Self { id, open, progress } = self;
        let ctx = ui.ctx().clone();
        if !open && progress <= 0.0 {
            return None;
        }
        let height_id = id.with("height");
        let stored = ctx.data(|data| data.get_temp::<f32>(height_id)).unwrap_or(0.0);
        let start = ui.cursor().min;
        // While open, use the height measured in this frame. A body that grows (streaming text, a
        // late tool result) must push the rows below immediately instead of being clipped for one
        // frame by last frame's measurement. During the eased transition the stored height is the
        // full extent that the clip interpolates.
        let fully_open = progress >= 1.0;
        // Fully open bodies can be taller than 100k points. Clip to the viewport, not a synthetic
        // maximum document height.
        let visible = if fully_open { f32::INFINITY } else { stored * progress };
        // Give decorations that overhang the body's left/right edge room for their overhang while
        // keeping the vertical clip (the unfold height).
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
        let mark = motion::mark(&ctx, layer);
        let result = draw(&mut child);
        if lift != 0.0 && progress < 1.0 {
            motion::transform_since(
                &ctx,
                layer,
                mark,
                egui::emath::TSTransform::from_translation(Vec2::new(0.0, -lift * (1.0 - progress))),
            );
        }
        let measured = child.min_rect().height().max(0.0);
        // An empty body is a valid measurement. A live fold can reuse its id after
        // the previous call's rows have gone away, even mid-transition.
        if measured != stored {
            ctx.data_mut(|data| data.insert_temp(height_id, measured));
        }
        let allocated = measured.min(visible);
        if allocated > 0.0 {
            ui.allocate_space(Vec2::new(width, allocated));
            // Allocation adds one full gap. Reveal it with the fold unless the child already includes it.
            let gap = ui.spacing().item_spacing.y;
            ui.add_space(-gap * if trim_trailing { 1.0 } else { 1.0 - progress });
        }
        Some(result)
    }
}

/// Top-left crop for conversation and queued attachment thumbnails.
pub fn cover_uv(size: Vec2, target: Vec2) -> Rect {
    let mut uv = Pos2::new(1.0, 1.0);
    if size.min_elem() > 0.0 && target.min_elem() > 0.0 {
        let ratio = (size.x / size.y) / (target.x / target.y);
        uv.x = ratio.recip().min(1.0);
        uv.y = ratio.min(1.0);
    }
    Rect::from_min_max(Pos2::ZERO, uv)
}

/// Shared blurred elevation for sheets and menus.
pub fn elevated_panel(painter: &Painter, rect: Rect, radius: f32, dark: bool, fill: Color32) {
    painter.add(theme::panel_shadow(dark).as_shape(rect, radius));
    painter.rect_filled(rect, radius, fill);
}

fn fit_segments(mut inner: Rect, widths: &mut [f32], gap: f32, fit: SegFit, padding_x: f32) -> Rect {
    let gaps = gap * widths.len().saturating_sub(1) as f32;
    if fit == SegFit::Natural {
        let natural = widths.iter().sum::<f32>() + gaps;
        let deficit = natural - inner.width();
        if deficit > 0.0 {
            // Compress the shared padding first. Scaling whole buttons immediately
            // truncates long labels while short ones still have room to spare.
            let trim = (deficit / widths.len() as f32).min(2.0 * padding_x);
            for width in widths {
                *width = (*width - trim).max(0.0);
            }
        } else {
            inner.min.x = inner.right() - natural;
        }
        return inner;
    }
    let mut room = (inner.width() - gaps).max(0.0);
    let equal = room / widths.len() as f32;
    let labels = if fit == SegFit::FillHalfLast && widths.len() > 1 {
        let (symbol, labels) = widths.split_last_mut().unwrap();
        *symbol = equal * 0.5;
        room -= *symbol;
        labels
    } else if widths.iter().all(|&w| w <= equal) {
        widths.fill(equal);
        return inner;
    } else {
        widths
    };
    let extra = room - labels.iter().sum::<f32>();
    if extra >= 0.0 {
        let padding = extra / labels.len() as f32;
        for width in labels {
            *width += padding;
        }
    } else {
        let scale = room / (room - extra);
        for width in labels {
            *width *= scale;
        }
    }
    inner
}

/// Divide all available width by relative weight. Clamp the gaps before distributing
/// space, and let the last edge absorb any floating-point rounding.
pub fn column_rects(rect: Rect, preferred: &[f32], gap: f32) -> impl Iterator<Item = Rect> + Clone + '_ {
    let count = preferred.len();
    let gaps = count.saturating_sub(1);
    let gap = gap.max(0.0).min(rect.width().max(0.0) / gaps.max(1) as f32);
    let room = (rect.width() - gap * gaps as f32).max(0.0);
    let total = preferred.iter().map(|w| w.max(0.0)).sum::<f32>();
    let mut x = rect.left();
    preferred.iter().enumerate().map(move |(i, w)| {
        let fraction = if total > 0.0 {
            w.max(0.0) / total
        } else {
            1.0 / count as f32
        };
        let right = if i + 1 == count {
            rect.right()
        } else {
            (x + room * fraction).min(rect.right())
        };
        let column = Rect::from_min_max(Pos2::new(x, rect.top()), Pos2::new(right, rect.bottom()));
        x = (right + gap).min(rect.right());
        column
    })
}

pub fn fitted_columns<const N: usize>(rect: Rect, preferred: &[f32; N], gap: f32) -> [Rect; N] {
    let mut columns = column_rects(rect, preferred, gap);
    std::array::from_fn(|_| columns.next().unwrap())
}

pub fn card(painter: &Painter, rect: Rect, radius: f32, fill: Color32, border: Color32) {
    painter.rect_filled(rect, radius, fill);
    if border.a() != 0 {
        painter.rect_stroke(rect, radius, Stroke::new(1.0, border), StrokeKind::Inside);
    }
}

pub fn wash(painter: &Painter, rect: Rect, radius: f32, color: Color32) {
    if color.a() > 0 {
        painter.rect_filled(rect, radius, color);
    }
}

/// Centre a rectangle of `size` inside `parent`.
pub fn centered(parent: Rect, size: egui::Vec2) -> Rect {
    Rect::from_center_size(parent.center(), size)
}

fn scrollbars_policy_id() -> Id {
    Id::unique("barehand-system-scrollbars-always-visible")
}

/// Mirror the Windows "Always show scroll bars" accessibility preference into one context value.
/// Every `ScrollArea` in the window reads the policy through [`scroll_bar_visibility`].
pub fn set_always_show_scrollbars(ctx: &Context, always: bool) {
    if ctx.data(|data| data.get_temp::<bool>(scrollbars_policy_id())) == Some(always) {
        return;
    }
    ctx.data_mut(|data| data.insert_temp(scrollbars_policy_id(), always));
}

/// The single scroll-bar policy for the interface: visible at rest when Windows asks for always
/// visible bars, otherwise only while the area is actually scrolling.
pub fn scroll_bar_visibility(ctx: &Context) -> ScrollBarVisibility {
    if ctx.data(|data| data.get_temp::<bool>(scrollbars_policy_id()).unwrap_or(false)) {
        ScrollBarVisibility::AlwaysVisible
    } else {
        ScrollBarVisibility::WhenScrolling
    }
}

/// Whether Windows asked for always-visible scroll bars, for the few painted scroll bars that do
/// not live inside an egui `ScrollArea`.
pub fn scrollbars_always_visible(ctx: &Context) -> bool {
    ctx.data(|data| data.get_temp::<bool>(scrollbars_policy_id()).unwrap_or(false))
}

/// Shared ratios for inline code chips. Deriving the chip from the font size keeps Markdown
/// spans and composer shortcut keys the same shape at every reading size.
pub const INLINE_CODE_RADIUS_RATIO: f32 = 0.42;
pub const INLINE_CODE_PAD_Y_RATIO: f32 = 0.22;
/// Inline code takes twice the horizontal inner padding of the vertical padding. Both derive from
/// the font size, never from the glyph advance, so the chip reads as a chip beside prose and gives
/// its first/last glyph the same visual room as the text line above and below.
pub const INLINE_CODE_PAD_X_OF_PAD_Y: f32 = 2.0;

/// Horizontal padding and corner radius for a chip at `font_size`.
pub fn inline_code_metrics(font_size: f32) -> (f32, f32) {
    let pad_y = (font_size * INLINE_CODE_PAD_Y_RATIO).max(1.0);
    (
        (pad_y * INLINE_CODE_PAD_X_OF_PAD_Y).max(0.4),
        (font_size * INLINE_CODE_RADIUS_RATIO).max(3.0),
    )
}

/// Width of a chip around `text_width` of code at `font_size`.
pub fn inline_code_width(text_width: f32, font_size: f32) -> f32 {
    text_width + inline_code_metrics(font_size).0 * 2.0
}

/// The baseline offset of a laid-out single-line galley.
pub fn galley_baseline(galley: &Galley) -> f32 {
    galley
        .rows
        .first()
        .map(|row| row.pos.y + row.glyphs.first().map(|glyph| glyph.pos.y).unwrap_or(row.size.y * 0.5))
        .unwrap_or(galley.size().y * 0.5)
}

/// Keep line numbers on the first code baseline, even if the line is just
/// punctuation or starts with a fallback glyph. Do not centre on its ink.
pub fn gutter_number_top(code: Option<&Galley>, number: &Galley, y: f32, line_height: f32) -> f32 {
    let baseline = code
        .filter(|g| g.rows.first().is_some_and(|r| !r.glyphs.is_empty()))
        .map_or_else(
            || {
                let size = number.job.sections.first().map_or(0.0, |s| s.format.font_id.size);
                line_height * 0.5 + crate::fonts::code_baseline(size)
            },
            galley_baseline,
        );
    y + baseline - galley_baseline(number)
}

/// Mesh bounds including transparent bearings, or the logical box for whitespace.
pub fn ink_bounds(galley: &Galley) -> Rect {
    if galley.mesh_bounds.is_positive() {
        galley.mesh_bounds
    } else {
        Rect::from_min_size(Pos2::ZERO, galley.size())
    }
}

/// Center the visible letter bodies. A Latin descender must not lift the whole
/// line; ideographs use their own ink, not the Latin font's baseline.
pub fn label_body_center(galley: &Galley) -> f32 {
    label_axis(galley, false)
}

fn label_axis(galley: &Galley, include_tails: bool) -> f32 {
    // Round in the same order as epaint. Mixed fallback runs can have different baselines.
    let scale = galley.pixels_per_point;
    let mut top = f32::INFINITY;
    let mut bottom = f32::NEG_INFINITY;
    for row in &galley.rows {
        for glyph in &row.glyphs {
            let uv = glyph.uv_rect;
            let [first, end] = uv.ink_rows;
            if first >= end {
                continue;
            }
            let origin = row.pos.y * scale + ((glyph.pos.y + uv.offset.y) * scale).round();
            let lo = origin + f32::from(first);
            let hi = origin + f32::from(end);
            let hi = if !include_tails && glyph.chr.is_ascii() {
                hi.min((row.pos.y + glyph.pos.y) * scale)
            } else {
                hi
            };
            if hi > lo {
                top = top.min(lo);
                bottom = bottom.max(hi);
            }
        }
    }
    if bottom > top {
        (top + bottom) / (2.0 * scale)
    } else {
        ink_bounds(galley).center().y
    }
}

pub fn label_body_top(galley: &Galley, x: f32, axis: f32) -> Pos2 {
    Pos2::new(x, axis - label_body_center(galley))
}

pub fn paint_label(painter: &Painter, x: f32, axis: f32, galley: Arc<Galley>) {
    paint_galley(painter, label_body_top(&galley, x, axis), galley);
}

pub fn ink_center_y(galley: &Galley) -> f32 {
    label_axis(galley, true)
}

/// Static row labels share one physical axis. Coverage is an integral number
/// of pixels, so even and odd heights can differ by half a pixel. Resolve ties
/// consistently, including above the origin while scrolling.
pub fn pixel_ink_top(galley: &Galley, x: f32, axis: f32) -> Pos2 {
    let scale = galley.pixels_per_point;
    let center = (ink_center_y(galley) * scale * 2.0).round() * 0.5;
    Pos2::new(x, (axis * scale - center + 0.5).floor() / scale)
}

pub fn ink_centered_top(galley: &Galley, x: f32, center_y: f32) -> Pos2 {
    Pos2::new(x, center_y - ink_center_y(galley))
}

pub fn paint_galley_ink_centered(painter: &Painter, x: f32, center_y: f32, galley: Arc<Galley>) {
    paint_galley(painter, ink_centered_top(&galley, x, center_y), galley);
}

/// Share the visible top/bottom axis, independent of the font fallback and SVG viewBox.
pub fn label_with_icon(
    painter: &Painter,
    icons: &mut IconCache,
    slot: Rect,
    galley: Arc<Galley>,
    icon: &str,
    side: f32,
    color: Color32,
) {
    let axis = slot.center().y;
    painter.galley(ink_centered_top(&galley, slot.left(), axis), galley, color);
    let center = Pos2::new(slot.right() - side * 0.5, axis);
    icons.paint_optical(
        painter.ctx(),
        painter,
        icon,
        Rect::from_center_size(center, Vec2::splat(side)),
        color,
    );
}

/// Vertical center of a row's logical line box. Descenders (`g`, `p`, `y`, commas) hang below the
/// baseline and must not lift the whole label away from the icon or control it shares a row with.
pub fn midline_center(galley: &Galley) -> f32 {
    text_band(galley).map_or_else(|| galley.size().y * 0.5, |band| band.center())
}

/// Top-left that puts a label's main body on `center_y`. Use this for interface rows that pair a
/// label with an icon, chevron or button; the descender tail is allowed to sit below the axis.
pub fn midline_centered_top(galley: &Galley, x: f32, center_y: f32) -> Pos2 {
    Pos2::new(x, center_y - midline_center(galley))
}

/// Paint a one-line interface label by its main body midline.
pub fn paint_galley_midline_centered(painter: &Painter, x: f32, center_y: f32, galley: Arc<Galley>) {
    painter.galley(midline_centered_top(&galley, x, center_y), galley, Color32::PLACEHOLDER);
}

/// Keep the plate on the row axis and the text on the baseline shared by its sibling chips.
pub fn paint_inline_code(
    painter: &Painter,
    x: f32,
    center_y: f32,
    baseline: f32,
    galley: Arc<Galley>,
    fill: Color32,
) -> f32 {
    let font_size = galley.job.sections.first().map_or(0.0, |s| s.format.font_id.size);
    let font_height = galley
        .rows
        .first()
        .and_then(|row| row.glyphs.first())
        .map_or(galley.size().y, |g| g.font_height);
    let (pad_x, radius) = inline_code_metrics(font_size);
    let width = galley.size().x + 2.0 * pad_x;
    let height = font_height + (font_size * INLINE_CODE_PAD_Y_RATIO).max(1.0) * 2.0;
    let rect = Rect::from_center_size(Pos2::new(x + width * 0.5, center_y), Vec2::new(width, height));
    painter.rect_filled(rect, radius, fill);
    painter.galley(
        Pos2::new(x + pad_x, baseline - galley_baseline(&galley)),
        galley,
        Color32::PLACEHOLDER,
    );
    width
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destructive_confirmation_eases_both_ways_and_respects_reduced_motion() {
        let ctx = Context::default();
        motion::set_enabled(&ctx, true);
        let palette = Palette::light();
        let frame = |time: f64, armed| {
            let mut ink = Color32::TRANSPARENT;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    ..Default::default()
                },
                |ui| {
                    let (rect, response) = ui.allocate_exact_size(Vec2::new(140.0, 30.0), egui::Sense::click());
                    ink = paint_button(ui, rect, &response, ButtonKind::ConfirmDanger(armed), palette);
                },
            );
            output.textures_delta.clear();
            ink
        };
        let red = frame(0.0, false);
        assert_eq!(red, palette.red);
        // Advance at 60 Hz: the motion clock clamps long gaps and includes this frame's dt.
        let step = |tick: u32, armed| frame(f64::from(tick) / 60.0, armed);
        let forward = step(1, true);
        let mut ready = forward;
        for tick in 2..=14 {
            ready = step(tick, true);
        }
        assert_eq!(ready, button_colors(palette, ButtonKind::ConfirmDanger(true), 0.0).1);
        assert_ne!(forward, red);
        assert_ne!(forward, ready);
        let backward = step(15, false);
        assert_ne!(backward, ready);
        assert_ne!(backward, red);
        for tick in 16..=28 {
            step(tick, false);
        }
        assert_eq!(step(29, false), red);
        motion::set_enabled(&ctx, false);
        assert_eq!(frame(0.51, true), ready);
        assert_eq!(frame(0.52, false), red);
    }

    #[test]
    fn a_selected_row_appears_at_once_and_releases_without_moving_targets() {
        let ctx = Context::default();
        motion::set_enabled(&ctx, true);
        let rect = Rect::from_min_size(Pos2::new(20.0, 30.0), Vec2::new(200.0, 34.0));
        let frame = |time, selected| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    ..Default::default()
                },
                |ui| {
                    let response = ui.interact(rect, egui::Id::unique("row-motion"), egui::Sense::click());
                    paint_row(ui, rect, &response, selected, Palette::dark());
                    assert_eq!(response.rect, rect);
                },
            );
            let fill = output
                .shapes
                .iter()
                .find_map(|shape| {
                    if let egui::Shape::Rect(shape) = &shape.shape {
                        Some(shape.fill)
                    } else {
                        None
                    }
                })
                .unwrap();
            let delay = output.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
            output.textures_delta.clear();
            (fill, delay)
        };
        frame(0.0, false);
        assert_eq!(
            frame(0.06, true).0,
            Palette::dark().press,
            "selection lights up at once"
        );
        let releasing = frame(0.08, false);
        assert!(releasing.0.a() > 0 && releasing.0.a() < Palette::dark().press.a());
        for step in 1..=30 {
            frame(0.08 + step as f64 * 0.02, false);
        }
        let settled = frame(1.0, false);
        assert_eq!(settled.0, Color32::TRANSPARENT);
        assert!(settled.1 > std::time::Duration::from_secs(1));
        motion::set_enabled(&ctx, false);
        assert_eq!(frame(1.1, true).0, Palette::dark().press);
    }

    #[test]
    fn uniform_text_shares_owned_jobs_but_not_distinct_metrics_or_wrap_rules() {
        egui::__run_test_ui(|ui| {
            let font = FontId::proportional(13.0);
            let color = Color32::WHITE;
            let ctx = ui.ctx();
            for text in ["", "中文 ∞", "one\ntwo", "long text that needs a few lines"] {
                let plain = layout_text(ctx, text, font.clone(), color, 36.01, Some(19.0));
                let mut job = LayoutJob::simple(text.to_owned(), font.clone(), color, 36.0);
                job.sections[0].format.line_height = Some(19.0);
                let owned = ctx.fonts_mut(|fonts| fonts.layout_job(job));
                assert!(Arc::ptr_eq(&plain, &owned));
                for other in [
                    layout_text(ctx, text, font.clone(), color, 36.0, None),
                    layout_text(ctx, text, font.clone(), color, 38.0, Some(19.0)),
                    layout_text(ctx, text, font.clone(), Color32::RED, 36.0, Some(19.0)),
                ] {
                    assert!(!Arc::ptr_eq(&plain, &other));
                }
                let mut job = LayoutJob::simple_singleline(text.replace('\n', " "), font.clone(), color);
                job.wrap = TextWrapping::truncate_at_width(36.0);
                let owned = ctx.fonts_mut(|fonts| fonts.layout_job(job));
                let clipped = truncated_line(ctx, text, font.clone(), color, 36.0);
                assert!(Arc::ptr_eq(&owned, &clipped));
                assert!(clipped.rows.len() <= 1);
            }
        });
    }

    #[test]
    fn a_zero_width_spacer_can_reserve_a_chip_margin() {
        egui::__run_test_ui(|ui| {
            let font = FontId::new(13.0, egui::FontFamily::Proportional);
            let plain = ui
                .painter()
                .layout_no_wrap("AB".to_owned(), font.clone(), Color32::WHITE);
            let mut job = LayoutJob::default();
            job.append(
                "A",
                0.0,
                TextFormat {
                    font_id: font.clone(),
                    ..Default::default()
                },
            );
            job.append(
                "\u{200B}",
                0.0,
                TextFormat {
                    font_id: font.clone(),
                    extra_letter_spacing: 4.0,
                    ..Default::default()
                },
            );
            job.append(
                "B",
                0.0,
                TextFormat {
                    font_id: font,
                    ..Default::default()
                },
            );
            let spaced = ui.painter().layout_job(job);
            assert!(
                spaced.size().x >= plain.size().x + 3.5,
                "plain {} spaced {}",
                plain.size().x,
                spaced.size().x
            );
        });
    }

    #[test]
    fn a_gutter_number_shares_the_first_code_baseline() {
        egui::__run_test_ui(|ui| {
            let font = FontId::new(12.5, egui::FontFamily::Monospace);
            let code = layout_text(
                ui.ctx(),
                "line 01 alpha",
                font.clone(),
                Color32::WHITE,
                f32::INFINITY,
                Some(20.0),
            );
            let number = ui.painter().layout_no_wrap("12".to_owned(), font, Color32::WHITE);
            for y in [0.0, 123.0, 1_000.0] {
                let top = gutter_number_top(Some(&code), &number, y, 20.0);
                let code_center = y + galley_baseline(&code);
                let number_center = top + galley_baseline(&number);
                assert!(
                    (code_center - number_center).abs() < 0.25,
                    "y {y}: code {code_center}, number {number_center}"
                );
            }
        });
    }
    #[test]
    fn fitted_columns_never_escape_the_container() {
        for width in [0.0, 1.0, 20.0, 119.5, 300.0, 720.0] {
            let parent = Rect::from_min_size(Pos2::new(30.0, 20.0), Vec2::new(width, 28.0));
            let columns = fitted_columns(parent, &[78.0, 130.0, 38.0], 3.0);
            assert_eq!(columns.len(), 3);
            for column in &columns {
                assert!(column.width() >= 0.0);
                assert!(column.left() >= parent.left() - 0.001);
                assert!(column.right() <= parent.right() + 0.001);
            }
            assert!((columns.last().unwrap().right() - parent.right()).abs() < 0.001);
            for pair in columns.windows(2) {
                assert!(pair[0].right() <= pair[1].left());
            }
        }
    }

    #[test]
    fn filled_segments_share_surplus_before_truncating_long_labels() {
        let parent = Rect::from_min_size(Pos2::ZERO, Vec2::new(100.0, 20.0));
        for (mut widths, expected) in [
            ([20.0, 10.0], [50.0, 50.0]),
            ([20.0, 60.0], [30.0, 70.0]),
            ([30.0, 120.0], [20.0, 80.0]),
        ] {
            fit_segments(parent, &mut widths, 0.0, SegFit::Fill, 0.0);
            assert_eq!(widths, expected);
        }
    }

    #[test]
    fn compressed_segments_spend_padding_before_clipping_ink() {
        let parent = Rect::from_min_size(Pos2::ZERO, Vec2::new(152.0, 28.0));
        let mut widths = [38.0, 138.0];
        let inner = fit_segments(parent, &mut widths, 0.0, SegFit::Natural, 9.0);
        assert_eq!(inner, parent);
        assert_eq!(widths, [26.0, 126.0]);
    }

    #[test]
    fn natural_columns_keep_the_label_gap_and_stay_inside_a_wide_row() {
        let parent = Rect::from_min_size(Pos2::new(40.0, 10.0), Vec2::new(320.0, 28.0));
        let mut preferred = [58.0, 96.0, 104.0];
        let inner = fit_segments(parent, &mut preferred, 1.0, SegFit::Natural, 9.0);
        let columns = fitted_columns(inner, &preferred, 1.0);
        assert_eq!(columns.len(), 3);
        // Each segment keeps exactly its measured width: the gap between labels does not grow
        // with the row, which is what made a wide control read as separate buttons.
        for (column, width) in columns.iter().zip(preferred) {
            assert!((column.width() - width).abs() < 0.001, "{column:?} vs {width}");
        }
        for pair in columns.windows(2) {
            assert!((pair[1].left() - pair[0].right() - 1.0).abs() < 0.001);
        }
        assert!((columns.last().unwrap().right() - parent.right()).abs() < 0.001);
        assert!(columns[0].left() > parent.left());
        let narrow = Rect::from_min_size(Pos2::new(40.0, 10.0), Vec2::new(120.0, 28.0));
        let inner = fit_segments(narrow, &mut preferred, 1.0, SegFit::Natural, 9.0);
        let squeezed = fitted_columns(inner, &preferred, 1.0);
        assert_eq!(squeezed.len(), 3);
        assert!(squeezed[0].left() >= narrow.left() - 0.001);
        assert!(squeezed.last().unwrap().right() <= narrow.right() + 0.001);
        for pair in squeezed.windows(2) {
            assert!(pair[0].right() <= pair[1].left());
        }
    }

    #[test]
    fn primary_hover_preserves_light_and_dark_contrast() {
        for palette in [Palette::light(), Palette::dark()] {
            for emphasis in [0.0, 0.5, 1.0] {
                let (fill, ink, outlined) = button_colors(palette, ButtonKind::Primary, emphasis);
                assert!(!outlined);
                assert!((fill.intensity() - ink.intensity()).abs() > 0.65);
            }
        }
    }
    #[test]
    fn semantic_control_rounding_uses_whole_point_size_classes() {
        assert_eq!(theme::control_radius(20.0), 6.0);
        for height in [26.0, 28.0, 30.0] {
            assert_eq!(theme::control_radius(height), theme::ICON_BUTTON_RADIUS);
        }
        for height in [31.0, 34.0, 40.0] {
            assert_eq!(theme::control_radius(height), f32::from(theme::CONTROL_RADIUS));
        }
        assert_eq!(theme::control_radius(0.0), 0.0);
        assert_eq!(theme::control_radius(f32::NAN), 0.0);
        assert!((theme::MENU_ITEM_RADIUS - theme::nested_radius(10.0, theme::MENU_INSET)).abs() <= 1.0);
        assert_eq!(theme::ROW_RADIUS, 8.0);
    }

    #[test]
    fn all_ui_label_painters_share_one_axis_regardless_of_descenders() {
        let ctx = Context::default();
        crate::fonts::install(&ctx);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let axis = 40.0;
            let a = line(
                ui.ctx(),
                "Typing",
                FontId::new(13.0, crate::fonts::regular()),
                Color32::WHITE,
            );
            let b = line(
                ui.ctx(),
                "Full modality",
                FontId::new(14.0, crate::fonts::named(crate::fonts::SEMIBOLD)),
                Color32::WHITE,
            );
            paint_galley_text_band_centered(ui.painter(), 10.0, axis, a);
            paint_galley_midline_centered(ui.painter(), 80.0, axis, b);
        });
        let mut checked = 0;
        for shape in &output.shapes {
            if let egui::Shape::Text(t) = &shape.shape {
                let band_center = text_band(&t.galley).unwrap().center();
                assert!((t.pos.y + band_center - 40.0).abs() < 1e-4);
                checked += 1;
            }
        }
        output.textures_delta.clear();
        assert_eq!(checked, 2);
    }

    #[test]
    fn shared_truncation_is_single_line_utf8_safe_and_never_escapes_its_clip() {
        let ctx = egui::Context::default();
        crate::fonts::install(&ctx);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            for text in [
                "small",
                "连接繁忙 waiting for network\nnext line",
                &"long description ".repeat(1000),
            ] {
                for width in [0.0, 4.0, 20.0, 64.0, 400.0] {
                    let galley = truncated_line(
                        ui.ctx(),
                        text,
                        FontId::new(13.0, crate::fonts::regular()),
                        Color32::WHITE,
                        width,
                    );
                    assert!(galley.rows.len() <= 1);
                    assert!(!galley.job.text.contains(['\n', '\r']));
                    // An ellipsis may itself be wider than a sub-glyph box; callers clip to their row.
                    assert!(galley.size().x <= width.max(16.0));
                }
            }
        });
        output.textures_delta.clear();
    }

    #[test]
    fn button_press_eases_without_moving_hit_target_and_settles_quietly() {
        let ctx = Context::default();
        motion::set_enabled(&ctx, true);
        let rect = Rect::from_min_size(Pos2::new(30.0, 30.0), Vec2::new(90.0, 34.0));
        let frame = |time: f64, events: Vec<egui::Event>| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let response = ui.interact(rect, egui::Id::unique("press-test"), egui::Sense::click());
                    assert_eq!(response.rect, rect);
                    paint_button(ui, rect, &response, ButtonKind::Secondary, Palette::dark());
                    assert_eq!(response.rect, rect);
                },
            );
            let painted = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Rect(shape) if shape.fill.a() != 0 => Some(shape.rect),
                    _ => None,
                })
                .unwrap();
            output.textures_delta.clear();
            (painted, output.viewport_output[&egui::ViewportId::ROOT].repaint_delay)
        };
        let pointer = egui::Event::PointerMoved(rect.center());
        let down = |pressed| egui::Event::PointerButton {
            pos: rect.center(),
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(0.0, vec![pointer]);
        frame(0.02, vec![]);
        let pressed = frame(0.04, vec![down(true)]).0;
        assert!(pressed.width() < rect.width() && pressed.width() > rect.width() * 0.96);
        for index in 0..10 {
            frame(0.06 + index as f64 * 0.02, vec![]);
        }
        let held = frame(0.3, vec![]).0;
        assert!((held.width() - rect.width() * 0.96).abs() < 0.01);
        assert!((held.center().y - rect.center().y).abs() < 0.01);
        let released = frame(0.32, vec![down(false)]).0;
        assert!(released.width() > held.width() && released.width() < rect.width());
        for index in 0..20 {
            frame(0.34 + index as f64 * 0.02, vec![]);
        }
        let (settled, delay) = frame(1.0, vec![]);
        assert_eq!(settled, rect);
        assert!(delay > std::time::Duration::from_millis(100));
        motion::set_enabled(&ctx, false);
        assert_eq!(
            frame(1.02, vec![down(true)]).0,
            Rect::from_center_size(rect.center(), rect.size() * 0.96)
        );
        assert_eq!(frame(1.04, vec![down(false)]).0, rect);
    }

    #[test]
    fn disclosure_rotation_reverses_and_settles_without_moving_its_hit_axis() {
        let ctx = Context::default();
        motion::set_enabled(&ctx, true);
        let center = Pos2::new(30.0, 20.0);
        let frame = |time: f64, open: bool| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    ..Default::default()
                },
                |ui| {
                    disclosure(
                        ui,
                        ui.painter(),
                        egui::Id::unique("disclosure-test"),
                        center,
                        open,
                        Color32::WHITE,
                    );
                },
            );
            let path = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Path(path) => Some(path.points.clone()),
                    _ => None,
                })
                .unwrap();
            output.textures_delta.clear();
            (path, output.viewport_output[&egui::ViewportId::ROOT].repaint_delay)
        };
        let closed = frame(0.0, false).0;
        assert_eq!(closed[1], center + Vec2::new(2.0, 0.0));
        let first = frame(0.02, true).0;
        assert!(first[1].y > center.y && first[1].y < center.y + 2.0);
        let reverse = frame(0.03, false).0;
        assert!(reverse[1].y <= first[1].y);
        for index in 0..30 {
            frame(0.04 + index as f64 * 0.02, true);
        }
        let (opened, delay) = frame(1.0, true);
        assert!((opened[1] - (center + Vec2::new(0.0, 2.0))).length() < 0.001);
        assert!(
            delay > std::time::Duration::from_millis(100),
            "settled mark kept scheduling frames"
        );
        motion::set_enabled(&ctx, false);
        assert_eq!(frame(1.02, false).0, closed);
    }
    #[test]
    fn thumbnail_cover_crops_only_the_trailing_long_axis() {
        let square = Vec2::splat(40.0);
        assert_eq!(cover_uv(Vec2::new(10.0, 20.0), square).max, Pos2::new(1.0, 0.5));
        assert_eq!(cover_uv(Vec2::new(20.0, 10.0), square).max, Pos2::new(0.5, 1.0));
        assert_eq!(
            cover_uv(Vec2::ZERO, square),
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0))
        );
    }

    #[test]
    fn button_labels_and_code_chips_use_their_designated_axis() {
        let ctx = Context::default();
        crate::fonts::install(&ctx);
        for dpi in [1.0, 1.25, 2.0] {
            ctx.set_pixels_per_point(dpi);
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                let axis = 22.0;
                for (text, family, size) in [
                    ("Status running", crate::fonts::regular(), 13.0),
                    ("Reading label", crate::fonts::named(crate::fonts::SERIF), 16.0),
                ] {
                    let galley = line(ui.ctx(), text, FontId::new(size, family), Color32::WHITE);
                    paint_galley_ink_centered(ui.painter(), 10.0, axis, galley);
                }
                let code = line(
                    &ctx,
                    "get_value()",
                    crate::fonts::font_named(12.5, crate::fonts::INLINE_MONO),
                    Color32::WHITE,
                );
                paint_inline_code(
                    ui.painter(),
                    150.0,
                    axis,
                    axis + crate::fonts::code_baseline(12.5),
                    code,
                    Color32::GRAY,
                );
            });
            let mut count = 0;
            for shape in &output.shapes {
                if let egui::Shape::Text(text) = &shape.shape {
                    let center = if text.galley.text() == "get_value()" {
                        text.pos.y + galley_baseline(&text.galley) - crate::fonts::code_baseline(12.5)
                    } else {
                        text.pos.y + ink_bounds(&text.galley).center().y
                    };
                    assert!((center - 22.0).abs() < 0.001, "dpi {dpi}: {center}");
                    count += 1;
                }
            }
            output.textures_delta.clear();
            assert_eq!(count, 3);
        }
    }

    #[test]
    fn inline_code_horizontal_padding_is_twice_the_vertical_padding() {
        for size in [2.0, 8.0, 12.5, 13.0, 20.0] {
            let (pad_x, _) = inline_code_metrics(size);
            let pad_y = (size * INLINE_CODE_PAD_Y_RATIO).max(1.0);
            assert!(
                (pad_x - pad_y * 2.0).abs() < 0.0001,
                "size {size}: {pad_x} vs {pad_y} * 2"
            );
        }
        assert_eq!(INLINE_CODE_PAD_X_OF_PAD_Y, 2.0);
    }

    #[test]
    fn scrollbar_policy_follows_the_system_switch() {
        let ctx = egui::Context::default();
        set_always_show_scrollbars(&ctx, true);
        assert!(scrollbars_always_visible(&ctx));
        assert_eq!(scroll_bar_visibility(&ctx), ScrollBarVisibility::AlwaysVisible);
        set_always_show_scrollbars(&ctx, false);
        assert!(!scrollbars_always_visible(&ctx));
        assert_eq!(scroll_bar_visibility(&ctx), ScrollBarVisibility::WhenScrolling);
    }

    #[test]
    fn descenders_hang_below_the_shared_optical_midline() {
        let ctx = Context::default();
        crate::fonts::install(&ctx);
        let mut output = ctx.run_ui(Default::default(), |ui| {
            let galley = line(
                ui.ctx(),
                "Settings",
                FontId::new(13.0, crate::fonts::regular()),
                Color32::WHITE,
            );
            let midline = midline_center(&galley);
            let full_ink = ink_bounds(&galley).center().y;
            assert!(
                full_ink > midline,
                "the descender tail must not pull the label above its icon: {full_ink} vs {midline}"
            );
            assert!((midline - midline_center(&galley)).abs() < 0.0001);
            assert_eq!(midline_centered_top(&galley, 0.0, 22.0).y, 22.0 - midline);
        });
        output.textures_delta.clear();
    }

    #[test]
    fn wrapped_label_uses_the_whole_block_for_vertical_alignment() {
        let ctx = Context::default();
        crate::fonts::install(&ctx);
        let mut frame = ctx.run_ui(Default::default(), |_| {
            let galley = layout_text(
                &ctx,
                "An error with a long path\nC:\\files\\nested\\sample\\file.txt\nTry again.",
                FontId::new(13.0, crate::fonts::regular()),
                Color32::WHITE,
                136.0,
                Some(19.0),
            );
            assert!(galley.rows.len() > 2);
            let top = text_band_centered_top(&galley, 15.0, 120.0);
            assert!((top.y + galley.size().y * 0.5 - 120.0).abs() < 0.01);
        });
        frame.textures_delta.clear();
    }

    #[test]
    fn optical_band_is_independent_of_glyphs_and_scaling() {
        for dpi in [1.0, 1.25, 1.5, 2.0] {
            let ctx = Context::default();
            crate::fonts::install(&ctx);
            ctx.set_pixels_per_point(dpi);
            let mut centers = Vec::new();
            let mut output = ctx.run_ui(Default::default(), |ui| {
                let font = FontId::new(13.0, crate::fonts::regular());
                for text in ["Typing", "ace", "aceg", "Settings", "O", "x", "123", "中文"] {
                    let galley = line(ui.ctx(), text, font.clone(), Color32::WHITE);
                    centers.push((text, text_band(&galley).expect("one label row").center()));
                }
                // An explicit line height still centres the band on that line box.
                for text in ["Typing", "ace"] {
                    let galley = layout_text(ui.ctx(), text, font.clone(), Color32::WHITE, f32::INFINITY, Some(20.0));
                    let center = text_band(&galley).expect("one label row").center();
                    assert!((center - 10.0).abs() < 0.01, "dpi {dpi} {text}: {center}");
                }
            });
            output.textures_delta.clear();
            let first = centers[0].1;
            for (text, center) in centers {
                assert!(
                    (center - first).abs() < 0.01,
                    "dpi {dpi}: {text} axis {center} differs from {first}"
                );
            }
        }
    }

    #[test]
    fn fold_body_eases_height_and_lift_without_a_last_frame_spacing_snap() {
        let ctx = Context::default();
        motion::set_enabled(&ctx, true);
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
                        let (rect, _) = ui.allocate_exact_size(Vec2::new(200.0, 60.0), egui::Sense::hover());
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
        motion::set_enabled(&ctx, false);
        assert_eq!(frame(0.50, false).0, 0.0);
        assert_eq!(frame(0.51, true).0, open);
        assert_eq!(frame(0.52, false).0, 0.0);
        motion::set_enabled(&ctx, true);
    }

    #[test]
    fn weighted_labels_clip_to_their_slot_and_reuse_layouts_across_tints() {
        let ctx = Context::default();
        crate::fonts::install(&ctx);
        ctx.set_pixels_per_point(1.25);
        let slot = Rect::from_min_size(Pos2::new(22.5, 15.0), Vec2::new(82.5, 28.0));
        let paint = |ink| {
            let mut output = ctx.run_ui(Default::default(), |ui| {
                paint_weighted_label(
                    ui.painter(),
                    slot,
                    "A很长\nname with descenders",
                    13.0,
                    egui::Align::Min,
                    ink,
                    0.4,
                );
                paint_weighted_label(ui.painter(), Rect::NOTHING, "hidden", 13.0, egui::Align::Min, ink, 1.0);
            });
            output.textures_delta.clear();
            let mut faces = Vec::new();
            for shape in output.shapes {
                if let egui::Shape::Text(text) = shape.shape {
                    assert_eq!(shape.clip_rect, slot);
                    assert_eq!(text.override_text_color, Some(ink));
                    assert!(text.galley.elided);
                    assert_eq!(text.galley.rows.len(), 1);
                    assert!((text.pos.y + label_axis(&text.galley, true) - slot.center().y).abs() < 0.01);
                    faces.push(text.galley);
                }
            }
            assert_eq!(faces.len(), 2);
            faces
        };
        let before = paint(Color32::RED);
        let after = paint(Color32::BLUE);
        for (a, b) in before.iter().zip(&after) {
            assert!(Arc::ptr_eq(a, b), "the tint must not generate a new text layout");
        }
    }

    #[test]
    fn segmented_label_weight_crossfades_with_the_plate() {
        let ctx = Context::default();
        crate::fonts::install(&ctx);
        motion::set_enabled(&ctx, true);
        let options = [
            SegOption {
                label: "One",
                glyph: None,
            },
            SegOption {
                label: "Two",
                glyph: None,
            },
        ];
        let frame = |selected: usize, time: f64| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(240.0, 80.0))),
                    ..Default::default()
                },
                |ui| {
                    let rect = Rect::from_min_size(Pos2::new(20.0, 20.0), Vec2::new(200.0, 28.0));
                    let _ = paint_segmented(
                        ui,
                        rect,
                        SegControl {
                            options: &options,
                            selected,
                            metrics: SegMetrics::settings(),
                            id: "segmented-label-crossfade-test",
                        },
                        Palette::dark(),
                        None,
                        SegFit::Fill,
                    );
                },
            );
            let mut galleys = 0;
            for shape in &output.shapes {
                if let egui::Shape::Text(text) = &shape.shape
                    && text.galley.job.text == "One"
                {
                    galleys += 1;
                }
            }
            output.textures_delta.clear();
            galleys
        };
        assert_eq!(frame(1, 0.0), 1, "a settled label paints one weight");
        frame(0, 0.06);
        assert_eq!(frame(0, 0.09), 2, "both weights cross-fade mid-transition");
        assert_eq!(frame(0, 0.4), 1, "the new weight settles alone");
    }
}
