//! Explicit heading row for the three Workbench page headings. A horizontal
//! layout would inherit the theme's minimum control height and font leading.

use barehand_ui::{
    fonts,
    icons::IconCache,
    motion,
    theme::Palette,
    widgets::{self, ButtonKind},
};
use egui::{Color32, FontId, Id, Rect, Response, Sense, Ui, Vec2, pos2, vec2};

pub(super) const TOP_INSET: f32 = 18.0;
pub(super) const ROW_HEIGHT: f32 = 24.0;
pub(super) const LEFT_INSET: f32 = 18.0;
const GAP: f32 = 8.0;
const BUTTON: f32 = 28.0;
/// Below this width the ahead/behind status is dropped rather than crowding the title.
const STATUS_MIN: f32 = 72.0;

pub(super) struct Header<'a> {
    pub site: &'static str,
    pub title: &'a str,
    pub leading_icon: Option<&'a str>,
    pub subtitle: Option<&'a str>,
    pub action: Option<(&'a str, &'a str)>,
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

/// The caller already has the current value. Only outgoing layers need owned snapshots.
pub(super) struct Swap<T> {
    pub outgoing: Vec<(T, f32)>,
    pub alpha: f32,
}

impl<T> Swap<T> {
    #[cfg(test)]
    pub(super) fn with_current(mut self, current: T) -> Vec<(T, f32)> {
        self.outgoing.push((current, self.alpha));
        self.outgoing
    }
}

pub(super) fn swap_layers<T: Clone + Send + Sync + 'static>(
    ctx: &egui::Context,
    id: Id,
    matches: impl Fn(&T) -> bool,
    snapshot: impl FnOnce() -> T,
) -> Swap<T> {
    let now = ctx.input(|input| input.time);
    let enabled = motion::enabled(ctx);
    let state_key = id.with("value-swap");
    let (layers, animating) = ctx.data_mut(|data| {
        let state = data.get_temp_mut_or_default::<ValueSwap<T>>(state_key);
        // An unchanged label/glyph is already at rest, even on the second frame after creation.
        // Do not copy the entry vector, retain another texture or start a repaint clock for it.
        if let [only] = state.entries.as_slice()
            && matches(&only.value)
            && only.alpha0 == 1.0
            && only.target == 1.0
        {
            return (
                Swap {
                    outgoing: Vec::new(),
                    alpha: 1.0,
                },
                false,
            );
        }
        if state.entries.is_empty() || !enabled {
            state.started = now;
            state.entries.clear();
            state.entries.push(SwapEntry {
                value: snapshot(),
                alpha0: 1.0,
                target: 1.0,
            });
            return (
                Swap {
                    outgoing: Vec::new(),
                    alpha: 1.0,
                },
                false,
            );
        }
        let active_target_is_current = state
            .entries
            .iter()
            .any(|entry| entry.target == 1.0 && matches(&entry.value));
        if !active_target_is_current {
            // Retarget from each item's currently displayed alpha, never from its old endpoint.
            let elapsed = (now - state.started).max(0.0);
            let eased = motion::ease((elapsed / f64::from(motion::ENTER_SECONDS)) as f32);
            for entry in &mut state.entries {
                let alpha = (entry.alpha0 + (entry.target - entry.alpha0) * eased).clamp(0.0, 1.0);
                entry.alpha0 = alpha;
                entry.target = if matches(&entry.value) { 1.0 } else { 0.0 };
            }
            if !state.entries.iter().any(|entry| entry.target == 1.0) {
                state.entries.push(SwapEntry {
                    value: snapshot(),
                    alpha0: 0.0,
                    target: 1.0,
                });
            }
            state.started = now;
        }
        let elapsed = (now - state.started).max(0.0);
        let progress = (elapsed / f64::from(motion::ENTER_SECONDS)) as f32;
        let eased = motion::ease(progress);
        let mut outgoing = Vec::with_capacity(state.entries.len() - 1);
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
        (
            Swap {
                outgoing,
                alpha: incoming,
            },
            progress < 1.0,
        )
    });
    if animating {
        ctx.request_repaint();
    }
    layers
}

pub(super) fn text_swap(ctx: &egui::Context, id: Id, text: &str) -> Swap<String> {
    swap_layers(ctx, id, |old: &String| old == text, || text.to_owned())
}

impl Swap<String> {
    pub(super) fn labels<'a>(&'a self, text: &'a str) -> impl Iterator<Item = (&'a str, f32)> {
        self.outgoing
            .iter()
            .map(|(value, alpha)| (value.as_str(), *alpha))
            .chain(std::iter::once((text, self.alpha)))
    }
}

