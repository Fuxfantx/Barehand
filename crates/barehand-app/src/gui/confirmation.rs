//! Shared confirmation surface for Settings forms and Workbench actions.
use super::App;
use crate::gui::i18n::t;
use barehand_ui::theme::CONTROL_HEIGHT;
use barehand_ui::widgets::{ButtonKind, button_at_enabled, button_width, layout_text};
use barehand_ui::{fonts, theme::Palette};
use egui::{Color32, Context, FontId, Id, Order, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, Vec2};

/// Keep workspace and Trash confirmations in step with the other sheet dialogs.
pub(super) const CONFIRMATION_WIDTH: f32 = 560.0;
pub(super) const CONFIRMATION_PAD: f32 = 20.0;
const CONFIRMATION_TITLE_FONT: f32 = 15.5;
const CONFIRMATION_TITLE_LINE: f32 = CONFIRMATION_TITLE_FONT * 1.4;

/// Show a card body as a Rename-style modal. The body is laid out in a centred, auto-sized Area on
/// top of a dimmed interactable backdrop, so its own card becomes the popup panel.
pub(super) fn confirmation_popup<T>(ctx: &Context, id: &str, body: impl FnOnce(&mut Ui) -> T) -> (T, bool) {
    let screen = ctx.content_rect();
    let mut backdrop_clicked = false;
    let entrance = barehand_ui::motion::Entrance::swift(Id::unique((id, "enter")));
    let opacity = entrance.opacity(ctx);
    egui::Area::new(Id::unique((id, "backdrop-area")))
        .fade_in(false)
        .order(Order::Foreground)
        .fixed_pos(screen.min)
        .interactable(true)
        .show(ctx, |ui| {
            ui.multiply_opacity(opacity);
            ui.memory_mut(|m| m.set_modal_layer(ui.layer_id()));
            ui.set_min_size(screen.size());
            ui.set_clip_rect(screen);
            ui.painter()
                .rect_filled(screen, 0.0, Color32::from_rgba_unmultiplied(10, 10, 14, 102));
            let backdrop = ui.interact(screen, Id::unique((id, "backdrop")), Sense::CLICK);
            backdrop_clicked = backdrop.clicked();
        });
    let shown = egui::Area::new(Id::unique((id, "panel-area")))
        .fade_in(false)
        .order(Order::Tooltip)
        .pivot(egui::Align2::CENTER_CENTER)
        .fixed_pos(screen.center())
        .interactable(true)
        .show(ctx, |ui| {
            ui.multiply_opacity(opacity);
            // Area remembers its previous content height; don't let that become this frame's
            // scroll limit when validation text grows the card or the viewport is resized.
            ui.set_max_height((screen.height() - 24.0).max(0.0));
            let inner = egui::ScrollArea::vertical()
                .id_salt((id, "scroll"))
                .max_height((screen.height() - 24.0).max(0.0))
                .min_scrolled_height(0.0)
                .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
                .show(ui, body)
                .inner;
            // A dialog rises from 8 px below and scale(0.98) to rest on the shared swift clock
            // (same motion grammar as sheet dialogs, never a bare opacity cut).
            entrance.dialog_layer(ctx, ui.layer_id(), ui.min_rect().center());
            inner
        });
    let escape = ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
    let outside = backdrop_clicked
        && !ctx
            .pointer_interact_pos()
            .is_some_and(|position| shown.response.rect.contains(position));
    (shown.inner, escape || outside)
}

