//! Explicit heading row for the three Workbench page headings. A horizontal
//! layout would inherit the theme's minimum control height and font leading.

use barehand_ui::{
    fonts,
    icons::IconCache,
    motion,
    theme::Palette,
    widgets::{self, ButtonKind},
};
use egui::{Color32, CursorIcon, FontId, Id, Rect, Response, Sense, Ui, Vec2, pos2, vec2};

pub(super) const TOP_INSET: f32 = 18.0;
pub(super) const ROW_HEIGHT: f32 = 24.0;
pub(super) const LEFT_INSET: f32 = 18.0;
const GAP: f32 = 8.0;
const BUTTON: f32 = 28.0;
/// Gap between the title row and the stacked action row; shares the drawer's row rhythm.
const STACK_GAP: f32 = 4.0;
/// Below this inline width the text action wraps under the title instead of sharing its row.
const STACK_BELOW: f32 = 80.0;
/// Below this width the ahead/behind status is dropped rather than crowding the title.
const STATUS_MIN: f32 = 72.0;

pub(super) struct Header<'a> {
    /// Stable identity of the page that owns this header. The heading, its swapped labels and its
    /// height are persisted per site, so switching pages never mixes their animation state or
    /// collides with another page's header in the same frame.
    pub site: &'static str,
    pub title: &'a str,
    pub leading_icon: Option<&'a str>,
    pub subtitle: Option<&'a str>,
    pub text_action: Option<&'a str>,
    pub icon: &'a str,
    pub tooltip: &'a str,
}

pub(super) struct Actions {
    pub icon: Response,
    pub text_clicked: bool,
}

#[derive(Clone)]
struct SwapEntry<T> {
    value: T,
    alpha0: f32,
    target: f32,
}

#[derive(Clone)]
struct ValueSwap<T> {
    started: f64,
    entries: Vec<SwapEntry<T>>,
}

impl<T> Default for ValueSwap<T> {
    fn default() -> Self {
        Self {
            started: 0.0,
            entries: Vec::new(),
        }
    }
}

/// Retargetable crossfade weights `(value, alpha)` for one value changing in place, with the
/// current value last so it paints on top. Every visible value keeps its exact current alpha
/// when the target changes mid-flight (a reversal back to A or a third value C), and the weights
/// sum to 1 on every leg so the label never dips toward blank. Eased on `motion::ENTER_SECONDS`
/// with `motion::ease`; a first appearance is printed at rest and reduced motion snaps cleanly.
pub(super) fn swap_layers<T: Clone + PartialEq + Send + Sync + 'static>(
    ctx: &egui::Context,
    id: Id,
    current: T,
) -> Vec<(T, f32)> {
    let now = ctx.input(|input| input.time);
    let enabled = motion::enabled(ctx);
    let state_key = id.with("value-swap");
    let (layers, animating) = ctx.data_mut(|data| {
        let state = data.get_temp_mut_or_default::<ValueSwap<T>>(state_key);
        // An unchanged label/glyph is already at rest, even on the second frame after creation.
        // Do not copy the entry vector, retain another texture or start a repaint clock for it.
        if let [only] = state.entries.as_slice()
            && only.value == current
            && only.alpha0 == 1.0
            && only.target == 1.0
        {
            return (vec![(current, 1.0)], false);
        }
        if state.entries.is_empty() || !enabled {
            state.started = now;
            state.entries.clear();
            state.entries.push(SwapEntry {
                value: current.clone(),
                alpha0: 1.0,
                target: 1.0,
            });
            return (vec![(current, 1.0)], false);
        }
        let active_target_is_current = state
            .entries
            .iter()
            .any(|entry| entry.target == 1.0 && entry.value == current);
        if !active_target_is_current {
            // Retarget from each item's currently displayed alpha, never from its old endpoint.
            let elapsed = (now - state.started).max(0.0);
            let eased = motion::ease((elapsed / f64::from(motion::ENTER_SECONDS)) as f32);
            for entry in &mut state.entries {
                let alpha = (entry.alpha0 + (entry.target - entry.alpha0) * eased).clamp(0.0, 1.0);
                entry.alpha0 = alpha;
                entry.target = if entry.value == current { 1.0 } else { 0.0 };
            }
            if !state.entries.iter().any(|entry| entry.value == current) {
                state.entries.push(SwapEntry {
                    value: current.clone(),
                    alpha0: 0.0,
                    target: 1.0,
                });
            }
            state.started = now;
        }
        let elapsed = (now - state.started).max(0.0);
        let progress = (elapsed / f64::from(motion::ENTER_SECONDS)) as f32;
        let eased = motion::ease(progress);
        let mut outgoing = Vec::with_capacity(state.entries.len());
        let mut incoming = 0.0;
        state.entries.retain_mut(|entry| {
            let alpha = (entry.alpha0 + (entry.target - entry.alpha0) * eased).clamp(0.0, 1.0);
            if entry.target == 0.0 && (alpha <= 0.0005 || progress >= 1.0) {
                return false;
            }
            if entry.target == 1.0 {
                incoming = alpha;
                if progress >= 1.0 {
                    entry.alpha0 = 1.0;
                }
            } else {
                outgoing.push((entry.value.clone(), alpha));
            }
            true
        });
        outgoing.push((current, incoming));
        (outgoing, progress < 1.0)
    });
    if animating {
        ctx.request_repaint();
    }
    layers
}

