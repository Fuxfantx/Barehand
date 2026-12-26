//! The one dropdown menu grammar for the window: Settings selects, compact tab pickers, the
//! Workbench page selector, Git menus and the header branch switcher.
//!
//! Why not `egui::Popup` / `egui::ComboBox` here: `Popup` runs an invisible `Area` sizing pass on
//! its first frame (so the panel appears at a guessed rect, or as an empty box, for one frame) and
//! the foreground exit sweep replays a mirrored ghost *after* the popup has already vanished.
//! Both behaviours read as "flash once, then close" or a jump on open.
//!
//! Here open and close share ONE reversible clock (`motion::fraction_with` on the shared
//! cubic-bezier curve) applied to the live menu's own layer. Content is laid out once at its real
//! width and shifted to its measured anchor rect before the frame is tessellated, so even the
//! first painted frame sits in its exact place. During exit `AreaState.interactable` is `false`,
//! so the fading menu never swallows a click meant for the page underneath.

use barehand_ui::icons::IconCache;
use barehand_ui::theme::Palette;
use barehand_ui::{fonts, motion, theme, widgets};
use egui::emath::{Align, TSTransform};
use egui::{
    Align2, AreaState, Color32, Context, CursorIcon, FontId, Id, Key, LayerId, Layout, Margin, Modifiers, Order, Pos2,
    Rect, RectAlign, Response, Sense, Stroke, StrokeKind, Ui, UiBuilder, Vec2,
};

const SCREEN_INSET: f32 = 8.0;
const RISE_DISTANCE: f32 = 5.0;

#[derive(Clone, Copy)]
pub(super) struct MenuSpec {
    pub id: Id,
    pub anchor: Rect,
    pub width: f32,
    pub max_height: f32,
    pub align: RectAlign,
    pub gap: f32,
    pub inset: f32,
}

impl MenuSpec {
    pub fn new(id: Id, anchor: Rect, width: f32, align: RectAlign) -> Self {
        Self {
            id,
            anchor,
            width,
            max_height: 280.0,
            align,
            gap: 6.0,
            inset: theme::MENU_INSET,
        }
    }

    pub fn max_height(mut self, height: f32) -> Self {
        self.max_height = height.max(40.0);
        self
    }

    pub fn gap(mut self, gap: f32) -> Self {
        self.gap = gap;
        self
    }

    pub fn inset(mut self, inset: f32) -> Self {
        self.inset = inset;
        self
    }
}

pub(super) struct MenuOut {
    /// True when Escape or an outside click asked an OPEN menu to close. Callers OR this with
    /// their own close actions (`if close || out.close { self.open = false; }`).
    pub close: bool,
}

pub(super) const MENU_ITEM_HEIGHT: f32 = 28.0;
pub(super) const MENU_ITEM_ICON_X: f32 = 15.0;
pub(super) const MENU_ITEM_TEXT_X: f32 = 28.0;
pub(super) const MENU_ITEM_FONT: f32 = 12.5;

fn choose_align(preferred: RectAlign, screen: Rect, anchor: &Rect, size: Vec2, gap: f32) -> RectAlign {
    let fallbacks: &[RectAlign] = if preferred.parent.y() == Align::Max {
        &[
            preferred,
            RectAlign::BOTTOM_END,
            RectAlign::TOP_START,
            RectAlign::TOP_END,
        ]
    } else if preferred.parent.y() == Align::Min {
        &[
            preferred,
            RectAlign::TOP_END,
            RectAlign::BOTTOM_START,
            RectAlign::BOTTOM_END,
        ]
    } else {
        &[preferred]
    };
    RectAlign::find_best_align(
        fallbacks.iter().copied(),
        screen.shrink(SCREEN_INSET),
        *anchor,
        gap,
        size,
    )
    .unwrap_or(preferred)
}

fn constrain_to_screen(rect: Rect, screen: Rect) -> Rect {
    let width = rect.width().min((screen.width() - SCREEN_INSET * 2.0).max(1.0));
    let height = rect.height().min((screen.height() - SCREEN_INSET * 2.0).max(1.0));
    let min_x = (screen.right() - SCREEN_INSET - width).max(screen.left() + SCREEN_INSET);
    let min_y = (screen.bottom() - SCREEN_INSET - height).max(screen.top() + SCREEN_INSET);
    let x = rect.left().clamp(screen.left() + SCREEN_INSET, min_x);
    let y = rect.top().clamp(screen.top() + SCREEN_INSET, min_y);
    Rect::from_min_size(Pos2::new(x, y), Vec2::new(width, height))
}

