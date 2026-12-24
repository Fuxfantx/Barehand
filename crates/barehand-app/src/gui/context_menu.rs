//! The context-menu surface shared by the header, transcript and composer.
//!
//! FreeHand's `popMenu` is the reference: one raised panel, 30 px rows, 7 px
//! hover washes and a short shortcut column. Icons are reserved for actions that
//! change something; plain reading and copying commands leave the icon column
//! empty, following Apple's menu guidance.

use barehand_ui::fonts;
use barehand_ui::icons::IconCache;
use barehand_ui::theme::{self, Palette};
use barehand_ui::widgets::{line, paint_galley_midline_centered, truncated_line, wash};
use egui::{
    Color32, Context, CursorIcon, FontId, Id, Key, Modifiers, Order, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2,
};

use super::conversation::{BranchRequest, RetryRequest};

const ROW_HEIGHT: f32 = 32.0;
const PANEL_RADIUS: f32 = theme::MENU_RADIUS as f32;
const ITEM_INSET: f32 = theme::MENU_INSET;

/// An action chosen from a context menu. The shell interprets these because most need
/// conversation state that would otherwise be cloned into every menu.
#[derive(Clone, Debug)]
pub enum ContextAction {
    CopySelectedOr(String),
    Copy(String),
    RenameCurrent,
    ComposerCut,
    ComposerCopy,
    ComposerPaste,
    ComposerSelectAll,
    ToggleWork(String),
    AttachFiles,
    PickModel,
    MinimizeWindow,
    ToggleMaximizeWindow,
    CloseWindow,
    ClearTextSelection,
    OpenLinkPreview { url: String, local: bool },
    OpenLinkExternal { url: String, local: bool },
    Branch(BranchRequest),
    Retry(RetryRequest),
    RewindTo { user_index: u32 },
}

/// One actionable row.
#[derive(Clone, Debug)]
pub struct ContextItem {
    pub label: String,
    pub icon: Option<&'static str>,
    pub shortcut: Option<String>,
    pub action: Option<ContextAction>,
    pub danger: bool,
    pub disabled: bool,
}

/// Rows are either commands or thin separators.
#[derive(Clone, Debug)]
pub enum ContextRow {
    Separator,
    Item(ContextItem),
}

/// The menu that is currently open.
#[derive(Clone, Debug)]
pub struct ContextMenu {
    pub anchor: Pos2,
    pub heading: Option<String>,
    pub rows: Vec<ContextRow>,
    pub selected: Option<usize>,
    pub panel: Rect,
    /// The menu describes a text selection rather than the item under the pointer.
    pub selection: bool,
}

impl ContextMenu {
    pub fn new(anchor: Pos2) -> Self {
        Self {
            anchor,
            heading: None,
            rows: Vec::new(),
            selected: None,
            panel: Rect::NOTHING,
            selection: false,
        }
    }

    /// Build the menu for an active text selection. Like item menus ("Message", "Reply", "Link"),
    /// a selection menu names its subject in `heading` — set here by the component rather than at
    /// each call site so every selection menu shares the exact same title style and behavior.
    pub fn selection(language: barehand_core::config::Language, anchor: Pos2) -> Self {
        let mut menu = Self::new(anchor);
        menu.selection = true;
        menu.heading = Some(crate::gui::i18n::t(language, "Selection", "选区").to_owned());
        menu
    }

    pub fn item(
        &mut self,
        label: impl Into<String>,
        icon: Option<&'static str>,
        shortcut: impl Into<Option<String>>,
        action: ContextAction,
    ) -> &mut Self {
        self.rows.push(ContextRow::Item(ContextItem {
            label: label.into(),
            icon,
            shortcut: shortcut.into(),
            action: Some(action),
            danger: false,
            disabled: false,
        }));
        self
    }

    pub fn disabled(
        &mut self,
        label: impl Into<String>,
        icon: Option<&'static str>,
        shortcut: impl Into<Option<String>>,
    ) -> &mut Self {
        self.rows.push(ContextRow::Item(ContextItem {
            label: label.into(),
            icon,
            shortcut: shortcut.into(),
            action: None,
            danger: false,
            disabled: true,
        }));
        self
    }