/// Crossfade a label's wording on `motion::ENTER_SECONDS`. Returns `(wording, alpha)` layers to
/// paint at the same position, outgoing wording first and the current wording last.
pub(super) fn text_swap(ctx: &egui::Context, id: Id, text: &str) -> Vec<(String, f32)> {
    swap_layers(ctx, id, text.to_owned())
}

impl Header<'_> {
    pub fn draw(self, ui: &mut Ui, icons: &mut IconCache, palette: Palette) -> Actions {
        let title_font = FontId::new(15.0, fonts::named(fonts::SEMIBOLD));
        let small_font = FontId::new(11.5, fonts::regular());
        let width = ui.available_width();
        let inner = (width - 2.0 * LEFT_INSET).max(0.0);
        let leading = if self.leading_icon.is_some() { 18.0 + GAP } else { 0.0 };
        let action_room = (inner - BUTTON - GAP).max(0.0);
        let action = self.text_action.map(|text| {
            let label = widgets::truncated_line(ui.ctx(), text, small_font.clone(), Color32::WHITE, action_room - 20.0);
            (text, label)
        });
        let text_width = action
            .as_ref()
            .map_or(0.0, |(_, label)| (label.size().x.ceil() + 20.0).min(action_room));
        let controls = BUTTON
            + if self.text_action.is_some() {
                GAP + text_width
            } else {
                0.0
            };
        let inline = inner - leading - controls - GAP;
        let stacked = self.text_action.is_some() && inline < STACK_BELOW;
        // The stacked title and action rows use the same 4 px gap as the rest of the drawer.
        let target_height = if stacked {
            ROW_HEIGHT * 2.0 + STACK_GAP
        } else {
            ROW_HEIGHT
        };
        let base = Id::unique(("workbench-header", self.site));
        // Layout reserves the eased height (never clamped against the current target, which would
        // snap the collapse half), so the rows below and the painted heading travel together.
        let height = motion::scalar(ui.ctx(), base.with("height"), target_height);
        ui.add_space(TOP_INSET);
        let (block, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
        let bottom = block.bottom();
        let axis = block.top() + ROW_HEIGHT * 0.5;
        let left = block.left() + LEFT_INSET;
        let right = left + inner;
        let painter = ui
            .painter()
            .with_clip_rect(Rect::from_min_max(block.min, pos2(block.right(), bottom)));
        if let Some(icon) = self.leading_icon {
            icons.paint_optical(
                ui.ctx(),
                &painter,
                icon,
                Rect::from_center_size(pos2(left + 9.0, axis), Vec2::splat(15.0)),
                palette.muted,
            );
        }
        let paint_text = |x: f32, limit: f32, text: &str, font: FontId, color: Color32, alpha: f32, hover: bool| {
            if limit < 1.0 || alpha <= 0.01 {
                return 0.0;
            }
            let galley = widgets::truncated_line(ui.ctx(), text, font, color.gamma_multiply(alpha), limit);
            let rect = Rect::from_min_size(pos2(x, block.top()), vec2(limit, ROW_HEIGHT));
            let used = galley.size().x.min(limit);
            if hover && galley.elided && alpha >= 1.0 {
                ui.interact(rect, base.with(("label-hover", text)), Sense::hover())
                    .on_hover_text(text);
            }
            // Like the optical icon bounds, use both visible edges, not the font's line box.
            widgets::paint_galley_ink_centered(&painter.with_clip_rect(rect), x, axis, galley);
            used
        };
        // The title's available width eases between its inline and stacked extents so status
        // placement never jumps by the controls' width on the breakpoint frame.
        let stack_t = motion::fraction(ui.ctx(), base.with("stacked"), if stacked { 1.0 } else { 0.0 });
        let available = (inner - leading - (controls + GAP) * (1.0 - stack_t)).max(0.0);
        // A long branch name should not hide ahead/behind status or push the
        // menu off the right edge. Both labels remain one line.
        let status_alpha = motion::fraction(
            ui.ctx(),
            base.with("status-visible"),
            if available >= STATUS_MIN { 1.0 } else { 0.0 },
        );
        let status = self.subtitle.filter(|_| status_alpha > 0.01);
        let reserved = status.map_or(0.0, |s| {
            let natural = widgets::layout_text(ui.ctx(), s, small_font.clone(), palette.faint, f32::INFINITY, None);
            natural.size().x.ceil().min(available * 0.45) + GAP
        });
        let x = left + leading;
        let title_limit = (available - reserved).max(0.0);
        let title_swap = text_swap(ui.ctx(), base.with("title-swap"), self.title);
        let title_last = title_swap.len().saturating_sub(1);
        let mut title_used: f32 = 0.0;
        for (index, (wording, alpha)) in title_swap.iter().enumerate() {
            let used = paint_text(
                x,
                title_limit,
                wording,
                title_font.clone(),
                palette.ink,
                *alpha,
                index == title_last,
            );
            title_used = title_used.max(used);
        }
        // A long outgoing title is still visible while a shorter one fades in. Its painted
        // width also counts, otherwise the status is painted over it on the switch frame.
        if let Some(status) = status {
            let limit = (available - title_used - GAP).max(0.0);
            if limit >= 1.0 {
                let status_x = x + title_used + GAP;
                let status_swap = text_swap(ui.ctx(), base.with("status-swap"), status);
                for (wording, alpha) in &status_swap {
                    paint_text(
                        status_x,
                        limit,
                        wording,
                        small_font.clone(),
                        palette.faint,
                        alpha * status_alpha,
                        false,
                    );
                }
            }
        }
        // The action row rides the eased height; interact and paint share the exact same rect.
        let action_top = bottom - ROW_HEIGHT;
        let icon_rect = Rect::from_min_size(
            pos2((right - BUTTON).max(left), action_top),
            vec2(BUTTON.min(inner), ROW_HEIGHT),
        );
        let mut text_clicked = false;
        if let Some((text, label)) = action
            && text_width > 0.0
        {
            let rect = Rect::from_min_size(
                pos2(icon_rect.left() - GAP - text_width, action_top),
                vec2(text_width, ROW_HEIGHT),
            );
            let button = ui
                .interact(rect, base.with("text-action"), Sense::click())
                .on_hover_cursor(CursorIcon::PointingHand);
            button.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, text));
            let color = widgets::paint_button(ui, rect, &button, ButtonKind::Quiet, palette);
            let x = rect.center().x - label.size().x * 0.5;
            painter.with_clip_rect(rect).galley_with_override_text_color(
                widgets::ink_centered_top(&label, x, rect.center().y),
                label,
                color,
            );
            text_clicked = button.clicked();
        }
        let icon = ui
            .interact(icon_rect, base.with(("action", self.icon)), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(self.tooltip);
        icon.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, self.tooltip));
        let color = widgets::paint_button(ui, icon_rect, &icon, ButtonKind::Quiet, palette);
        icons.paint_optical(
            ui.ctx(),
            &painter,
            self.icon,
            Rect::from_center_size(icon_rect.center(), Vec2::splat(15.0)),
            color,
        );
        // The next sibling is placed one `item_spacing` below the block; only add what is missing
        // so the gap after a heading is 4 px, not 4 px on top of the layout's own spacing.
        ui.add_space((4.0 - ui.spacing().item_spacing.y).max(0.0));
        Actions { icon, text_clicked }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Measure actual raster coverage, including Latin descenders and CJK fallback
    // strokes. A line-box assertion would pass even if the two labels drift apart.
    fn text_axis(text: &egui::epaint::TextShape, atlas: &egui::ColorImage, scale: f32) -> f32 {
        let row = &text.galley.rows[0];
        let mut top = f32::INFINITY;
        let mut bottom = f32::NEG_INFINITY;
        for glyph in &row.glyphs {
            let uv = glyph.uv_rect;
            let y0 = (text.pos.y * scale).round() + row.pos.y * scale + ((glyph.pos.y + uv.offset.y) * scale).round();
            for y in uv.min[1]..uv.max[1] {
                if (uv.min[0]..uv.max[0]).any(|x| atlas[(x as usize, y as usize)].a() >= 96) {
                    let edge = y0 + f32::from(y - uv.min[1]);
                    top = top.min(edge);
                    bottom = bottom.max(edge + 1.0);
                }
            }
        }
        (top + bottom) * 0.5
    }

    #[test]
    fn context_title_copy_and_refresh_share_the_rendered_axis() {
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            let ctx = egui::Context::default();
            fonts::install(&ctx);
            ctx.set_pixels_per_point(scale);
            motion::set_enabled(&ctx, false);
            for (title, copy) in [("The model's context", "Copy path"), ("模型上下文", "复制路径")] {
                let mut axis = 0.0;
                let mut icons = IconCache::new();
                let output = ctx.run_ui(Default::default(), |ui| {
                    ui.set_width(520.0);
                    let header = Header {
                        site: "context",
                        title,
                        leading_icon: None,
                        subtitle: None,
                        text_action: Some(copy),
                        icon: "refresh",
                        tooltip: "Refresh",
                    };
                    axis = header.draw(ui, &mut icons, Palette::dark()).icon.rect.center().y * scale;
                });
                let atlas = ctx.fonts(|fonts| fonts.image());
                let mut axes = Vec::new();
                for shape in &output.shapes {
                    match &shape.shape {
                        egui::Shape::Text(text) => axes.push(text_axis(text, &atlas, scale)),
                        egui::Shape::Mesh(mesh) => {
                            let mask = output.textures_delta.set[&mesh.texture_id]
                                .iter()
                                .find_map(|delta| match &delta.image {
                                    egui::ImageData::Alpha(mask) if delta.pos.is_some() => Some(mask),
                                    _ => None,
                                })
                                .expect("refresh coverage mask");
                            let [w, h] = mask.size;
                            let covered = |row: &[u8]| row.iter().any(|&v| v >= 96);
                            let first = mask.pixels.chunks_exact(w).position(covered).unwrap();
                            let last = mask.pixels.chunks_exact(w).rposition(covered).unwrap();
                            let bounds = mesh.calc_bounds();
                            let shift = ((first + last + 1) as f32 - h as f32) * 0.5;
                            axes.push((bounds.center().y + shift * bounds.height() / (h - 2) as f32) * scale);
                        }
                        _ => {}
                    }
                }
                output.drop_without_applying_deltas();
                assert_eq!(axes.len(), 3);
                assert!(
                    axes.iter().all(|a| (a - axis).abs() <= 0.51),
                    "{title} at {scale}x: {axes:?} vs {axis}"
                );
            }
        }
    }

    #[test]
    fn headings_share_an_optical_axis_and_reserve_their_actions_at_fractional_scales() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        motion::set_enabled(&ctx, false);
        let mut icons = IconCache::new();
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            ctx.set_pixels_per_point(scale);
            for width in [170.0, 320.0, 520.0] {
                for (title, status, copy) in [
                    ("Changes · checkpoints", None, None),
                    ("The model's context", None, Some("Copy path")),
                    ("模型上下文", None, Some("复制路径")),
                    (
                        "feature/very-long-local-branch-name-that-will-not-fit",
                        Some("↑12 ↓5"),
                        None,
                    ),
                ] {
                    let mut action = Rect::NOTHING;
                    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                        ui.set_width(width);
                        ui.spacing_mut().interact_size.y = 34.0;
                        let header = Header {
                            site: "header-axis-test",
                            title,
                            leading_icon: status.map(|_| "branch"),
                            subtitle: status,
                            text_action: copy,
                            icon: if status.is_some() { "more" } else { "refresh" },
                            tooltip: "Action",
                        };
                        action = header.draw(ui, &mut icons, Palette::dark()).icon.rect;
                    });
                    let axis = TOP_INSET + ROW_HEIGHT * 0.5;
                    assert!((action.right() - (width - LEFT_INSET)).abs() < 0.01);
                    assert_eq!(action.height(), ROW_HEIGHT);
                    let stacked = width == 170.0 && copy.is_some();
                    assert_eq!(action.center().y, if stacked { axis + ROW_HEIGHT + 4.0 } else { axis });
                    let mut labels = 0;
                    for shape in &output.shapes {
                        let egui::Shape::Text(text) = &shape.shape else {
                            continue;
                        };
                        labels += 1;
                        let midline = text.pos.y + widgets::ink_bounds(&text.galley).center().y;
                        let expected = if Some(text.galley.text()) == copy {
                            action.center().y
                        } else {
                            axis
                        };
                        assert!((midline - expected).abs() < 0.1, "{title}: {midline} vs {expected}");
                        assert_eq!(text.galley.rows.len(), 1);
                        if midline == action.center().y {
                            assert!(shape.clip_rect.right() <= action.left());
                        }
                    }
                    assert_eq!(labels, 1 + usize::from(copy.is_some() || status.is_some()));
                    output.textures_delta.clear();
                }
            }
        }
    }

    #[test]
    fn a_heading_leaves_only_the_shared_gap_before_its_first_child() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        motion::set_enabled(&ctx, false);
        barehand_ui::theme::apply(&ctx, true);
        let mut icons = IconCache::new();
        for width in [170.0_f32, 320.0] {
            for copy in [None, Some("Copy path")] {
                let mut child_top = 0.0;
                let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                    ui.set_width(width);
                    ui.spacing_mut().interact_size.y = 34.0;
                    let _ = Header {
                        site: "header-stack-test",
                        title: "Changes · checkpoints",
                        leading_icon: None,
                        subtitle: None,
                        text_action: copy,
                        icon: "refresh",
                        tooltip: "Refresh",
                    }
                    .draw(ui, &mut icons, Palette::dark());
                    let (next, _) = ui.allocate_exact_size(Vec2::new(100.0, 18.0), Sense::hover());
                    child_top = next.top();
                });
                output.textures_delta.clear();
                let stacked = width == 170.0 && copy.is_some();
                let block = if stacked { ROW_HEIGHT * 2.0 + 4.0 } else { ROW_HEIGHT };
                let expected = TOP_INSET + block + 4.0;
                assert!(
                    (child_top - expected).abs() < 0.01,
                    "width {width}, stacked {stacked}: first child at {child_top}, expected {expected}"
                );
            }
        }
    }

    fn alpha_of(layers: &[(String, f32)], value: &str) -> f32 {
        layers
            .iter()
            .find(|(item, _)| item == value)
            .map_or(0.0, |(_, alpha)| *alpha)
    }

    fn swap_frame(ctx: &egui::Context, id: Id, time: f64, text: &str) -> Vec<(String, f32)> {
        let mut layers = Vec::new();
        let mut output = ctx.run_ui(
            egui::RawInput {
                time: Some(time),
                ..Default::default()
            },
            |ui| {
                layers = text_swap(ui.ctx(), id, text);
            },
        );
        output.textures_delta.clear();
        layers
    }

    #[test]
    fn status_stays_clear_of_the_long_outgoing_title_on_a_shorter_branch_switch() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        motion::set_enabled(&ctx, true);
        let mut icons = IconCache::new();
        let old = "feature/long-development-branch";
        for (time, title) in [(0.0, old), (1.0, "x"), (1.05, "x")] {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    ..Default::default()
                },
                |ui| {
                    ui.set_width(560.0);
                    Header {
                        site: "branch-title-overlap",
                        title,
                        leading_icon: None,
                        subtitle: Some("2 ahead"),
                        text_action: None,
                        icon: "more",
                        tooltip: "Menu",
                    }
                    .draw(ui, &mut icons, Palette::dark());
                },
            );
            output.textures_delta.clear();
            let bounds = |label: &str| {
                output.shapes.iter().find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.text() == label => {
                        Some(Rect::from_min_size(text.pos, text.galley.size()))
                    }
                    _ => None,
                })
            };
            let outgoing = bounds(old).expect("the previous branch is still visible");
            let status = bounds("2 ahead").expect("status is visible");
            assert!(
                status.left() >= outgoing.right() + GAP - 0.5,
                "{outgoing:?} vs {status:?}"
            );
        }
    }

    #[test]
    fn text_swaps_keep_each_items_alpha_across_reversal_and_third_value() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        motion::set_enabled(&ctx, true);
        let id = Id::unique("header-text-swap-continuity");

        // A -> B -> A reversal mid-flight.
        let first = swap_frame(&ctx, id, 0.0, "Alpha");
        assert_eq!(first, vec![("Alpha".to_owned(), 1.0)]);
        let _ = swap_frame(&ctx, id, 1.0, "Beta");
        let mid_b = swap_frame(&ctx, id, 1.05, "Beta");
        let a_mid = alpha_of(&mid_b, "Alpha");
        let b_mid = alpha_of(&mid_b, "Beta");
        assert!(a_mid > 0.05 && b_mid > 0.05, "mid-flight leg: {mid_b:?}");
        // Same-instant retarget preserves each displayed alpha exactly; sum never dips below 1.
        let reversed = swap_frame(&ctx, id, 1.05, "Alpha");
        assert!((alpha_of(&reversed, "Alpha") - a_mid).abs() < 1e-5, "{reversed:?}");
        assert!((alpha_of(&reversed, "Beta") - b_mid).abs() < 1e-5, "{reversed:?}");
        let sum: f32 = reversed.iter().map(|(_, alpha)| *alpha).sum();
        assert!((sum - 1.0).abs() < 1e-4, "reversal sum {sum}");
        let reversed_next = swap_frame(&ctx, id, 1.10, "Alpha");
        assert!(alpha_of(&reversed_next, "Alpha") > a_mid, "{reversed_next:?}");
        assert!(alpha_of(&reversed_next, "Beta") < b_mid, "{reversed_next:?}");
        let settled_a = swap_frame(&ctx, id, 1.40, "Alpha");
        assert_eq!(settled_a, vec![("Alpha".to_owned(), 1.0)]);

        // A -> B -> C with three items briefly visible keeps continuity and unit total alpha.
        let id_three = Id::unique("header-text-swap-three");
        let _ = swap_frame(&ctx, id_three, 5.0, "Alpha");
        let _ = swap_frame(&ctx, id_three, 6.0, "Beta");
        let ab = swap_frame(&ctx, id_three, 6.05, "Beta");
        let a_ab = alpha_of(&ab, "Alpha");
        let b_ab = alpha_of(&ab, "Beta");
        let abc = swap_frame(&ctx, id_three, 6.05, "Gamma");
        assert!((alpha_of(&abc, "Alpha") - a_ab).abs() < 1e-5, "{abc:?}");
        assert!((alpha_of(&abc, "Beta") - b_ab).abs() < 1e-5, "{abc:?}");
        let sum_abc: f32 = abc.iter().map(|(_, alpha)| *alpha).sum();
        assert!((sum_abc - 1.0).abs() < 1e-4, "A+B+C sum {sum_abc}: {abc:?}");
        let abc_later = swap_frame(&ctx, id_three, 6.10, "Gamma");
        let sum_later: f32 = abc_later.iter().map(|(_, alpha)| *alpha).sum();
        assert!((sum_later - 1.0).abs() < 1e-4, "later A+B+C sum {sum_later}");
        assert!(alpha_of(&abc_later, "Gamma") > alpha_of(&abc, "Gamma"));
        let settled_c = swap_frame(&ctx, id_three, 6.40, "Gamma");
        assert_eq!(settled_c, vec![("Gamma".to_owned(), 1.0)]);
    }

    fn header_motion_frame(ctx: &egui::Context, icons: &mut IconCache, width: f32, time: f64) -> (f32, Rect, Id) {
        let mut child_top = 0.0;
        let mut icon_rect = Rect::NOTHING;
        let mut icon_id = Id::unique("unset-icon");
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(420.0, 300.0))),
                time: Some(time),
                ..Default::default()
            },
            |ui| {
                ui.set_width(width);
                ui.spacing_mut().interact_size.y = 34.0;
                let actions = Header {
                    site: "header-motion-ease-test",
                    title: "feature/branch",
                    leading_icon: Some("branch"),
                    subtitle: Some("2 ahead"),
                    text_action: Some("Copy path"),
                    icon: "refresh",
                    tooltip: "Refresh",
                }
                .draw(ui, icons, Palette::dark());
                icon_rect = actions.icon.rect;
                icon_id = actions.icon.id;
                let (next, _) = ui.allocate_exact_size(Vec2::new(10.0, 5.0), Sense::hover());
                child_top = next.top();
            },
        );
        output.textures_delta.clear();
        (child_top, icon_rect, icon_id)
    }

    #[test]
    fn header_height_eases_both_ways_and_hit_rects_travel_with_paint() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::theme::apply(&ctx, true);
        motion::set_enabled(&ctx, true);
        let mut icons = IconCache::new();

        // Settle unstacked at width 320 (one row, height 24).
        for time in [0.0, 0.05, 0.10, 0.30] {
            let _ = header_motion_frame(&ctx, &mut icons, 320.0, time);
        }
        let (base_child, base_icon, _) = header_motion_frame(&ctx, &mut icons, 320.0, 0.40);

        // Expand toward stacked (height 52) at width 170: layout height and buttons travel gradually.
        let (_, switch_icon, _) = header_motion_frame(&ctx, &mut icons, 170.0, 0.45);
        assert!((switch_icon.center().y - base_icon.center().y).abs() < 1.0);
        let (mid_child, mid_icon, icon_id) = header_motion_frame(&ctx, &mut icons, 170.0, 0.50);
        let stacked_y = base_icon.center().y + ROW_HEIGHT + STACK_GAP;
        assert!(
            mid_icon.center().y > base_icon.center().y + 1.0 && mid_icon.center().y < stacked_y - 1.0,
            "mid-travel icon centre {} not between {} and {stacked_y}",
            mid_icon.center().y,
            base_icon.center().y
        );
        assert!(
            mid_child > base_child + 1.0,
            "layout still jumps or lags: {mid_child} vs {base_child}"
        );
        // Hit target sits at the travelling button position, not the settled position.
        assert_eq!(
            ctx.widget_hits_at(mid_icon.center()).click.map(|widget| widget.id),
            Some(icon_id),
            "click hit must match the moving button rect"
        );
        let (later_child, later_icon, _) = header_motion_frame(&ctx, &mut icons, 170.0, 0.55);
        assert!(later_icon.center().y > mid_icon.center().y && later_child > mid_child);
        let (_, settled_icon, _) = header_motion_frame(&ctx, &mut icons, 170.0, 0.90);
        assert!(
            (settled_icon.center().y - stacked_y).abs() < 0.5,
            "{settled_icon:?} vs {stacked_y}"
        );

        // Collapse back to 24 must ease from the current height, never snap on the first frame.
        let (_, collapse_start, _) = header_motion_frame(&ctx, &mut icons, 320.0, 1.00);
        assert!(
            collapse_start.center().y > base_icon.center().y + 15.0,
            "collapse snapped height to target: {collapse_start:?}"
        );
        let (_, collapse_mid, _) = header_motion_frame(&ctx, &mut icons, 320.0, 1.05);
        assert!(
            collapse_mid.center().y < collapse_start.center().y - 1.0
                && collapse_mid.center().y > base_icon.center().y + 1.0,
            "collapse did not ease: {collapse_mid:?}"
        );
        assert_eq!(
            ctx.widget_hits_at(collapse_mid.center()).click.map(|widget| widget.id),
            Some(icon_id)
        );
        let (_, collapse_end, _) = header_motion_frame(&ctx, &mut icons, 320.0, 1.40);
        assert!((collapse_end.center().y - base_icon.center().y).abs() < 0.5);
    }
}