impl Header<'_> {
    pub fn draw(self, ui: &mut Ui, icons: &mut IconCache, palette: Palette) -> Response {
        self.draw_actions(ui, icons, palette, None).0
    }

    pub fn draw_actions(
        self,
        ui: &mut Ui,
        icons: &mut IconCache,
        palette: Palette,
        secondary: Option<(&str, &str, bool)>,
    ) -> (Response, bool) {
        let title_font = FontId::new(15.0, fonts::named(fonts::SEMIBOLD));
        let small_font = FontId::new(11.5, fonts::regular());
        let width = ui.available_width();
        let inner = (width - 2.0 * LEFT_INSET).max(0.0);
        let leading = if self.leading_icon.is_some() { 18.0 + GAP } else { 0.0 };
        let base = Id::unique(("workbench-header", self.site));
        ui.add_space(TOP_INSET);
        let (row, heading) = ui.allocate_exact_size(vec2(width, ROW_HEIGHT), Sense::hover());
        let axis = row.center().y;
        let left = row.left() + LEFT_INSET;
        let right = left + inner;
        let painter = ui.painter().with_clip_rect(row);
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
            let rect = Rect::from_min_size(pos2(x, row.top()), vec2(limit, ROW_HEIGHT));
            let used = galley.size().x.min(limit);
            if hover && galley.elided && alpha >= 1.0 {
                ui.interact(rect, base.with(("label-hover", text)), Sense::hover())
                    .on_hover_text(text);
            }
            widgets::paint_label(&painter.with_clip_rect(rect), x, axis, galley);
            used
        };
        let mut edge = right;
        let mut action = |name: &str, tooltip: &str, enabled: bool| {
            let width = BUTTON.min((edge - left).max(0.0));
            let rect = Rect::from_min_size(pos2(edge - width, row.top()), vec2(width, ROW_HEIGHT));
            edge = rect.left() - GAP;
            let response = ui
                .interact(
                    rect,
                    base.with(("action", name)),
                    if enabled { Sense::click() } else { Sense::hover() },
                )
                .on_hover_text(tooltip);
            response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, tooltip));
            let (response, color) = if enabled {
                let color = widgets::paint_button(ui, rect, &response, ButtonKind::Quiet, palette);
                (response.on_hover_cursor(egui::CursorIcon::PointingHand), color)
            } else {
                (response, palette.faint)
            };
            icons.paint_optical(
                ui.ctx(),
                &painter.with_clip_rect(rect),
                name,
                Rect::from_center_size(rect.center(), Vec2::splat(15.0)),
                color,
            );
            response
        };
        let primary = self.action.map(|(name, tooltip)| action(name, tooltip, true));
        let clicked =
            secondary.is_some_and(|(name, tooltip, enabled)| action(name, tooltip, enabled).clicked() && enabled);
        let available = (edge - left - leading).max(0.0);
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
        let mut title_used: f32 = 0.0;
        for (index, (wording, alpha)) in title_swap.labels(self.title).enumerate() {
            let used = paint_text(
                x,
                title_limit,
                wording,
                title_font.clone(),
                palette.ink,
                alpha,
                index == title_swap.outgoing.len(),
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
                for (wording, alpha) in status_swap.labels(status) {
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
        ui.add_space((4.0 - ui.spacing().item_spacing.y).max(0.0));
        (primary.unwrap_or(heading), clicked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::test_support::{icon_axis, text_body};

    #[test]
    fn context_title_trim_and_copy_share_the_rendered_axis() {
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            let ctx = egui::Context::default();
            fonts::install(&ctx);
            ctx.set_pixels_per_point(scale);
            motion::set_enabled(&ctx, false);
            for (title, copy, trim) in [
                ("The model's context", "Copy path", "Trim"),
                ("模型上下文", "复制路径", "精简"),
            ] {
                let mut axis = 0.0;
                let mut icons = IconCache::new();
                let output = ctx.run_ui(Default::default(), |ui| {
                    ui.set_width(520.0);
                    let header = Header {
                        site: "context",
                        title,
                        leading_icon: None,
                        subtitle: None,
                        action: Some(("copy", copy)),
                    };
                    let (copy, _) = header.draw_actions(ui, &mut icons, Palette::dark(), Some(("cut", trim, true)));
                    axis = copy.rect.center().y * scale;
                });
                let atlas = ctx.fonts(|fonts| fonts.image());
                let mut axes = Vec::new();
                for shape in &output.shapes {
                    match &shape.shape {
                        egui::Shape::Text(text) => axes.push(text_body(text, &atlas, scale).center().y),
                        egui::Shape::Mesh(mesh) => axes.push(icon_axis(mesh, &output, scale)),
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
                for (title, status, icon) in [
                    ("Changes · checkpoints", None, "refresh"),
                    ("The model's context", None, "copy"),
                    ("模型上下文", None, "copy"),
                    (
                        "feature/very-long-local-branch-name-that-will-not-fit",
                        Some("↑12 ↓5"),
                        "more",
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
                            action: Some((icon, "Action")),
                        };
                        action = header.draw(ui, &mut icons, Palette::dark()).rect;
                    });
                    let axis = TOP_INSET + ROW_HEIGHT * 0.5;
                    assert!((action.right() - (width - LEFT_INSET)).abs() < 0.01);
                    assert_eq!(action.height(), ROW_HEIGHT);
                    assert_eq!(action.center().y, axis);
                    let atlas = ctx.fonts(|fonts| fonts.image());
                    output.textures_delta.clear();
                    let mut labels = 0;
                    for shape in &output.shapes {
                        let egui::Shape::Text(text) = &shape.shape else {
                            continue;
                        };
                        labels += 1;
                        let midline = text_body(text, &atlas, scale).center().y;
                        assert!((midline - axis * scale).abs() <= 0.51, "{title}: {midline} vs {axis}");
                        assert_eq!(text.galley.rows.len(), 1);
                        if (midline - action.center().y * scale).abs() <= 0.51 {
                            assert!(shape.clip_rect.right() <= action.left());
                        }
                    }
                    assert_eq!(labels, 1 + usize::from(status.is_some()));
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
            let mut child_top = 0.0;
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.set_width(width);
                ui.spacing_mut().interact_size.y = 34.0;
                let _ = Header {
                    site: "header-spacing-test",
                    title: "Changes · checkpoints",
                    leading_icon: None,
                    subtitle: None,
                    action: None,
                }
                .draw(ui, &mut icons, Palette::dark());
                let (next, _) = ui.allocate_exact_size(Vec2::new(100.0, 18.0), Sense::hover());
                child_top = next.top();
            });
            output.textures_delta.clear();
            assert_eq!(child_top, TOP_INSET + ROW_HEIGHT + 4.0);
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
                layers = text_swap(ui.ctx(), id, text).with_current(text.to_owned());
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
                        action: Some(("more", "Menu")),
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
}
