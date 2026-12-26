//! Failed-turn receipts and in-flight retry notices:
//! a warning mark and ordinary readable words for a failed turn, with a quiet action;
//! a tinted rounded surface with an amber mark and plain ink for a retry in progress.

use barehand_ui::fonts;
use barehand_ui::icons::IconCache;
use barehand_ui::theme::Palette;
use barehand_ui::widgets::{self, layout_text, line, truncated_line};
use egui::{FontId, Id, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, Vec2};

fn quiet_button(ui: &mut Ui, id: Id, label: &str, tip: &str, at: Pos2, palette: Palette) -> bool {
    let font = FontId::new(12.5, fonts::regular());
    let label_w = truncated_line(ui.ctx(), label, font.clone(), palette.soft, 400.0)
        .size()
        .x;
    let rect = Rect::from_min_size(at, Vec2::new(label_w + 18.0, 26.0));
    let response = ui.interact(rect, id, Sense::click());
    let hover = barehand_ui::motion::hover(ui.ctx(), id.with("hover"), response.hovered() || response.has_focus());
    let painter = ui.painter().clone();
    if hover > 0.001 {
        painter.rect_filled(rect, 6.0, palette.hover.gamma_multiply(hover));
    }
    painter.rect_stroke(rect, 6.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
    let galley = line(ui.ctx(), label, font, palette.soft.lerp_to_gamma(palette.ink, hover));
    widgets::paint_galley_text_band_centered(&painter, rect.left() + 9.0, rect.center().y, galley);
    response
        .on_hover_text(tip.to_owned())
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}

/// Draw a failed turn's receipt: red mark, soft secondary text, and a quiet `Try again` button
/// beside the text when there is room. Returns `true` when `Try again` was clicked.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_failed_turn(
    ui: &mut Ui,
    icons: &mut IconCache,
    id: Id,
    text: &str,
    again: bool,
    again_label: &str,
    again_tip: &str,
    width: f32,
    palette: Palette,
) -> bool {
    let inner_w = (width - 23.0).max(20.0);
    let font = FontId::new(12.5, fonts::regular());
    let line_h = 20.0;
    let btn_w = if again {
        truncated_line(ui.ctx(), again_label, font.clone(), palette.soft, 400.0)
            .size()
            .x
            + 30.0
    } else {
        0.0
    };
    let beside = again && width - 23.0 >= btn_w + 140.0;
    let text_wrap = if beside {
        (inner_w - btn_w - 12.0).max(40.0)
    } else {
        inner_w
    };
    let galley = layout_text(ui.ctx(), text, font, palette.soft, text_wrap, Some(line_h));
    let body_h = galley.size().y.max(line_h);
    let extra_below = if again && !beside { 34.0 } else { 0.0 };
    let height = body_h.max(20.0) + extra_below + 6.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let painter = ui.painter().clone();
    icons.paint(
        ui.ctx(),
        &painter,
        "alert",
        Rect::from_center_size(Pos2::new(rect.left() + 7.5, rect.top() + 10.0), Vec2::splat(15.0)),
        palette.red,
    );
    let text_x = rect.left() + 23.0;
    let _ = super::selectable::galley(
        ui,
        Rect::from_min_size(Pos2::new(text_x, rect.top()), Vec2::new(text_wrap, body_h.max(20.0))),
        galley,
    );
    if !again {
        return false;
    }
    let button_pos = if beside {
        Pos2::new(text_x + text_wrap + 12.0, rect.top() - 3.0)
    } else {
        Pos2::new(text_x, rect.top() + body_h + 5.0)
    };
    quiet_button(ui, id.with("again"), again_label, again_tip, button_pos, palette)
}

/// Draw an in-flight provider retry as an amber-tinted notice without a side bar.
pub(crate) fn draw_retry_status(ui: &mut Ui, icons: &mut IconCache, text: &str, width: f32, palette: Palette) {
    let inner_w = (width - 36.0).max(20.0);
    let galley = layout_text(
        ui.ctx(),
        text,
        FontId::new(12.5, fonts::regular()),
        palette.ink,
        inner_w,
        Some(20.0),
    );
    let body_h = galley.size().y.max(20.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, body_h + 18.0), Sense::hover());
    let painter = ui.painter().clone();
    painter.rect_filled(rect, 12.0, palette.bg.lerp_to_gamma(palette.amber, 0.13));
    icons.paint(
        ui.ctx(),
        &painter,
        "alert",
        Rect::from_center_size(Pos2::new(rect.left() + 19.5, rect.top() + 19.0), Vec2::splat(15.0)),
        palette.amber,
    );
    let _ = super::selectable::galley(
        ui,
        Rect::from_min_size(
            Pos2::new(rect.left() + 36.0, rect.top() + 9.0),
            Vec2::new(inner_w, body_h),
        ),
        galley,
    );
}