    pub fn danger(
        &mut self,
        label: impl Into<String>,
        icon: Option<&'static str>,
        shortcut: impl Into<Option<String>>,
        action: ContextAction,
    ) -> &mut Self {
        self.rows.push(ContextRow::Item(ContextItem {
            label: label.into(),
            icon,
            shortcut: shortcut.into(),
            action: Some(action),
            danger: true,
            disabled: false,
        }));
        self
    }

    pub fn separator(&mut self) -> &mut Self {
        self.rows.push(ContextRow::Separator);
        self
    }

    fn first_enabled(&self) -> Option<usize> {
        self.rows
            .iter()
            .position(|row| matches!(row, ContextRow::Item(item) if !item.disabled && item.action.is_some()))
    }

    fn next_enabled(&self, from: Option<usize>, direction: i32) -> Option<usize> {
        let len = self.rows.len();
        if len == 0 {
            return None;
        }
        let start = from.unwrap_or(if direction > 0 { len - 1 } else { 0 });
        for step in 1..=len {
            let index = if direction > 0 {
                (start + step) % len
            } else {
                (start + len - step % len) % len
            };
            if let Some(ContextRow::Item(item)) = self.rows.get(index)
                && !item.disabled
                && item.action.is_some()
            {
                return Some(index);
            }
        }
        None
    }
}

/// The result of one frame of menu drawing.
pub struct Outcome {
    pub action: Option<ContextAction>,
    pub close: bool,
}