/// Draw a Barehand picker trigger (text + chevron that turns with the menu). `form` selects the
/// `INPUT_RADIUS` (10 px) radius shared with text fields; otherwise the shared control radius.
pub(super) fn trigger(
    ui: &mut Ui,
    rect: Rect,
    id: Id,
    label: &str,
    open: bool,
    palette: Palette,
    form: bool,
) -> Response {
    let response = ui.interact(rect, id, Sense::click());
    let ctx = ui.ctx();
    let hover = motion::hover(ctx, id.with("hover"), response.hovered() || open);
    let press = motion::hover(ctx, id.with("press"), response.is_pointer_button_down_on());
    let fill = palette
        .fill
        .lerp_to_gamma(palette.fill_strong, (hover * 0.7 + press * 0.3).min(1.0));
    let border = if open {
        palette.muted
    } else if hover > 0.01 {
        palette.hair.lerp_to_gamma(palette.muted, hover)
    } else {
        palette.hair
    };
    let radius = if form {
        f32::from(theme::INPUT_RADIUS)
    } else {
        theme::control_radius(rect.height())
    };
    let painter = ui.painter();
    painter.rect_filled(rect, radius, fill);
    painter.rect_stroke(rect, radius, Stroke::new(1.0, border), StrokeKind::Inside);
    paint_chevron(
        ctx,
        painter,
        id.with("chevron"),
        rect.right() - 17.0,
        rect.center().y,
        open,
        palette.muted,
    );
    let galley = widgets::truncated_line(
        ctx,
        label,
        FontId::new(13.0, fonts::regular()),
        if open || hover > 0.5 { palette.ink } else { palette.soft },
        (rect.width() - 40.0).max(0.0),
    );
    widgets::paint_galley_text_band_centered(painter, rect.left() + 12.0, rect.center().y, galley);
    if response.has_focus() {
        painter.rect_stroke(
            rect.expand(1.0),
            radius + 1.0,
            Stroke::new(1.5, palette.accent),
            StrokeKind::Inside,
        );
    }
    response.on_hover_cursor(CursorIcon::PointingHand)
}

/// Paint the shared disclosure chevron, rotating 180° on the swift clock when `open` changes.
pub(super) fn paint_chevron(
    ctx: &Context,
    painter: &egui::Painter,
    id: Id,
    x: f32,
    y: f32,
    open: bool,
    color: Color32,
) {
    let angle = motion::fraction(ctx, id, if open { 1.0 } else { 0.0 }) * std::f32::consts::PI;
    let (sin, cos) = angle.sin_cos();
    let point = |lx: f32, ly: f32| Pos2::new(x + lx * cos - ly * sin, y + lx * sin + ly * cos);
    painter.add(egui::Shape::Path(egui::epaint::PathShape::line(
        vec![point(-3.8, -1.6), point(0.0, 2.2), point(3.8, -1.6)],
        egui::epaint::PathStroke::new(1.4, color),
    )));
}

