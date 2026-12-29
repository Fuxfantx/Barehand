//! Failed-turn receipts and in-flight retry notices:
//! a warning mark and ordinary readable words for a failed turn, with a quiet action;
//! a tinted rounded surface with an amber mark and plain ink for a retry in progress.

use super::i18n::t;
use barehand_core::config::Language;
use barehand_ui::fonts;
use barehand_ui::icons::IconCache;
use barehand_ui::theme::{self, Palette};
use barehand_ui::widgets::{self, ButtonKind, layout_text};
use egui::{FontId, Id, Pos2, Rect, Sense, Ui, Vec2};

const PAD_X: f32 = 12.0;
const PAD_Y: f32 = 9.0;
const ICON: f32 = 16.0;
const GAP: f32 = 8.0;
const ACTION_H: f32 = 26.0;
const ACTION_GAP: f32 = 12.0;

#[derive(Clone, Copy)]
pub(super) enum Status {
    Failed(Option<(Id, Language)>),
    Retrying,
}

/// The icon, message and inline action share a single midline. On smaller surfaces
/// give the message the whole text column and put the action in its own row.
pub(super) fn draw(
    ui: &mut Ui,
    icons: &mut IconCache,
    status: Status,
    text: &str,
    width: f32,
    palette: Palette,
) -> bool {
    let (accent, tint, ink, action) = match status {
        Status::Failed(action) => (palette.red, 0.09, palette.soft, action),
        Status::Retrying => (palette.amber, 0.13, palette.ink, None),
    };
    let font = FontId::new(12.5, fonts::regular());
    let inner = (width - 2.0 * PAD_X).max(1.0);
    let column = (inner - ICON - GAP).max(1.0);
    let button = action.map(|(id, language)| {
        let label = t(language, "Try again", "重试");
        let width = widgets::button_label_width(ui.ctx(), label, font.clone()).min(inner);
        (id, language, label, width)
    });
    let action_w = button.map_or(0.0, |(_, _, _, w)| w + ACTION_GAP);
    let stacked = button.is_some() && column < action_w + 140.0;
    let wrap = if stacked { column } else { column - action_w };
    let galley = layout_text(ui.ctx(), text, font.clone(), ink, wrap, Some(20.0));
    let mut row_h = galley.size().y.max(20.0);
    if button.is_some() && !stacked {
        row_h = row_h.max(ACTION_H);
    }
    let height = 2.0 * PAD_Y + row_h + if stacked { GAP + ACTION_H } else { 0.0 };
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, theme::ROW_RADIUS, palette.bg.lerp_to_gamma(accent, tint));
    let mid = rect.top() + PAD_Y + row_h * 0.5;
    let icon = Rect::from_center_size(Pos2::new(rect.left() + PAD_X + ICON * 0.5, mid), Vec2::splat(ICON));
    icons.paint_optical(ui.ctx(), painter, "alert", icon, accent);
    let text_x = icon.right() + GAP;
    let cell = Rect::from_min_size(Pos2::new(text_x, rect.top() + PAD_Y), Vec2::new(wrap, row_h));
    let pos = widgets::ink_centered_top(&galley, text_x, mid);
    let _ = super::selectable::galley_in_cell(ui, cell, pos, galley);

    let Some((id, language, label, button_width)) = button else {
        return false;
    };
    let right_aligned = rect.right() - PAD_X - button_width;
    let button_pos = if stacked {
        Pos2::new(text_x.min(right_aligned), cell.bottom() + GAP)
    } else {
        Pos2::new(right_aligned, mid - ACTION_H * 0.5)
    };
    let rect = Rect::from_min_size(button_pos, Vec2::new(button_width, ACTION_H));
    let response = ui.interact(rect, id.with("again"), Sense::click());
    // Unlike a row of sibling actions, this one shares the message and SVG ink axis.
    let color = widgets::paint_button(ui, rect, &response, ButtonKind::Secondary, palette);
    let line = widgets::truncated_line(
        ui.ctx(),
        label,
        font,
        color,
        (button_width - widgets::BUTTON_LABEL_PADDING).max(0.0),
    );
    let left = rect.center().x - line.size().x * 0.5;
    widgets::paint_galley_ink_centered(&ui.painter().with_clip_rect(rect), left, rect.center().y, line);
    response
        .on_hover_text(t(
            language,
            "Rewind the conversation to before this message and send it again",
            "把对话回退到此消息之前，然后重新发送",
        ))
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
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
                let clicked = draw(
                    ui,
                    &mut icons,
                    Status::Failed(Some((Id::unique("failed-turn-test"), Language::English))),
                    "The turn failed.",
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
            if width >= 160.0 {
                assert!(
                    output.shapes.iter().any(|shape| matches!(&shape.shape,
                        Shape::Text(text) if text.galley.text() == "Try again" && !text.galley.elided
                            && button.0.expand(0.5).contains_rect(text.galley.rect.translate(text.pos.to_vec2()))
                    )),
                    "incomplete Try again label at {width}"
                );
            }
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
    fn alert_message_and_inline_action_share_the_visible_ink_axis() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut icons = IconCache::new();
        let palette = Palette::light();
        for scale in [1.0, 1.25, 1.5, 2.0] {
            ctx.set_pixels_per_point(scale);
            for (status, info) in [
                (Status::Retrying, "连接异常 — retrying in 3s"),
                (
                    Status::Failed(Some((Id::unique("en"), Language::English))),
                    "Error: 无法连接 gRPC",
                ),
                (
                    Status::Failed(Some((Id::unique("zh"), Language::Chinese))),
                    "请求超时 HTTP 504\nTry again 稍后重试",
                ),
            ] {
                let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                    draw(ui, &mut icons, status, info, 520.0, palette);
                });
                output.textures_delta.clear();
                let axis = output
                    .shapes
                    .iter()
                    .find_map(|shape| match &shape.shape {
                        Shape::Mesh(mesh) => Some(mesh.calc_bounds().center().y),
                        _ => None,
                    })
                    .expect("alert SVG");
                let atlas = ctx.fonts(|fonts| fonts.image());
                let mut labels = 0;
                for shape in &output.shapes {
                    if let Shape::Text(text) = &shape.shape {
                        let center = crate::test_support::text_axis(text, &atlas, scale);
                        assert!(
                            (center - axis * scale).abs() <= 0.51,
                            "{scale}x {:?}: {center} vs {axis}",
                            text.galley.text()
                        );
                        labels += 1;
                    }
                }
                let button = painted_rects(&output.shapes)
                    .into_iter()
                    .find(|(rect, _, _)| (rect.height() - ACTION_H).abs() < 0.01);
                if matches!(status, Status::Failed(_)) {
                    assert!((button.unwrap().0.center().y - axis).abs() < 0.01);
                    assert_eq!(labels, 2);
                } else {
                    assert_eq!(labels, 1);
                }
            }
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
            draw(ui, &mut icons, Status::Retrying, "Retrying in 5 s", 300.0, palette);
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
