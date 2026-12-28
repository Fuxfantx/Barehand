//! Failed-turn receipts and in-flight retry notices:
//! a warning mark and ordinary readable words for a failed turn, with a quiet action;
//! a tinted rounded surface with an amber mark and plain ink for a retry in progress.

use super::i18n::t;
use barehand_core::config::Language;
use barehand_ui::fonts;
use barehand_ui::icons::IconCache;
use barehand_ui::theme::{self, Palette};
use barehand_ui::widgets::{self, ButtonKind, layout_text, truncated_line};
use egui::{FontId, Id, Pos2, Rect, Sense, Ui, Vec2};

/// Draw a failed turn's receipt: red mark, soft secondary text, and a quiet `Try again` button
/// beside the text when there is room. Returns `true` when `Try again` was clicked.
pub(crate) fn draw_failed_turn(
    ui: &mut Ui,
    icons: &mut IconCache,
    id: Id,
    text: &str,
    retry: Option<Language>,
    width: f32,
    palette: Palette,
) -> bool {
    // Text starts after the 23 px icon gutter and keeps an 8 px right margin.
    let inner_w = (width - 23.0 - 8.0).max(1.0);
    let font = FontId::new(12.5, fonts::regular());
    let line_h = 20.0;
    let button = retry.map(|language| {
        let label = t(language, "Try again", "重试");
        let width = truncated_line(ui.ctx(), label, font.clone(), palette.soft, inner_w)
            .size()
            .x
            + 18.0;
        (label, width.min(inner_w), language)
    });
    let btn_w = button.map_or(0.0, |(_, width, _)| width + 12.0);
    let beside = button.is_some() && inner_w >= btn_w + 140.0;
    let text_wrap = if beside { (inner_w - btn_w).max(40.0) } else { inner_w };
    let galley = layout_text(ui.ctx(), text, font.clone(), palette.soft, text_wrap, Some(line_h));
    let body_h = galley.size().y.max(line_h);
    // Beside the text the row is at least the button's height so its hit rect stays inside the
    // receipt; below the text it adds one button row plus the same 6 px gap the receipt pads with.
    let block_h = if beside { body_h.max(26.0) } else { body_h };
    let extra_below = if button.is_some() && !beside { 26.0 + 6.0 } else { 0.0 };
    let height = block_h + extra_below + 6.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let painter = ui.painter().clone();
    painter.rect_filled(
        rect.expand2(Vec2::new(0.0, 4.0)),
        theme::ROW_RADIUS,
        palette.bg.lerp_to_gamma(palette.red, 0.09),
    );
    let text_top = rect.top() + (block_h - body_h) * 0.5;
    icons.paint(
        ui.ctx(),
        &painter,
        "alert",
        Rect::from_center_size(Pos2::new(rect.left() + 7.5, text_top + line_h * 0.5), Vec2::splat(15.0)),
        palette.red,
    );
    let text_x = rect.left() + 23.0;
    let _ = super::selectable::galley(
        ui,
        Rect::from_min_size(Pos2::new(text_x, text_top), Vec2::new(text_wrap, body_h)),
        galley,
    );
    let Some((label, button_width, language)) = button else {
        return false;
    };
    let button_pos = if beside {
        Pos2::new(text_x + text_wrap + 12.0, rect.top() + (block_h - 26.0) * 0.5)
    } else {
        Pos2::new(text_x, rect.top() + block_h + 6.0)
    };
    let rect = Rect::from_min_size(button_pos, Vec2::new(button_width, 26.0));
    let response = ui.interact(rect, id.with("again"), Sense::click());
    widgets::paint_button_label(ui, rect, &response, label, font, ButtonKind::Secondary, palette);
    response
        .on_hover_text(t(
            language,
            "Rewind the conversation to before this message and send it again",
            "把对话回退到此消息之前，然后重新发送",
        ))
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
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
    painter.rect_filled(rect, theme::ROW_RADIUS, palette.bg.lerp_to_gamma(palette.amber, 0.13));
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

#[cfg(test)]
mod tests {
    use super::*;
    use egui::Shape;

    fn painted_rects(shapes: &[egui::epaint::ClippedShape]) -> Vec<(Rect, egui::CornerRadius, egui::Color32)> {
        shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                Shape::Rect(rect) => Some((rect.rect, rect.corner_radius, rect.fill)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_try_again_button_stays_inside_its_receipt_at_every_width() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        barehand_ui::theme::apply(&ctx, true);
        barehand_ui::motion::set_enabled(&ctx, false);
        let palette = Palette::dark();
        let mut icons = IconCache::new();
        for width in [520.0_f32, 300.0, 160.0, 80.0] {
            let mut receipt = Rect::NOTHING;
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.set_width(width);
                let top = ui.cursor().min;
                let clicked = draw_failed_turn(
                    ui,
                    &mut icons,
                    Id::unique("failed-turn-test"),
                    "The turn failed.",
                    Some(Language::English),
                    width,
                    palette,
                );
                assert!(!clicked);
                receipt = Rect::from_min_max(top, Pos2::new(top.x + width, ui.min_rect().bottom()));
            });
            output.textures_delta.clear();
            let button = painted_rects(&output.shapes)
                .into_iter()
                .find(|(rect, _, _)| (rect.height() - 26.0).abs() < 0.01)
                .unwrap_or_else(|| panic!("no 26 px Try again button at width {width}"));
            assert_eq!(button.1.nw, 7, "a 26 px button takes the shared 7 px radius");
            assert!(
                button.0.top() >= receipt.top() - 0.01 && button.0.bottom() <= receipt.bottom() + 0.01,
                "width {width}: button {:?} sticks out of receipt {receipt:?}",
                button.0
            );
            assert!(
                button.0.right() <= receipt.right() - 8.0 + 0.01,
                "width {width}: button {:?} does not keep the receipt's right margin",
                button.0
            );
        }
    }

    #[test]
    fn the_retry_notice_uses_the_shared_row_radius() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let palette = Palette::dark();
        let mut icons = IconCache::new();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(300.0);
            draw_retry_status(ui, &mut icons, "Retrying in 5 s", 300.0, palette);
        });
        output.textures_delta.clear();
        let tint = palette.bg.lerp_to_gamma(palette.amber, 0.13);
        let (rect, radius, _) = painted_rects(&output.shapes)
            .into_iter()
            .find(|(rect, _, fill)| *fill == tint && (rect.width() - 300.0).abs() < 0.01)
            .unwrap_or((Rect::NOTHING, egui::CornerRadius::ZERO, egui::Color32::TRANSPARENT));
        assert!(rect.height() > 30.0, "the notice was not painted");
        assert_eq!(radius.nw, theme::ROW_RADIUS as u8, "notice radius {radius:?}");
    }
}