/// A single menu option row in the shared dropdown style: 6 px inner radius, shared hover wash,
/// optional leading icon and a right-hand check mark on the selected option.
#[allow(clippy::too_many_arguments)]
pub(super) fn option_row(
    ui: &mut Ui,
    id: Id,
    label: &str,
    selected: bool,
    highlighted: bool,
    enabled: bool,
    icon: Option<&str>,
    mut icons: Option<&mut IconCache>,
    palette: Palette,
) -> Response {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), MENU_ITEM_HEIGHT), Sense::hover());
    let response = ui.interact(rect, id, if enabled { Sense::click() } else { Sense::hover() });
    let wash_on = highlighted || (enabled && (response.hovered() || response.has_focus()));
    if enabled && wash_on {
        let wash = palette.hover.lerp_to_gamma(
            palette.press,
            if response.is_pointer_button_down_on() { 0.5 } else { 0.0 },
        );
        ui.painter().rect_filled(
            rect,
            theme::MENU_ITEM_RADIUS,
            wash.gamma_multiply(motion::row_hover(ui.ctx(), id.with("wash"), true).max(0.35)),
        );
    }
    let text_left = if icon.is_some() {
        rect.left() + MENU_ITEM_TEXT_X
    } else {
        rect.left() + 10.0
    };
    if let Some(icon) = icon
        && let Some(icons) = icons.as_deref_mut()
    {
        icons.paint_optical(
            ui.ctx(),
            ui.painter(),
            icon,
            Rect::from_center_size(
                Pos2::new(rect.left() + MENU_ITEM_ICON_X, rect.center().y),
                Vec2::splat(14.0),
            ),
            if enabled { palette.muted } else { palette.faint },
        );
    }
    let check = selected;
    let text_right = if check {
        rect.right() - 28.0
    } else {
        rect.right() - 10.0
    };
    let family = if selected {
        fonts::named(fonts::SEMIBOLD)
    } else {
        fonts::regular()
    };
    let galley = widgets::truncated_line(
        ui.ctx(),
        label,
        FontId::new(MENU_ITEM_FONT, family),
        if !enabled {
            palette.faint
        } else if selected {
            palette.ink
        } else {
            palette.soft
        },
        (text_right - text_left).max(0.0),
    );
    widgets::paint_galley_text_band_centered(
        &ui.painter().with_clip_rect(rect.intersect(ui.clip_rect())),
        text_left,
        rect.center().y,
        galley,
    );
    if check {
        let rect = Rect::from_center_size(Pos2::new(rect.right() - 15.0, rect.center().y), Vec2::splat(13.0));
        if let Some(icons) = icons {
            icons.paint_optical(ui.ctx(), ui.painter(), "check", rect, palette.accent);
        } else {
            ui.painter().add(egui::Shape::line(
                vec![
                    Pos2::new(rect.left(), rect.center().y),
                    Pos2::new(rect.left() + 4.0, rect.bottom() - 3.0),
                    Pos2::new(rect.right(), rect.top() + 2.0),
                ],
                Stroke::new(1.5, palette.accent),
            ));
        }
    }
    if enabled {
        response.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        response
    }
}

pub(super) fn section_label(ui: &mut Ui, text: &str, palette: Palette) {
    ui.add_space(3.0);
    let galley = widgets::truncated_line(
        ui.ctx(),
        text,
        FontId::new(11.0, fonts::regular()),
        palette.faint,
        (ui.available_width() - 10.0).max(0.0),
    );
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 20.0), Sense::hover());
    widgets::paint_galley_midline_centered(ui.painter(), rect.left() + 10.0, rect.center().y, galley);
}

