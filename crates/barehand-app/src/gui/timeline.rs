//! The Session Log's vertical DSH-style time axis.
//!
//! The axis occupies a reserved gutter left of the log. Its midpoint is the log viewport's
//! top-bottom midline; ticks are centred on it and grow only as tall as the number of turns needs.

use egui::{Id, Pos2, Rect, Sense, Stroke, Ui, Vec2};

use barehand_ui::theme::Palette;

use super::i18n::t;
use barehand_core::config::Language;

pub const GUTTER: f32 = 38.0;

/// The axis carries one hover target per tick. Ticks compress to 18px in a tall gutter, so a log
/// with hundreds of turns would otherwise install hundreds of interaction ids per frame — each one
/// an entry in egui's widget state, rebuilt every refresh of the log.
const MAX_HOVER_TICKS: usize = 24;

/// One visible tick: item index, screen-space y, and whether it is a user message.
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

/// Draw the centred ticks. Returns the item index whose tick was clicked.
///
/// Every tick is painted, but only a bounded sample of them carries a hover target: the axis is a
/// fixed 38px gutter, so a long log compresses ticks to 18px apart and a target per tick would add
/// hundreds of interaction ids to egui's state on every frame.
pub fn draw(
    ui: &mut Ui,
    gutter: Rect,
    ticks: &[Tick],
    palette: Palette,
    language: Language,
    base_id: Id,
) -> Option<usize> {
    if ticks.len() < 2 {
        return None;
    }
    let painter = ui.painter().clone();
    let x = gutter.center().x;
    let step = ((gutter.height() - 20.0) / (ticks.len() - 1) as f32).min(18.0);
    let span = step * (ticks.len() - 1) as f32;
    let top = gutter.center().y - span * 0.5;
    let bottom = top + span;
    // The dashes follow one fixed pattern, so the number of segments depends on the gutter height
    // alone and not on how many turns the log holds.
    let mut y = top;
    while y < bottom {
        painter.line_segment(
            [Pos2::new(x, y), Pos2::new(x, (y + 2.0).min(bottom))],
            Stroke::new(1.0, palette.faint),
        );
        y += 6.0;
    }
    let mut clicked = None;
    let hover_every = ticks.len().div_ceil(MAX_HOVER_TICKS).max(1);
    for (ordinal, tick) in ticks.iter().enumerate() {
        let y = top + step * ordinal as f32;
        let live = ordinal % hover_every == 0;
        let response = live.then(|| {
            ui.interact(
                Rect::from_center_size(Pos2::new(x, y), Vec2::new(20.0, 12.0)),
                base_id.with(("vertical-timeline", tick.index)),
                Sense::click(),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(tick_label(tick, language))
        });
        let hovered = response.as_ref().is_some_and(|response| response.hovered());
        if tick.user {
            painter.circle_filled(
                Pos2::new(x, y),
                if hovered { 3.0 } else { 2.0 },
                if hovered { palette.ink } else { palette.accent },
            );
        } else {
            painter.line_segment(
                [Pos2::new(x - 3.0, y), Pos2::new(x + 3.0, y)],
                Stroke::new(1.0, if hovered { palette.ink } else { palette.link }),
            );
        }
        if response.is_some_and(|response| response.clicked()) {
            clicked = Some(tick.index);
        }
    }
    clicked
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