/// Draw `menu` over the UI. `suppress` is set on the frame the menu opened, so the same
/// right click that opened it cannot also dismiss it through the backdrop.
#[allow(clippy::too_many_arguments)]
pub fn draw(
    ctx: &Context,
    screen: Rect,
    menu: &mut ContextMenu,
    palette: Palette,
    icons: &mut IconCache,
    suppress: bool,
) -> Outcome {
    let label_font = FontId::new(13.0, fonts::regular());
    let shortcut_font = FontId::new(11.0, fonts::named(fonts::MONO));

    let label_width = menu
        .rows
        .iter()
        .filter_map(|row| match row {
            ContextRow::Item(item) => Some(line(ctx, &item.label, label_font.clone(), palette.ink).size().x),
            ContextRow::Separator => None,
        })
        .fold(0.0_f32, f32::max);
    let shortcut_width = menu
        .rows
        .iter()
        .filter_map(|row| match row {
            ContextRow::Item(item) => item
                .shortcut
                .as_ref()
                .map(|shortcut| line(ctx, shortcut, shortcut_font.clone(), palette.muted).size().x),
            ContextRow::Separator => None,
        })
        .fold(0.0_f32, f32::max);
    let heading_width = menu
        .heading
        .as_deref()
        .map(|heading| {
            line(
                ctx,
                heading,
                FontId::new(11.5, fonts::regular()),
                palette.faint,
            )
            .size()
            .x
        })
        .unwrap_or(0.0);
    let width = (36.0 + label_width + shortcut_width + 32.0)
        .max(heading_width + 24.0)
        .clamp(220.0, 316.0)
        .min((screen.width() - 16.0).max(1.0));

    let mut height = if menu.heading.is_some() { 32.0 } else { 10.0 };
    for row in &menu.rows {
        height += match row {
            ContextRow::Separator => 9.0,
            ContextRow::Item(_) => ROW_HEIGHT,
        };
    }

    let mut left = menu.anchor.x + 2.0;
    if left + width > screen.right() - 8.0 {
        left = menu.anchor.x - width - 2.0;
    }
    left = left.clamp(
        screen.left() + 8.0,
        (screen.right() - width - 8.0).max(screen.left() + 8.0),
    );
    let mut top = menu.anchor.y + 6.0;
    if top + height > screen.bottom() - 8.0 {
        top = menu.anchor.y - height - 6.0;
    }
    top = top.clamp(
        screen.top() + 8.0,
        (screen.bottom() - height - 8.0).max(screen.top() + 8.0),
    );
    let panel = Rect::from_min_size(Pos2::new(left, top), Vec2::new(width, height));
    menu.panel = panel;

    if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape))
        || ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Tab))
    {
        return Outcome {
            action: None,
            close: true,
        };
    }

    let down = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::ArrowDown));
    let up = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::ArrowUp));
    let home = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Home));
    let end = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::End));
    let keyboard_nav = down || up || home || end;
    if down {
        menu.selected = menu.next_enabled(menu.selected, 1);
    }
    if up {
        menu.selected = menu.next_enabled(menu.selected, -1);
    }
    if home {
        menu.selected = menu.first_enabled();
    }
    if end {
        menu.selected = menu.next_enabled(None, -1);
    }
    let enter = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter));
    if enter {
        let action = menu.selected.and_then(|index| match menu.rows.get(index) {
            Some(ContextRow::Item(item)) if !item.disabled => item.action.clone(),
            _ => None,
        });
        if action.is_some() {
            return Outcome { action, close: true };
        }
    }

    let mut outcome = Outcome {
        action: None,
        close: false,
    };
    egui::Area::new(Id::unique("context-menu-area"))
        .fade_in(false)
        .order(Order::Foreground)
        .fixed_pos(screen.min)
        .interactable(true)
        .show(ctx, |ui| {
            ui.multiply_opacity(barehand_ui::motion::appear(ctx, Id::unique("context-menu-enter")));
            let _ = ui.allocate_exact_size(screen.size(), Sense::hover());
            let painter = ui.painter().clone();
            let backdrop = ui.interact(screen, Id::unique("context-menu-backdrop"), Sense::click());
            let mark = barehand_ui::motion::mark(ctx, ui.layer_id());

            painter.add(barehand_ui::theme::popup_shadow(palette.dark).as_shape(panel, PANEL_RADIUS));
            painter.rect_filled(panel, PANEL_RADIUS, palette.raised);
            painter.rect_stroke(panel, PANEL_RADIUS, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
            let _ = ui.interact(panel, Id::unique("context-menu-panel"), Sense::click());

            let mut y = panel.top() + 5.0;
            if let Some(heading) = &menu.heading {
                let galley = truncated_line(
                    ctx,
                    heading,
                    FontId::new(11.5, fonts::regular()),
                    palette.faint,
                    width - 24.0,
                );
                paint_galley_midline_centered(&painter, panel.left() + 12.0, y + 11.0, galley);
                y += 22.0;
            }
            for (index, row) in menu.rows.iter().enumerate() {
                match row {
                    ContextRow::Separator => {
                        painter.rect_filled(
                            Rect::from_min_size(Pos2::new(panel.left() + 10.0, y + 4.0), Vec2::new(width - 20.0, 1.0)),
                            0.0,
                            palette.hair,
                        );
                        y += 9.0;
                    }
                    ContextRow::Item(item) => {
                        let rect = Rect::from_min_size(
                            Pos2::new(panel.left() + ITEM_INSET, y),
                            Vec2::new(width - ITEM_INSET * 2.0, ROW_HEIGHT),
                        );
                        let response = ui.interact(rect, Id::unique(("context-menu-item", index)), Sense::click());
                        let pointer_moved = ctx.input(|input| input.pointer.delta() != Vec2::ZERO);
                        let selected = !item.disabled
                            && if pointer_moved && !keyboard_nav {
                                response.hovered()
                            } else {
                                menu.selected == Some(index) || (menu.selected.is_none() && response.hovered())
                            };
                        if selected {
                            menu.selected = Some(index);
                            let emphasis = if keyboard_nav {
                                1.0
                            } else {
                                barehand_ui::motion::row_hover(ctx, response.id.with("highlight"), true)
                            };
                            wash(
                                &painter,
                                rect,
                                theme::MENU_ITEM_RADIUS,
                                palette.hover.gamma_multiply(emphasis),
                            );
                        }
                        let color = if item.disabled {
                            with_alpha(palette.ink, 0.35)
                        } else if item.danger {
                            palette.red
                        } else {
                            palette.ink
                        };
                        if let Some(icon) = item.icon {
                            icons.paint_optical(
                                ctx,
                                &painter,
                                icon,
                                Rect::from_center_size(
                                    Pos2::new(rect.left() + 18.0, rect.center().y),
                                    Vec2::splat(15.0),
                                ),
                                if item.disabled {
                                    with_alpha(palette.muted, 0.45)
                                } else if item.danger {
                                    palette.red
                                } else {
                                    palette.muted
                                },
                            );
                        }
                        let shortcut = item.shortcut.as_deref().filter(|value| !value.is_empty()).map(|text| {
                            truncated_line(
                                ctx,
                                text,
                                shortcut_font.clone(),
                                with_alpha(palette.faint, if item.disabled { 0.4 } else { 1.0 }),
                                (rect.width() * 0.45).max(0.0),
                            )
                        });
                        let shortcut_left = shortcut
                            .as_ref()
                            .map_or(rect.right() - 10.0, |galley| rect.right() - 10.0 - galley.size().x);
                        let label_left = rect.left() + 36.0;
                        let gap = if shortcut.is_some() { 12.0 } else { 0.0 };
                        let label = truncated_line(
                            ctx,
                            &item.label,
                            label_font.clone(),
                            color,
                            (shortcut_left - gap - label_left).max(0.0),
                        );
                        paint_galley_midline_centered(&painter, label_left, rect.center().y, label);
                        if let Some(shortcut) = shortcut {
                            paint_galley_midline_centered(&painter, shortcut_left, rect.center().y, shortcut);
                        }
                        if !item.disabled {
                            if response.clicked_by(egui::PointerButton::Primary)
                                && let Some(action) = item.action.clone()
                            {
                                outcome.action = Some(action);
                                outcome.close = true;
                            }
                            response.on_hover_cursor(CursorIcon::PointingHand);
                        }
                        y += ROW_HEIGHT;
                    }
                }
            }

            if !suppress
                && backdrop.clicked_by(egui::PointerButton::Primary)
                && !ctx
                    .pointer_interact_pos()
                    .is_some_and(|position| panel.contains(position))
            {
                outcome.close = true;
            }
            barehand_ui::motion::Entrance::swift(Id::unique("context-menu-enter")).pop(
                ctx,
                ui.layer_id(),
                mark,
                menu.anchor,
            );
        });
    outcome
}

