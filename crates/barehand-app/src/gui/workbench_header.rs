//! One explicit row for the three Workbench page headings. A horizontal
//! layout would inherit the theme's minimum control height and font leading.

use barehand_ui::{
    fonts,
    icons::IconCache,
    theme::Palette,
    widgets::{self, ButtonKind},
};
use egui::{Color32, CursorIcon, FontId, Rect, Response, Sense, Ui, Vec2, pos2, vec2};

pub(super) const TOP_INSET: f32 = 18.0;
pub(super) const ROW_HEIGHT: f32 = 24.0;
pub(super) const LEFT_INSET: f32 = 18.0;
const GAP: f32 = 8.0;
const BUTTON: f32 = 28.0;

pub(super) struct Header<'a> {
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

impl Header<'_> {
    pub fn draw(self, ui: &mut Ui, icons: &mut IconCache, palette: Palette) -> Actions {
        let title_font = FontId::new(15.0, fonts::named(fonts::SEMIBOLD));
        let small_font = FontId::new(11.5, fonts::regular());
        let width = ui.available_width();
        let inner = (width - 2.0 * LEFT_INSET).max(0.0);
        let leading = if self.leading_icon.is_some() { 18.0 + GAP } else { 0.0 };
        let text_width = self.text_action.map_or(0.0, |text| {
            let galley = widgets::layout_text(ui.ctx(), text, small_font.clone(), palette.soft, f32::INFINITY, None);
            (galley.size().x.ceil() + 20.0).min((inner - BUTTON - GAP).max(0.0))
        });
        let controls = BUTTON
            + if self.text_action.is_some() {
                GAP + text_width
            } else {
                0.0
            };
        let inline = inner - leading - controls - GAP;
        let stacked = self.text_action.is_some() && inline < 80.0;
        let height = if stacked { ROW_HEIGHT * 2.0 + 2.0 } else { ROW_HEIGHT };
        ui.add_space(TOP_INSET);
        let (block, response) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
        let axis = block.top() + ROW_HEIGHT * 0.5;
        let left = block.left() + LEFT_INSET;
        let right = left + inner;
        let painter = ui.painter().with_clip_rect(block);
        if let Some(icon) = self.leading_icon {
            icons.paint_optical(
                ui.ctx(),
                &painter,
                icon,
                Rect::from_center_size(pos2(left + 9.0, axis), Vec2::splat(15.0)),
                palette.muted,
            );
        }
        let label = |x: f32, limit: f32, text: &str, font: FontId, color: Color32, key: &str| {
            if limit < 1.0 {
                return 0.0;
            }
            let galley = widgets::truncated_line(ui.ctx(), text, font, color, limit);
            let rect = Rect::from_min_size(pos2(x, block.top()), vec2(limit, ROW_HEIGHT));
            let used = galley.size().x.min(limit);
            if galley.elided {
                ui.interact(rect, response.id.with(key), Sense::hover())
                    .on_hover_text(text);
            }
            widgets::paint_galley_midline_centered(&painter.with_clip_rect(rect), x, axis, galley);
            used
        };
        let available = if stacked { inner - leading } else { inline }.max(0.0);
        // A long branch name should not hide ahead/behind status or push the
        // menu off the right edge. Both labels remain one line.
        let status = self.subtitle.filter(|_| available >= 72.0);
        let reserved = status.map_or(0.0, |s| {
            let natural = widgets::layout_text(ui.ctx(), s, small_font.clone(), palette.faint, f32::INFINITY, None);
            natural.size().x.ceil().min(available * 0.45) + GAP
        });
        let x = left + leading;
        let used = label(x, available - reserved, self.title, title_font, palette.ink, "title");
        if let Some(status) = status {
            label(
                x + used + GAP,
                available - used - GAP,
                status,
                small_font.clone(),
                palette.faint,
                "status",
            );
        }
        let icon_rect = Rect::from_min_size(
            pos2((right - BUTTON).max(left), block.bottom() - ROW_HEIGHT),
            vec2(BUTTON.min(inner), ROW_HEIGHT),
        );
        let mut text_clicked = false;
        if let Some(text) = self.text_action
            && text_width > 0.0
        {
            let rect = Rect::from_min_size(
                pos2(icon_rect.left() - GAP - text_width, icon_rect.top()),
                vec2(text_width, ROW_HEIGHT),
            );
            let button = ui
                .interact(rect, response.id.with("text"), Sense::click())
                .on_hover_cursor(CursorIcon::PointingHand);
            button.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, text));
            widgets::paint_button_label(ui, rect, &button, text, small_font, ButtonKind::Quiet, palette);
            text_clicked = button.clicked();
        }
        let icon = ui
            .interact(icon_rect, response.id.with(self.icon), Sense::click())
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
        ui.add_space(4.0);
        Actions { icon, text_clicked }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headings_share_an_optical_axis_and_reserve_their_actions_at_fractional_scales() {
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut icons = IconCache::new();
        for scale in [1.0, 1.25, 1.5, 2.0] {
            ctx.set_pixels_per_point(scale);
            for width in [170.0, 320.0, 520.0] {
                for (title, status, copy) in [
                    ("Changes · checkpoints", None, None),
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
                    assert_eq!(action.center().y, if stacked { axis + ROW_HEIGHT + 2.0 } else { axis });
                    let mut labels = 0;
                    for shape in &output.shapes {
                        let egui::Shape::Text(text) = &shape.shape else {
                            continue;
                        };
                        labels += 1;
                        let midline = text.pos.y + widgets::midline_center(&text.galley);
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
}