/// Show a dropdown panel with the shared surface and reversible open/close motion. Safe to call
/// every frame; returns `close = true` only while logically open.
pub(super) fn menu(
    ui: &mut Ui,
    spec: MenuSpec,
    open: bool,
    palette: Palette,
    content: impl FnOnce(&mut Ui),
) -> MenuOut {
    let ctx = ui.ctx().clone();
    let progress = motion::fraction_with(
        &ctx,
        spec.id.with("openness"),
        if open { 1.0 } else { 0.0 },
        motion::ENTER_SECONDS,
    );
    if !open && progress <= 0.0 {
        ctx.data_mut(|d| d.remove::<bool>(spec.id.with("dropdown-was-open")));
        return MenuOut { close: false };
    }

    let layer_id = LayerId::new(Order::Tooltip, spec.id.with("dropdown-layer"));
    let screen = ctx.content_rect();
    let available_height = (screen.height() - SCREEN_INSET * 2.0).max(40.0);
    let provisional_height = spec.max_height.min(available_height);
    let size_hint = Vec2::new(spec.width.max(80.0), provisional_height);
    let initial_align = choose_align(spec.align, screen, &spec.anchor, size_hint, spec.gap);
    let provisional = initial_align.align_rect(&spec.anchor, size_hint, spec.gap);

    let mut root = ui.new_child(UiBuilder {
        layer_id: Some(layer_id),
        max_rect: Some(provisional),
        layout: Some(Layout::top_down(egui::Align::Min)),
        ..Default::default()
    });
    root.set_clip_rect(screen);
    // Never multiply by literal 0.0 while painting: Painter emits Shape::Noop at opacity 0,
    // which would turn the first open frame (progress == 0) into an empty/missing panel.
    root.multiply_opacity(0.2 + 0.8 * progress.clamp(0.0, 1.0));

    let inset = spec.inset.round() as i8;
    let frame = egui::Frame::new()
        .fill(palette.raised)
        .stroke(Stroke::new(1.0, palette.hair))
        .corner_radius(theme::MENU_RADIUS)
        .shadow(theme::popup_shadow(palette.dark))
        .inner_margin(Margin::same(inset));
    let mut prepared = frame.begin(&mut root);
    prepared.content_ui.spacing_mut().item_spacing.y = 0.0;
    let content_w = (spec.width - 2.0 * (f32::from(inset) + 1.0)).max(24.0);
    prepared.content_ui.set_min_width(content_w);
    prepared.content_ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
    prepared.content_ui.scope_builder(
        UiBuilder {
            disabled: !open,
            ..Default::default()
        },
        content,
    );
    let response = prepared.end(&mut root);

    let actual_size = Vec2::new(response.rect.width().max(spec.width), response.rect.height());
    let align = choose_align(spec.align, screen, &spec.anchor, actual_size, spec.gap);
    let target_rect = constrain_to_screen(align.align_rect(&spec.anchor, actual_size, spec.gap), screen);
    let delta = target_rect.min - response.rect.min;
    if delta != Vec2::ZERO {
        ctx.transform_layer_shapes_after_rounding(layer_id, TSTransform::from_translation(delta));
    }
    let panel_rect = response.rect.translate(delta);

    // Open/close motion around the anchor edge facing the trigger. `progress` is already curved
    // by `motion::ease` (`cubic-bezier(.2,.8,.2,1)`) and is reversible mid-flight.
    if progress < 1.0 {
        let pivot = align.child();
        let origin = Pos2::new(
            if pivot.x() == Align::Max {
                panel_rect.right()
            } else {
                panel_rect.left()
            },
            if pivot.y() == Align::Max {
                panel_rect.bottom()
            } else {
                panel_rect.top()
            },
        );
        let scale = motion::POP_FROM + (1.0 - motion::POP_FROM) * progress;
        let ty = if pivot.y() == Align::Max {
            RISE_DISTANCE
        } else {
            -RISE_DISTANCE
        } * (1.0 - progress);
        ctx.transform_layer_shapes_after_rounding(
            layer_id,
            TSTransform {
                scaling: scale,
                translation: origin.to_vec2() * (1.0 - scale) + Vec2::new(0.0, ty),
            },
        );
    }

    // Track a press that STARTED outside an already-open menu so clicking the trigger's own
    // toggle button never double-closes, and a click on the opening frame doesn't close instantly.
    let was_open_key = spec.id.with("dropdown-was-open");
    let press_out_key = spec.id.with("dropdown-press-outside");
    let was_open_prev = ctx.data(|d| d.get_temp::<bool>(was_open_key)).unwrap_or(false);
    // Never call `ctx.data_mut` inside `ctx.input`: both lock the same Context RwLock.
    let pressed_outside = ctx.input(|input| {
        if input.pointer.any_pressed()
            && let Some(pos) = input.pointer.interact_pos()
        {
            Some(!spec.anchor.contains(pos) && !panel_rect.contains(pos))
        } else {
            None
        }
    });
    if let Some(outside) = pressed_outside {
        ctx.data_mut(|d| d.insert_temp(press_out_key, outside && was_open_prev));
    }
    let mut close = false;
    if open {
        if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
            close = true;
        }
        let outside_click = ctx.input(|input| input.pointer.any_click())
            && ctx.data(|d| d.get_temp::<bool>(press_out_key)).unwrap_or(false);
        if outside_click {
            close = true;
            ctx.data_mut(|d| d.insert_temp(press_out_key, false));
        }
    }

    let state = AreaState {
        pivot_pos: Some(panel_rect.min),
        pivot: Align2::LEFT_TOP,
        size: Some(panel_rect.size()),
        // While closing, let clicks and hover pass straight through to the surface underneath.
        interactable: open,
        last_became_visible_at: Some(ctx.input(|i| i.time)),
    };
    ctx.memory_mut(|memory| {
        let areas = memory.areas_mut();
        areas.set_state(layer_id, state);
        if open && !was_open_prev {
            areas.move_to_top(layer_id);
        }
    });
    ctx.data_mut(|d| d.insert_temp(was_open_key, open));

    MenuOut { close }
}