/// Reserve the measured fields and footer below the wrapped title and description.
pub(super) fn confirmation_card(
    app: &App,
    ui: &mut Ui,
    width: f32,
    title: &str,
    desc: &str,
    body_h: f32,
) -> (Rect, f32) {
    let palette = app.palette;
    let pad = CONFIRMATION_PAD;
    let inner_w = (width - pad * 2.0).max(20.0);
    let title = layout_text(
        ui.ctx(),
        title,
        FontId::new(CONFIRMATION_TITLE_FONT, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
        inner_w,
        Some(CONFIRMATION_TITLE_LINE),
    );
    let desc = layout_text(
        ui.ctx(),
        desc,
        FontId::new(13.0, fonts::regular()),
        palette.muted,
        inner_w,
        Some(20.15),
    );
    let desc_y = pad + title.size().y + 5.0;
    let fields_y = desc_y + desc.size().y + 14.0;
    let card_h = fields_y + body_h + pad;
    let (card, _) = ui.allocate_exact_size(Vec2::new(width, card_h), Sense::hover());
    let painter = ui.painter();
    super::overlays::paint_panel_shadow(painter, card, 14.0, app.dark, palette.raised);
    painter.rect_stroke(card, 14.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
    painter.galley(card.min + Vec2::splat(pad), title, Color32::PLACEHOLDER);
    painter.galley(card.min + Vec2::new(pad, desc_y), desc, Color32::PLACEHOLDER);
    (card, card.top() + fields_y)
}

/// Right-align the actions or stack them, keeping the recommended one last.
fn action_rects(width: f32, cancel: f32, danger: Option<f32>, primary: f32) -> (Rect, Option<Rect>, Rect) {
    let total = cancel + 8.0 + danger.map_or(0.0, |w| w + 8.0) + primary;
    let mut cursor = Pos2::new((width - total).max(0.0), 0.0);
    let mut next = |w: f32| {
        let start = cursor;
        let w = if total > width {
            cursor.y += CONTROL_HEIGHT + 8.0;
            width
        } else {
            cursor.x += w + 8.0;
            w
        };
        Rect::from_min_size(start, Vec2::new(w, CONTROL_HEIGHT))
    };
    (next(cancel), danger.map(&mut next), next(primary))
}

#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq)]
pub(super) enum Choice {
    Cancel,
    Primary,
    Danger,
}

pub(super) struct Actions<'a> {
    cancel: (&'static str, Rect),
    danger: Option<(&'a str, Rect)>,
    primary: (&'a str, Rect),
}

impl<'a> Actions<'a> {
    pub(super) fn new(app: &App, ui: &Ui, width: f32, primary: &'a str, danger: Option<&'a str>) -> Self {
        let cancel = t(app.cfg.language, "Cancel", "取消");
        let measure = |label: &str| button_width(ui, label, None);
        let (left, middle, right) = action_rects(width, measure(cancel), danger.map(measure), measure(primary));
        Self {
            cancel: (cancel, left),
            danger: danger.zip(middle),
            primary: (primary, right),
        }
    }

    pub(super) fn height(&self) -> f32 {
        self.primary.1.bottom()
    }

    pub(super) fn show(self, ui: &Ui, id: Id, origin: Vec2, palette: Palette, ready: bool) -> Option<Choice> {
        let mut answer = None;
        let mut draw = |(label, rect): (&str, Rect), kind, choice: Choice| {
            let enabled = ready || choice == Choice::Cancel;
            if button_at_enabled(
                ui,
                rect.translate(origin),
                label,
                kind,
                id.with(choice),
                palette,
                enabled,
            ) {
                answer = Some(choice);
            }
        };
        draw(self.cancel, ButtonKind::Secondary, Choice::Cancel);
        if let Some(danger) = self.danger {
            draw(danger, ButtonKind::Danger, Choice::Danger);
        }
        draw(self.primary, ButtonKind::Primary, Choice::Primary);
        answer
    }
}

pub(super) struct Prompt<'a> {
    pub title: &'a str,
    pub desc: &'a str,
    pub primary: &'a str,
    pub danger: Option<&'a str>,
}

pub(super) fn choose(
    app: &App,
    ctx: &Context,
    site: &str,
    Prompt {
        title,
        desc,
        primary,
        danger,
    }: Prompt<'_>,
    ready: bool,
) -> Option<Choice> {
    let (answer, close) = confirmation_popup(ctx, site, |ui| {
        let width = (ctx.content_rect().width() - 24.0).clamp(0.0, CONFIRMATION_WIDTH);
        let actions = Actions::new(app, ui, (width - 2.0 * CONFIRMATION_PAD).max(0.0), primary, danger);
        let (card, y) = confirmation_card(app, ui, width, title, desc, actions.height());
        let origin = Vec2::new(card.left() + CONFIRMATION_PAD, y);
        actions.show(ui, Id::unique(site), origin, app.palette, ready)
    });
    if close { Some(Choice::Cancel) } else { answer }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn footer_fits_narrow_cards_with_or_without_a_danger_action() {
        for width in [96.0, 520.0] {
            for move_w in [None, Some(64.0)] {
                let (cancel, move_rect, copy) = action_rects(width, 70.0, move_w, 60.0);
                assert_eq!(move_rect.is_some(), move_w.is_some());
                assert_eq!(copy.right(), width);
                assert_eq!(copy.top() > cancel.top(), width == 96.0);
                let mut previous = cancel;
                assert!(cancel.left() >= 0.0);
                for rect in move_rect.into_iter().chain([copy]) {
                    assert!(rect.left() >= 0.0 && rect.right() <= width);
                    assert!(!previous.intersects(rect));
                    previous = rect;
                }
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn keyboard_confirmation_respects_availability_language_and_dpi() {
        use super::super::tests::test_app;
        use barehand_core::config::Language;
        let (mut app, root) = test_app("confirmation-keyboard");
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        for (language, label, danger) in [
            (Language::English, "Keep changes", "Overwrite"),
            (Language::Chinese, "保留更改", "覆盖"),
        ] {
            app.cfg.language = language;
            for scale in [1.0, 1.25, 1.5, 2.0] {
                let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(540.0, 720.0) / scale);
                let frame = |ready, key: Option<egui::Key>| {
                    let mut input = egui::RawInput {
                        screen_rect: Some(screen),
                        ..Default::default()
                    };
                    input
                        .viewports
                        .get_mut(&egui::ViewportId::ROOT)
                        .unwrap()
                        .native_pixels_per_point = Some(scale);
                    if let Some(key) = key {
                        for pressed in [true, false] {
                            input.events.push(egui::Event::Key {
                                key,
                                physical_key: None,
                                pressed,
                                repeat: false,
                                modifiers: egui::Modifiers::NONE,
                            });
                        }
                    }
                    let mut answer = None;
                    ctx.run_ui(input, |_| {
                        answer = choose(
                            &app,
                            &ctx,
                            "keyboard-dpi",
                            Prompt {
                                title: label,
                                desc: "Working · 10s",
                                primary: label,
                                danger: Some(danger),
                            },
                            ready,
                        );
                    })
                    .drop_without_applying_deltas();
                    answer
                };
                let action = |choice| Id::unique("keyboard-dpi").with(choice);
                for _ in 0..4 {
                    assert_eq!(frame(false, None), None);
                }
                let primary = action(Choice::Primary);
                let disabled = ctx.read_response(primary).unwrap();
                assert!(!disabled.enabled());
                assert!(screen.contains_rect(disabled.rect));
                assert!(ctx.read_response(action(Choice::Cancel)).unwrap().enabled());
                ctx.memory_mut(|m| m.request_focus(primary));
                assert_eq!(frame(false, Some(egui::Key::Enter)), None);
                assert_eq!(frame(true, None), None);
                ctx.memory_mut(|m| m.request_focus(primary));
                assert_eq!(frame(true, Some(egui::Key::Enter)), Some(Choice::Primary));
                assert_eq!(frame(true, Some(egui::Key::Escape)), Some(Choice::Cancel));
            }
        }
        drop(app);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn choices_require_an_enabled_button_click_and_backdrop_or_escape_cancel() {
        use super::super::tests::test_app;
        use crate::test_support::click_at;
        let (app, root) = test_app("confirmation");
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let frame = |events, ready| {
            let mut answer = None;
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(820.0, 500.0))),
                    events,
                    ..Default::default()
                },
                |_| {
                    answer = choose(
                        &app,
                        &ctx,
                        "test-choose",
                        Prompt {
                            title: "Undo?",
                            desc: "Status",
                            primary: "Keep changes",
                            danger: Some("Overwrite"),
                        },
                        ready,
                    );
                },
            )
            .drop_without_applying_deltas();
            answer
        };
        for _ in 0..3 {
            assert_eq!(frame(vec![], false), None);
        }
        let click = |choice| {
            click_at(
                ctx.read_response(Id::unique("test-choose").with(choice))
                    .unwrap()
                    .rect
                    .center(),
            )
        };
        assert_eq!(frame(click(Choice::Danger), false), None);
        assert_eq!(frame(vec![], true), None);
        for choice in [Choice::Primary, Choice::Danger, Choice::Cancel] {
            assert_eq!(frame(click(choice), true), Some(choice));
        }
        assert_eq!(frame(click_at(Pos2::new(5.0, 5.0)), true), Some(Choice::Cancel));
        let escape = egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        assert_eq!(frame(vec![escape], true), Some(Choice::Cancel));
        drop(app);
        let _ = std::fs::remove_dir_all(root);
    }
}