fn with_alpha(color: Color32, alpha: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(
        color.r(),
        color.g(),
        color.b(),
        (color.a() as f32 * alpha.clamp(0.0, 1.0)).round() as u8,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn painted_menu_columns_keep_a_gap_and_share_one_midline() {
        for palette in [Palette::light(), Palette::dark()] {
            for width in [240.0, 420.0, 1120.0] {
                let ctx = Context::default();
                barehand_ui::install(&ctx, palette.dark);
                barehand_ui::motion::set_enabled(&ctx, false);
                let screen = Rect::from_min_size(Pos2::new(80.0, 60.0), Vec2::new(width, 600.0));
                let mut menu = ContextMenu::new(screen.center());
                menu.heading = Some("Context".into());
                menu.item(
                    "Copy a very long mixed 中文 label that must not touch its shortcut",
                    None,
                    Some("Ctrl+Shift+C".into()),
                    ContextAction::Copy("fixture".into()),
                );
                let mut icons = IconCache::new();
                let mut checked = false;
                for frame in 0..3 {
                    let mut output = ctx.run_ui(
                        egui::RawInput {
                            time: Some(frame as f64 * 0.02),
                            screen_rect: Some(screen),
                            ..Default::default()
                        },
                        |_| {
                            draw(&ctx, screen, &mut menu, palette, &mut icons, true);
                        },
                    );
                    let mut words = Vec::new();
                    let mut centers = Vec::new();
                    for shape in &output.shapes {
                        if let egui::Shape::Text(text) = &shape.shape
                            && text.galley.job.text != "Context"
                        {
                            words.push(barehand_ui::widgets::ink_bounds(&text.galley).translate(text.pos.to_vec2()));
                            centers.push(text.pos.y + barehand_ui::widgets::midline_center(&text.galley));
                        }
                    }
                    if words.len() == 2 {
                        words.sort_by(|a, b| a.left().total_cmp(&b.left()));
                        assert!(words[0].right() + 8.0 <= words[1].left(), "{words:?}");
                        assert!((centers[0] - centers[1]).abs() < 0.1, "{centers:?}");
                        assert!(screen.contains_rect(menu.panel));
                        checked = true;
                    }
                    output.textures_delta.clear();
                }
                assert!(checked, "menu text was not painted");
            }
        }
    }

    #[test]
    fn selection_menu_carries_the_standard_context_menu_heading() {
        use barehand_core::config::Language;
        for (language, expected) in [(Language::English, "Selection"), (Language::Chinese, "选区")] {
            let menu = ContextMenu::selection(language, Pos2::new(100.0, 100.0));
            assert!(menu.selection);
            assert_eq!(menu.heading.as_deref(), Some(expected));

            let mut reply = ContextMenu::new(Pos2::new(100.0, 100.0));
            reply.heading = Some("Reply".into());
            // Both go through the identical `menu.heading` field and draw path.

            let ctx = Context::default();
            barehand_ui::install(&ctx, false);
            barehand_ui::motion::set_enabled(&ctx, false);
            let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0));
            let mut icons = IconCache::new();
            let mut m = menu;
            let mut heading_texts = Vec::new();
            for frame in 0..2 {
                let mut out = ctx.run_ui(
                    egui::RawInput {
                        time: Some(frame as f64 * 0.02),
                        screen_rect: Some(screen),
                        ..Default::default()
                    },
                    |_| {
                        draw(&ctx, screen, &mut m, Palette::light(), &mut icons, true);
                    },
                );
                if frame == 1 {
                    for shape in &out.shapes {
                        if let egui::Shape::Text(t) = &shape.shape
                            && t.galley.job.text == expected
                        {
                            heading_texts.push((
                                t.galley.job.text.clone(),
                                t.galley.size().y,
                            ));
                        }
                    }
                }
                out.textures_delta.clear();
            }
            assert_eq!(heading_texts.len(), 1, "selection heading should paint once: {heading_texts:?}");
            assert!((heading_texts[0].1 - 15.4).abs() < 2.0, "11.5pt regular caption height");
        }
    }

    #[test]
    fn painted_item_icons_use_optical_bounds_on_the_label_midline() {
        for palette in [Palette::light(), Palette::dark()] {
            let ctx = Context::default();
            barehand_ui::install(&ctx, palette.dark);
            barehand_ui::motion::set_enabled(&ctx, false);
            let screen = Rect::from_min_size(Pos2::new(80.0, 60.0), Vec2::new(320.0, 400.0));
            let mut menu = ContextMenu::new(screen.center());
            menu.item(
                "Unread",
                Some("unread"),
                Some("Ctrl+U".into()),
                ContextAction::Copy("fixture".into()),
            );
            let mut icons = IconCache::new();
            let mut checked = false;
            for frame in 0..3 {
                let probe = frame == 2;
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        time: Some(frame as f64 * 0.02),
                        screen_rect: Some(screen),
                        ..Default::default()
                    },
                    |_| {
                        draw(&ctx, screen, &mut menu, palette, &mut icons, true);
                        if probe {
                            let row = Rect::from_min_size(
                                Pos2::new(menu.panel.left() + 5.0, menu.panel.top() + 5.0),
                                Vec2::new(menu.panel.width() - 10.0, ROW_HEIGHT),
                            );
                            let nominal =
                                Rect::from_center_size(Pos2::new(row.left() + 18.0, row.center().y), Vec2::splat(15.0));
                            let painter =
                                ctx.layer_painter(egui::LayerId::new(Order::Foreground, Id::unique("icon-probe")));
                            icons.paint_optical(&ctx, &painter, "unread", nominal, palette.muted);
                        }
                    },
                );
                if probe {
                    let row = Rect::from_min_size(
                        Pos2::new(menu.panel.left() + 5.0, menu.panel.top() + 5.0),
                        Vec2::new(menu.panel.width() - 10.0, ROW_HEIGHT),
                    );
                    let mut images = Vec::new();
                    let mut text_centers = Vec::new();
                    for shape in &output.shapes {
                        let bounds = shape.shape.visual_bounding_rect();
                        if matches!(&shape.shape, egui::Shape::Mesh(_))
                            && (bounds.width() - 15.0).abs() < 0.01
                            && (bounds.height() - 15.0).abs() < 0.01
                        {
                            images.push(bounds);
                        } else if let egui::Shape::Text(text) = &shape.shape {
                            text_centers.push(text.pos.y + barehand_ui::widgets::midline_center(&text.galley));
                        }
                    }
                    assert_eq!(images.len(), 2, "{images:?}");
                    assert!(
                        images[0].min.distance(images[1].min) < 0.01,
                        "the row icon must be drawn with paint_optical: {images:?}"
                    );
                    assert!(!text_centers.is_empty());
                    for center in text_centers {
                        assert!(
                            (center - row.center().y).abs() < 0.1,
                            "label midline {center} does not match the icon row axis {}",
                            row.center().y
                        );
                    }
                    checked = true;
                }
                output.textures_delta.clear();
            }
            assert!(checked, "the icon row was not painted");
        }
    }
}