/// Shared text select used by Settings and compact period/tab pickers. Its open flag lives in
/// egui data so pages do not need to keep per-select booleans.
#[allow(clippy::too_many_arguments)]
pub(super) fn select(
    ui: &mut Ui,
    rect: Rect,
    id: &'static str,
    selected: &str,
    options: &[String],
    palette: Palette,
    form: bool,
    max_height: f32,
) -> Option<usize> {
    let base = Id::unique(id);
    let open_key = id_open_key(id);
    let mut open = ui.ctx().data(|d| d.get_temp::<bool>(open_key)).unwrap_or(false);
    let response = trigger(ui, rect, base.with("trigger"), selected, open, palette, form);
    if response.clicked() {
        open = !open;
    }
    let (picked, out_close) = run_select_popup(ui, rect, base, open, selected, options, palette, max_height);
    if out_close || picked.is_some() {
        open = false;
    }
    ui.ctx().data_mut(|d| d.insert_temp(open_key, open));
    picked
}

fn id_open_key(id: &str) -> Id {
    Id::unique(("dropdown-open", id))
}

#[allow(clippy::too_many_arguments)]
fn run_select_popup(
    ui: &mut Ui,
    rect: Rect,
    base: Id,
    open: bool,
    selected: &str,
    options: &[String],
    palette: Palette,
    max_height: f32,
) -> (Option<usize>, bool) {
    let mut picked = None;
    let mut choose: Option<usize> = None;
    let out = menu(
        ui,
        MenuSpec::new(
            base.with("menu"),
            rect,
            rect.width().max(140.0),
            RectAlign::BOTTOM_START,
        )
        .max_height(max_height)
        .gap(5.0),
        open,
        palette,
        |ui| {
            // Keyboard navigation while open: Up/Down move a highlight, Enter selects.
            let highlight_key = base.with("highlight");
            let mut highlight = ui
                .ctx()
                .data(|d| d.get_temp::<usize>(highlight_key))
                .unwrap_or_else(|| options.iter().position(|o| o == selected).unwrap_or(0))
                .min(options.len().saturating_sub(1));
            if open && !options.is_empty() {
                ui.ctx().input_mut(|input| {
                    if input.consume_key(Modifiers::NONE, Key::ArrowDown) {
                        highlight = (highlight + 1) % options.len();
                    }
                    if input.consume_key(Modifiers::NONE, Key::ArrowUp) {
                        highlight = (highlight + options.len() - 1) % options.len();
                    }
                    if input.consume_key(Modifiers::NONE, Key::Enter) {
                        choose = Some(highlight);
                    }
                });
                ui.ctx().data_mut(|d| d.insert_temp(highlight_key, highlight));
            }
            egui::ScrollArea::vertical()
                .id_salt(base.with("scroll"))
                .max_height(max_height - 14.0)
                .auto_shrink([false, true])
                .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
                .show(ui, |ui| {
                    for (index, option) in options.iter().enumerate() {
                        let highlighted = index == highlight;
                        let row = option_row(
                            ui,
                            base.with(("option", index)),
                            option,
                            option.as_str() == selected,
                            highlighted,
                            true,
                            None,
                            None,
                            palette,
                        );
                        if row.clicked() {
                            picked = Some(index);
                        }
                    }
                });
        },
    );
    if let Some(enter_choice) = choose {
        picked = Some(enter_choice);
    }
    (picked, out.close)
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::Event;

    fn key_escape() -> Event {
        Event::Key {
            key: Key::Escape,
            physical_key: Some(Key::Escape),
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }
    }

    fn mouse(pos: Pos2, pressed: bool) -> Event {
        Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        }
    }

    fn text_pos(shapes: &[egui::epaint::ClippedShape], needle: &str) -> Option<(Pos2, f32)> {
        shapes.iter().find_map(|c| match &c.shape {
            egui::Shape::Text(t) if t.galley.text() == needle => {
                Some((c.transform_after_tessellation.mul_pos(t.pos), t.opacity_factor))
            }
            _ => None,
        })
    }

    #[test]
    fn dropdown_paints_its_first_frame_at_its_spot_and_closes_without_a_flash() {
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        motion::set_enabled(&ctx, true);
        let palette = Palette::light();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0));
        let anchor = Rect::from_min_size(Pos2::new(120.0, 100.0), Vec2::new(180.0, 34.0));
        let options = vec!["Alpha".to_owned(), "Beta".to_owned(), "Gamma".to_owned()];
        let time = 10.0_f64;

        let run = |time: f64, events: Vec<Event>| {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    predicted_dt: 1.0 / 60.0,
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let picked = select(
                        ui,
                        anchor,
                        "test-dropdown-flash",
                        "Alpha",
                        &options,
                        palette,
                        true,
                        240.0,
                    );
                    assert!(picked.is_none());
                },
            );
            let shapes = std::mem::take(&mut out.shapes);
            out.textures_delta.clear();
            shapes
        };

        let base_time = time;
        run(base_time, vec![Event::PointerMoved(anchor.center())]);
        run(base_time + 0.02, vec![mouse(anchor.center(), true)]);
        let first_open = run(base_time + 0.04, vec![mouse(anchor.center(), false)]);
        let beta_first = text_pos(&first_open, "Beta").expect("Beta painted on the very first open frame");
        assert!(beta_first.1 > 0.15, "first frame is painted, not opacity 0 (Noop)");

        // Settle fully open: position and layer ownership.
        let mut settled_shapes = Vec::new();
        for i in 0..24 {
            settled_shapes = run(base_time + 0.06 + f64::from(i) * 0.02, vec![]);
        }
        let beta_rest = text_pos(&settled_shapes, "Beta").unwrap();
        assert!(beta_rest.1 > 0.99, "settled menu is opaque");
        assert!(
            (beta_first.0 - beta_rest.0).length() < 8.0,
            "first frame lands within a few points of rest, delta {:?}",
            (beta_first.0 - beta_rest.0).length()
        );
        let menu_layer = LayerId::new(
            Order::Tooltip,
            Id::unique("test-dropdown-flash").with("menu").with("dropdown-layer"),
        );
        let inside_pos = Pos2::new(anchor.left() + 30.0, beta_rest.0.y + 4.0);
        assert_eq!(
            ctx.layer_id_at(inside_pos),
            Some(menu_layer),
            "open menu owns hit testing"
        );

        // Press Escape: the closing frame must STILL paint the menu in the SAME layer.
        let t_esc = base_time + 1.0;
        let close0 = run(t_esc, vec![key_escape()]);
        let beta_close0 = text_pos(&close0, "Beta").expect("no empty flash frame on close");
        assert!(
            (beta_close0.0 - beta_rest.0).length() < 4.0,
            "close frame 0 does not jump"
        );
        // Exit frames (from the frame after close) keep painting, never in a ghost layer,
        // and are click-through so clicks pass to the page underneath.
        let close_mid = run(t_esc + 0.03, vec![]);
        assert!(
            text_pos(&close_mid, "Beta").is_some(),
            "menu keeps painting through exit"
        );
        assert_ne!(
            ctx.layer_id_at(inside_pos),
            Some(menu_layer),
            "closing menu is click-through throughout its exit"
        );
        let close_mid2 = run(t_esc + 0.06, vec![]);
        assert!(text_pos(&close_mid2, "Beta").is_some());
        let copies = close_mid2
            .iter()
            .filter(|c| matches!(&c.shape, egui::Shape::Text(t) if t.galley.text() == "Beta"))
            .count();
        assert_eq!(
            copies, 1,
            "exactly one Beta label exists across all layers (no ghost copy)"
        );

        // After the clock, the menu is completely gone and idle.
        let end_shapes = run(t_esc + 0.4, vec![]);
        assert!(text_pos(&end_shapes, "Beta").is_none());
        let again = run(t_esc + 0.5, vec![]);
        assert!(text_pos(&again, "Beta").is_none());
    }

    #[test]
    fn clicking_an_option_returns_its_index_and_closes_the_menu() {
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        motion::set_enabled(&ctx, false);
        let palette = Palette::light();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0));
        let anchor = Rect::from_min_size(Pos2::new(100.0, 80.0), Vec2::new(160.0, 34.0));
        let options = vec!["First".to_owned(), "Second".to_owned()];
        let mut time = 1.0;
        let step = |time: &mut f64, events: Vec<Event>| {
            let mut picked = None;
            let mut out = ctx.run_ui(
                egui::RawInput {
                    time: Some(*time),
                    predicted_dt: 1.0 / 60.0,
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    picked = select(
                        ui,
                        anchor,
                        "test-dropdown-pick",
                        "First",
                        &options,
                        palette,
                        true,
                        240.0,
                    );
                },
            );
            out.textures_delta.clear();
            let shapes = std::mem::take(&mut out.shapes);
            *time += 0.02;
            (shapes, picked)
        };

        step(&mut time, vec![]);
        // Open the trigger.
        step(&mut time, vec![Event::PointerMoved(anchor.center())]);
        step(&mut time, vec![mouse(anchor.center(), true)]);
        let (opened_shapes, _) = step(&mut time, vec![mouse(anchor.center(), false)]);
        let second_pos = text_pos(&opened_shapes, "Second")
            .expect("menu open before clicking option")
            .0;

        let target = Pos2::new(second_pos.x + 10.0, second_pos.y + 6.0);
        step(&mut time, vec![Event::PointerMoved(target)]);
        step(&mut time, vec![mouse(target, true)]);
        let (_, picked) = step(&mut time, vec![mouse(target, false)]);
        assert_eq!(picked, Some(1), "clicking Second selects index 1");

        // Next pass: menu is logically closed (and motion is off so it disappears immediately).
        let (closed_shapes, _) = step(&mut time, vec![]);
        assert!(
            text_pos(&closed_shapes, "Second").is_none(),
            "menu closes after picking an option"
        );
    }

    #[test]
    fn closing_on_a_discarded_multipass_frame_never_flashes_empty_on_the_displayed_pass() {
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        motion::set_enabled(&ctx, true);
        let palette = Palette::light();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(700.0, 500.0));
        let anchor = Rect::from_min_size(Pos2::new(80.0, 60.0), Vec2::new(160.0, 32.0));
        let options = vec!["Alpha".to_owned(), "Beta".to_owned()];

        let mut prime = ctx.run_ui(
            egui::RawInput {
                time: Some(1.0),
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                let _ = select(
                    ui,
                    anchor,
                    "test-multipass-dropdown",
                    "Alpha",
                    &options,
                    palette,
                    true,
                    200.0,
                );
            },
        );
        prime.textures_delta.clear();

        ctx.data_mut(|d| d.insert_temp(Id::unique(("dropdown-open", "test-multipass-dropdown")), true));
        let mut opened = ctx.run_ui(
            egui::RawInput {
                time: Some(1.1),
                predicted_dt: 1.0 / 60.0,
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                let _ = select(
                    ui,
                    anchor,
                    "test-multipass-dropdown",
                    "Alpha",
                    &options,
                    palette,
                    true,
                    200.0,
                );
                motion::sweep_foreground(ui.ctx(), screen);
            },
        );
        let opened_beta = opened
            .shapes
            .iter()
            .filter(|c| matches!(&c.shape, egui::Shape::Text(t) if t.galley.text() == "Beta"))
            .count();
        opened.textures_delta.clear();
        assert_eq!(opened_beta, 1, "settled open menu paints once");

        // Pass 0 draws the menu as open; the host closes it and discards pass 0. Pass 1 runs with
        // open == false and must ALREADY paint the exit (no blank displayed pass and no ghost layer).
        let passes = std::cell::Cell::new(0u32);
        let mut out = ctx.run_ui(
            egui::RawInput {
                time: Some(1.12),
                predicted_dt: 1.0 / 60.0,
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                let p = passes.get();
                passes.set(p + 1);
                // Pass 0 draws the menu as open; then closes and asks for discard. Pass 1 sees closed.
                let open_flag = p == 0;
                ctx.data_mut(|d| d.insert_temp(Id::unique(("dropdown-open", "test-multipass-dropdown")), open_flag));
                let _ = select(
                    ui,
                    anchor,
                    "test-multipass-dropdown",
                    "Alpha",
                    &options,
                    palette,
                    true,
                    200.0,
                );
                motion::sweep_foreground(ui.ctx(), screen);
                if p == 0 {
                    ui.ctx().request_discard("close on discarded pass");
                }
            },
        );
        out.textures_delta.clear();
        let displayed = out
            .shapes
            .iter()
            .filter(|c| matches!(&c.shape, egui::Shape::Text(t) if t.galley.text() == "Beta"))
            .count();
        assert!(passes.get() >= 2, "frame actually ran a discarded pass");
        assert_eq!(
            displayed, 1,
            "displayed pass already paints the closing menu, no blank flash"
        );
    }
}
