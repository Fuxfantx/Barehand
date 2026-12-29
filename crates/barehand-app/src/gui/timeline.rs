//! The Session Log's vertical DSH-style time axis.
//!
//! The axis occupies a reserved gutter left of the log. Its midpoint is the log viewport's
//! top-bottom midline; ticks are centred on it and grow only as tall as the number of turns needs.

use egui::{Id, Pos2, Rect, Sense, Stroke, Ui, Vec2};

use barehand_ui::motion;
use barehand_ui::theme::Palette;

use super::i18n::t;
use barehand_core::config::Language;

pub const GUTTER: f32 = 38.0;

const ROW: f32 = 18.0;
const MAX_HEIGHT: f32 = ROW * 16.0;

/// Use the same footprint for input routing and painting. Only full rows at rest.
pub fn viewport(log: Rect, dock_top: f32, ticks: usize) -> Rect {
    let bottom = (dock_top - 10.0).min(log.bottom());
    let available = (bottom - log.top() - 12.0).min(MAX_HEIGHT);
    if ticks < 2 || available < 2.0 * ROW {
        return Rect::NOTHING;
    }
    let height = (available / ROW).floor().min(ticks as f32) * ROW;
    let center = Pos2::new(log.left() + GUTTER * 0.5, (log.top() + bottom) * 0.5);
    Rect::from_center_size(center, Vec2::new(GUTTER, height))
}

/// One navigable item, independent of its position in the viewport.
pub struct Tick {
    pub index: usize,
    pub user: bool,
    /// One-based ordinal within this kind: `User Message #1`, `Final Output #9`.
    pub ordinal: u32,
}

fn tick_label(tick: &Tick, language: Language) -> String {
    let kind = if tick.user {
        t(language, "User Message", "用户消息")
    } else {
        t(language, "Final Output", "最终输出")
    };
    format!("{kind} #{}", tick.ordinal)
}

/// Scroll the full index, but only register and paint ticks in the visible slice.
pub fn draw(
    ui: &mut Ui,
    gutter: Rect,
    ticks: &[Tick],
    palette: Palette,
    language: Language,
    base_id: Id,
) -> Option<usize> {
    let mut rail = ui.new_child(
        egui::UiBuilder::new()
            .scope_id(base_id.with("timeline"))
            .max_rect(gutter)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    rail.shrink_clip_rect(gutter);
    rail.spacing_mut().item_spacing.y = 0.0;
    egui::ScrollArea::vertical()
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
        .auto_shrink([false, false])
        .stick_to_bottom(true)
        .show_rows(&mut rail, ROW, ticks.len(), |ui, range| {
            let painter = ui.painter();
            let x = gutter.center().x;
            let mut clicked = None;
            for (row, ordinal) in range.enumerate() {
                let tick = &ticks[ordinal];
                let y = ui.max_rect().top() + (row as f32 + 0.5) * ROW;
                if ordinal + 1 < ticks.len() {
                    for dy in [0.0, 6.0, 12.0] {
                        painter.line_segment(
                            [Pos2::new(x, y + dy), Pos2::new(x, y + dy + 2.0)],
                            Stroke::new(1.0, palette.edge),
                        );
                    }
                }
                let response = ui
                    .interact(
                        Rect::from_center_size(Pos2::new(x, y), Vec2::new(GUTTER, ROW)),
                        base_id.with(("vertical-timeline", tick.index)),
                        Sense::click(),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(tick_label(tick, language));
                // Ease hover radius and ink on the control clock.
                let hovered = motion::hover(ui.ctx(), response.id.with("hover"), response.hovered());
                if tick.user {
                    painter.circle_filled(
                        Pos2::new(x, y),
                        2.0 + 1.0 * hovered,
                        palette.accent.lerp_to_gamma(palette.ink, hovered),
                    );
                } else {
                    painter.line_segment(
                        [Pos2::new(x - 3.0, y), Pos2::new(x + 3.0, y)],
                        Stroke::new(1.0, palette.link.lerp_to_gamma(palette.ink, hovered)),
                    );
                }
                if response.clicked() {
                    clicked = Some(tick.index);
                }
            }
            clicked
        })
        .inner
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tooltips_name_the_kind_and_its_ordinal() {
        let user = Tick {
            index: 0,
            user: true,
            ordinal: 1,
        };
        let reply = Tick {
            index: 9,
            user: false,
            ordinal: 9,
        };
        assert_eq!(tick_label(&user, Language::English), "User Message #1");
        assert_eq!(tick_label(&reply, Language::English), "Final Output #9");
        assert_eq!(tick_label(&reply, Language::Chinese), "最终输出 #9");
    }
}
