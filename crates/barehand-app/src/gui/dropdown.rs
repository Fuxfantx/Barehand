//! The one dropdown menu grammar for the window: Settings selects, compact tab pickers, the
//! Workbench page selector, Git menus and the header branch switcher.
//!
//! Why not `egui::Popup` / `egui::ComboBox` here: `Popup` runs an invisible `Area` sizing pass on
//! its first frame (so the panel appears at a guessed rect, or as an empty box, for one frame) and
//! the foreground exit sweep replays a mirrored ghost *after* the popup has already vanished.
//! Both behaviours read as "flash once, then close" or a jump on open.
//!
//! Open and close share ONE reversible clock (`motion::travel` on the named `ENTER_SECONDS`
//! clock and shared curve) applied to the live menu's own layer. Content is laid out once in
//! layer-local coordinates and mapped to its measured on-screen rect through the layer's
//! persistent transform (`Context::set_transform_layer`), which egui applies to painting AND hit
//! testing alike — so even a menu pushed on-screen or mid-animation answers clicks where its rows
//! are painted. The clock starts from 0 on every reappearance, so arrival fades in from 0 while
//! close eases from the live value. During exit `AreaState.interactable` is `false`, so the fading
//! menu never swallows a click meant for the page underneath.

use barehand_ui::icons::IconCache;
use barehand_ui::theme::Palette;
use barehand_ui::{motion, theme, widgets};
use egui::emath::{Align, GuiRounding as _, TSTransform};
use egui::{
    Align2, AreaState, Color32, Context, CursorIcon, Id, Key, LayerId, Layout, Margin, Modifiers, Order, Pos2, Rect,
    RectAlign, Response, Sense, Stroke, StrokeKind, Ui, UiBuilder, Vec2,
};

const SCREEN_INSET: f32 = 8.0;
const RISE_DISTANCE: f32 = 5.0;

/// A press inside the picker may finish outside while selecting text. Read the
/// original press event, even if the release arrived in the very same frame.
pub(super) fn clicked_outside(ctx: &Context, id: Id, anchor: Rect, panel: Rect, was_open: bool) -> bool {
    let (press, clicked) = ctx.input(|input| {
        let press = input.events.iter().rev().find_map(|event| match event {
            egui::Event::PointerButton { pos, pressed: true, .. } => Some(*pos),
            _ => None,
        });
        (press, input.pointer.any_click())
    });
    if press.is_none() && !clicked {
        return false;
    }
    let key = id.with("dropdown-press-outside");
    ctx.data_mut(|data| {
        if let Some(pos) = press {
            data.insert_temp(key, was_open && !anchor.contains(pos) && !panel.contains(pos));
        }
        clicked && data.remove_temp::<bool>(key).unwrap_or(false)
    })
}

#[derive(Clone, Copy)]
pub(super) struct MenuSpec {
    pub id: Id,
    /// In the trigger UI's layer coordinates.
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
    /// Animated screen bounds, including the exit after the logical menu has closed.
    pub panel: Option<Rect>,
}

pub(super) const MENU_ITEM_HEIGHT: f32 = 28.0;
pub(super) const MENU_ITEM_ICON_X: f32 = 15.0;
pub(super) const MENU_ITEM_TEXT_X: f32 = 28.0;
pub(super) const MENU_ITEM_FONT: f32 = 12.5;

fn choose_align(preferred: RectAlign, screen: Rect, anchor: &Rect, size: Vec2, gap: f32) -> RectAlign {
    let fallbacks = [
        preferred,
        preferred.flipped_x(),
        preferred.flipped_y(),
        preferred.flipped(),
    ];
    RectAlign::find_best_align(fallbacks.into_iter(), menu_bounds(screen), *anchor, gap, size).unwrap_or(preferred)
}

fn menu_bounds(screen: Rect) -> Rect {
    let inset = ((screen.size() - Vec2::splat(1.0)) * 0.5).clamp(Vec2::ZERO, Vec2::splat(SCREEN_INSET));
    screen.shrink2(inset)
}

pub(super) fn constrain_to_screen(rect: Rect, screen: Rect) -> Rect {
    fit(rect, menu_bounds(screen))
}

fn fit(rect: Rect, bounds: Rect) -> Rect {
    let size = rect.size().min(bounds.size()).max(Vec2::ZERO);
    let origin = rect.min.clamp(bounds.min, (bounds.max - size).max(bounds.min));
    Rect::from_min_size(origin, size)
}

/// Prefer the requested side when the full list fits. Otherwise scroll on the
/// roomier side, overlapping the anchor only to keep the fixed tools and one row.
pub(super) fn list_panel(screen: Rect, anchor: Rect, preferred: RectAlign, desired: Vec2, minimum_height: f32) -> Rect {
    const GAP: f32 = 6.0;
    let bounds = menu_bounds(screen);
    let above = (anchor.top() - GAP - bounds.top()).max(0.0);
    let below = (bounds.bottom() - GAP - anchor.bottom()).max(0.0);
    let (room, opposite) = if preferred.parent.y() == Align::Min {
        (above, below)
    } else {
        (below, above)
    };
    let (align, room) = if room < desired.y && room < opposite {
        (preferred.flipped_y(), opposite)
    } else {
        (preferred, room)
    };
    let size = Vec2::new(desired.x, desired.y.min(room.max(minimum_height))).min(bounds.size());
    fit(align.align_rect(&anchor, size, GAP), bounds)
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
        &painter.with_clip_rect(rect),
        id.with("chevron"),
        (rect.right() - 17.0).max(rect.center().x),
        rect.center().y,
        open,
        palette.muted,
    );
    widgets::paint_weighted_label(
        painter,
        Rect::from_min_max(rect.min + Vec2::new(12.0, 0.0), rect.max - Vec2::new(28.0, 0.0)),
        label,
        13.0,
        Align::Min,
        palette.soft.lerp_to_gamma(palette.ink, hover),
        0.0,
    );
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

/// Paint the shared disclosure chevron, rotating 180° on the slide clock when `open` changes.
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
pub(super) fn option_row(
    ui: &mut Ui,
    id: Id,
    label: &str,
    selected: bool,
    enabled: bool,
    icon: Option<(&str, &mut IconCache)>,
    palette: Palette,
) -> Response {
    let response = allocate_option(ui, id, enabled);
    let lit = response.hovered() || response.has_focus();
    let state = OptionState { selected, lit, enabled };
    paint_option(ui, response, label, state, icon, palette)
}

fn allocate_option(ui: &mut Ui, id: Id, enabled: bool) -> Response {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), MENU_ITEM_HEIGHT), Sense::hover());
    ui.interact(rect, id, if enabled { Sense::click() } else { Sense::hover() })
}

struct OptionState {
    selected: bool,
    lit: bool,
    enabled: bool,
}

fn paint_option(
    ui: &Ui,
    response: Response,
    label: &str,
    state: OptionState,
    mut icon: Option<(&str, &mut IconCache)>,
    palette: Palette,
) -> Response {
    let OptionState { selected, lit, enabled } = state;
    let id = response.id;
    let rect = response.rect;
    // A row lights up at once under the pointer or a keyboard highlight and fades out behind it;
    // the same clock runs for every row so a row that loses highlight releases smoothly.
    let wash_t = motion::row_hover(ui.ctx(), id.with("wash"), lit && enabled);
    let press_t = motion::toggle(
        ui.ctx(),
        id.with("press"),
        enabled && response.is_pointer_button_down_on(),
    );
    if wash_t > 0.0 {
        let wash = palette.hover.lerp_to_gamma(palette.press, 0.5 * press_t);
        ui.painter()
            .rect_filled(rect, theme::MENU_ITEM_RADIUS, wash.gamma_multiply(wash_t));
    }
    let text_left = if icon.is_some() {
        rect.left() + MENU_ITEM_TEXT_X
    } else {
        rect.left() + 10.0
    };
    if let Some((icon, icons)) = icon.as_mut() {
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
    // Keep the check's column reserved until its fade-out finishes.
    let selected_t = motion::toggle(ui.ctx(), id.with("selected"), selected);
    let text_right = if selected || selected_t > 0.0 {
        rect.right() - 28.0
    } else {
        rect.right() - 10.0
    };
    // The check mark cross-fades with the label weight on the control clock.
    if selected_t > 0.0 {
        let check_rect = Rect::from_center_size(Pos2::new(rect.right() - 15.0, rect.center().y), Vec2::splat(13.0));
        let check_ink = palette.accent.gamma_multiply(selected_t);
        if let Some((_, icons)) = icon {
            icons.paint_optical(ui.ctx(), ui.painter(), "check", check_rect, check_ink);
        } else {
            ui.painter().add(egui::Shape::line(
                vec![
                    Pos2::new(check_rect.left(), check_rect.center().y),
                    Pos2::new(check_rect.left() + 4.0, check_rect.bottom() - 3.0),
                    Pos2::new(check_rect.right(), check_rect.top() + 2.0),
                ],
                Stroke::new(1.5, check_ink),
            ));
        }
    }
    // The label's weight cross-fades on the control clock, so a selection change eases the text
    // instead of snapping it. Both faces are laid out on the same band and carry the same ink;
    // the semibold copy fades in over the regular one.
    let hover_t = motion::hover(ui.ctx(), id.with("label-hover"), enabled && lit);
    let rest = if enabled { palette.soft } else { palette.faint };
    let ink = if enabled { palette.ink } else { palette.faint };
    let base = rest.lerp_to_gamma(ink, selected_t.max(hover_t));
    widgets::paint_weighted_label(
        ui.painter(),
        Rect::from_min_max(Pos2::new(text_left, rect.top()), Pos2::new(text_right, rect.bottom())),
        label,
        MENU_ITEM_FONT,
        Align::Min,
        base,
        selected_t,
    );
    if enabled {
        response.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        response
    }
}

pub(super) fn menu_item(ui: &mut Ui, icons: &mut IconCache, icon: &str, label: &str, palette: Palette) -> bool {
    menu_item_checked(ui, icons, icon, label, palette, false)
}

/// A menu row with an optional trailing check. The check is a right-side icon rather than text in
/// the label, so the left icon and label origin stay the same on every row.
pub(super) fn menu_item_checked(
    ui: &mut Ui,
    icons: &mut IconCache,
    icon: &str,
    label: &str,
    palette: Palette,
    checked: bool,
) -> bool {
    option_row(
        ui,
        ui.make_persistent_id(("menu-item", label)),
        label,
        checked,
        true,
        Some((icon, icons)),
        palette,
    )
    .clicked()
}

/// The 9 px separator shared by every workbench popover: a hairline with 5 px side insets instead of
/// egui's default separator row, which reserves the theme's 34 px interact height.
pub(super) fn menu_separator(ui: &mut Ui, palette: Palette) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 9.0), Sense::hover());
    ui.painter().rect_filled(
        Rect::from_min_size(
            Pos2::new(rect.left() + 5.0, rect.center().y - 0.5),
            Vec2::new((rect.width() - 10.0).max(0.0), 1.0),
        ),
        0.0,
        palette.hair,
    );
}

pub(super) fn section_label(ui: &mut Ui, text: &str, palette: Palette) {
    ui.add_space(3.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 20.0), Sense::hover());
    widgets::paint_weighted_label(
        ui.painter(),
        Rect::from_min_max(rect.min + Vec2::new(10.0, 0.0), rect.max),
        text,
        11.0,
        Align::Min,
        palette.faint,
        0.0,
    );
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
    // A stored false denotes an exit in progress. At rest there is no layer or clock to update.
    let was_open_key = spec.id.with("dropdown-was-open");
    let previous = ui.ctx().data(|d| d.get_temp::<bool>(was_open_key));
    if !open && previous.is_none() {
        return MenuOut {
            close: false,
            panel: None,
        };
    }
    let was_open_prev = previous.unwrap_or(false);
    let ctx = ui.ctx().clone();
    let layer_id = LayerId::new(Order::Tooltip, spec.id.with("dropdown-layer"));
    let progress = motion::travel(
        &ctx,
        spec.id.with("openness"),
        0.0,
        if open { 1.0 } else { 0.0 },
        motion::ENTER_SECONDS,
    );
    if !open && progress <= 0.0 {
        // `set_transform_layer` is sticky: clear it once the menu is gone so a stale entrance
        // transform never lingers on the idle layer.
        ctx.set_transform_layer(layer_id, TSTransform::IDENTITY);
        ctx.data_mut(|d| d.remove::<bool>(was_open_key));
        return MenuOut {
            close: false,
            panel: None,
        };
    }

    let anchor = ctx.layer_transform_to_global(ui.layer_id()).unwrap_or_default() * spec.anchor;
    let screen = ctx.content_rect();
    // Constrain the actual layout, not just the final anchor. The layer transform translates
    // the frame and every hit target; it cannot shrink an already oversized local frame.
    let room = menu_bounds(screen).size().max(Vec2::splat(1.0));
    let size_hint = Vec2::new(spec.width.max(80.0), spec.max_height).min(room);
    let initial_align = choose_align(spec.align, screen, &anchor, size_hint, spec.gap);
    let provisional = initial_align.align_rect(&anchor, size_hint, spec.gap);

    // Lay out and hit-register every widget once in this layer-local rect, then map local ->
    // screen through the layer's persistent transform (`set_transform_layer`), which egui uses
    // for painting AND hit testing. Unlike `transform_layer_shapes_after_rounding`, neither the
    // screen-constraint push (`delta`) nor the entrance scale/rise leaves input behind at the
    // provisional rect. Local coordinates keep `provisional` as their origin, so a settled menu
    // that needed no push has the identity layer transform.
    let mut root = ui.new_child(UiBuilder {
        layer_id: Some(layer_id),
        max_rect: Some(provisional),
        layout: Some(Layout::top_down(egui::Align::Min)),
        ..Default::default()
    });
    root.set_clip_rect(provisional.expand(2000.0));
    if progress < 1.0 {
        // Fade on the same eased clock as scale/rise, from 0 on arrival and to 0 on exit.
        root.multiply_opacity(progress);
    }

    let inset = spec.inset.round() as i8;
    let frame = egui::Frame::new()
        .fill(palette.raised)
        .stroke(Stroke::new(1.0, palette.hair))
        .corner_radius(theme::MENU_RADIUS)
        .shadow(theme::popup_shadow(palette.dark))
        .inner_margin(Margin::same(inset));
    let mut prepared = frame.begin(&mut root);
    prepared.content_ui.spacing_mut().item_spacing.y = 0.0;
    let content_w = (size_hint.x - frame.total_margin().sum().x).max(0.0);
    prepared.content_ui.set_width(content_w);
    prepared.content_ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
    prepared.content_ui.scope_builder(
        UiBuilder {
            disabled: !open,
            ..Default::default()
        },
        content,
    );
    let response = prepared.end(&mut root);

    let local_rect = response.rect;
    let actual_size = local_rect.size();
    let align = choose_align(spec.align, screen, &anchor, actual_size, spec.gap);
    let target_rect = constrain_to_screen(align.align_rect(&anchor, actual_size, spec.gap), screen);
    // A whole-pixel resting translation commutes with snapping, including when
    // constraint or a placement flip moves the menu far from its layout origin.
    let delta = (target_rect.min - local_rect.min).round_to_pixels(ctx.pixels_per_point());

    // Open/close motion around the anchor edge facing the trigger, folded into ONE local-to-screen
    // layer transform (`origin_local + delta` is the pivot's resting screen position). At rest
    // `scale == 1` and `ty == 0`, leaving pure translation `delta`.
    let pivot = align.child();
    let origin_local = Pos2::new(
        if pivot.x() == Align::Max {
            local_rect.right()
        } else {
            local_rect.left()
        },
        if pivot.y() == Align::Max {
            local_rect.bottom()
        } else {
            local_rect.top()
        },
    );
    let scale = motion::POP_FROM + (1.0 - motion::POP_FROM) * progress;
    let ty = if pivot.y() == Align::Max {
        RISE_DISTANCE
    } else {
        -RISE_DISTANCE
    } * (1.0 - progress);
    let transform = TSTransform {
        scaling: scale,
        translation: delta + origin_local.to_vec2() * (1.0 - scale) + Vec2::new(0.0, ty),
    };
    // Snap in stationary menu space, then move all rows as one mesh. Snapping
    // after scaling causes the different baselines to jump on different frames.
    if progress < 1.0 {
        ctx.graphics_mut(|g| g.entry(layer_id).defer_layer_transform());
    }
    ctx.set_transform_layer(layer_id, transform);
    let panel_rect = transform * local_rect;

    // Track a press that STARTED outside an already-open menu so clicking the trigger's own
    // toggle button never double-closes, and a click on the opening frame doesn't close instantly.
    let outside = clicked_outside(&ctx, spec.id, anchor, panel_rect, was_open_prev);
    let close = open && (ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) || outside);

    let state = AreaState {
        // AreaState lives in the layer's own (local) coordinates; the layer transform puts it
        // on screen for `layer_id_at` and area ordering.
        pivot_pos: Some(local_rect.min),
        pivot: Align2::LEFT_TOP,
        size: Some(local_rect.size()),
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
    if previous != Some(open) {
        ctx.data_mut(|d| d.insert_temp(was_open_key, open));
    }

    MenuOut {
        close,
        panel: (progress > 0.0).then_some(panel_rect),
    }
}

/// Form controls share a fixed popup limit. Compact page navigation uses its panel's height.
pub(super) enum SelectStyle {
    Form,
    Navigation(f32),
}

pub(super) fn select(
    ui: &mut Ui,
    rect: Rect,
    id: &'static str,
    selected: &str,
    options: &[impl AsRef<str>],
    palette: Palette,
    style: SelectStyle,
) -> Option<usize> {
    let max_height = match style {
        SelectStyle::Form => 280.0,
        SelectStyle::Navigation(height) => height,
    };
    let base = Id::unique(id);
    let open_key = id_open_key(id);
    let mut open = ui.ctx().data(|d| d.get_temp::<bool>(open_key)).unwrap_or(false);
    let response = trigger(
        ui,
        rect,
        base.with("trigger"),
        selected,
        open,
        palette,
        matches!(style, SelectStyle::Form),
    );
    if response.clicked() {
        open = !open;
    }
    let spec = select_menu(base, rect, max_height);
    let (picked, out_close) = run_select_popup(ui, spec, open, selected, options, palette);
    if out_close || picked.is_some() {
        open = false;
    }
    ui.ctx().data_mut(|d| d.insert_temp(open_key, open));
    picked
}

fn id_open_key(id: &str) -> Id {
    Id::unique(("dropdown-open", id))
}

fn select_menu(base: Id, rect: Rect, max_height: f32) -> MenuSpec {
    MenuSpec::new(base, rect, rect.width().max(140.0), RectAlign::BOTTOM_START)
        .max_height(max_height)
        .gap(5.0)
}

fn run_select_popup(
    ui: &mut Ui,
    spec: MenuSpec,
    open: bool,
    selected: &str,
    options: &[impl AsRef<str>],
    palette: Palette,
) -> (Option<usize>, bool) {
    let base = spec.id;
    let mut picked = None;
    let highlight_key = base.with("highlight");
    let previous = ui.ctx().data(|d| d.get_temp::<usize>(highlight_key));
    let mut highlight = previous.unwrap_or_default().min(options.len().saturating_sub(1));
    let out = menu(
        ui,
        MenuSpec {
            id: base.with("menu"),
            ..spec
        },
        open,
        palette,
        |ui| {
            // Resolve the current label only on opening, not on every closed frame.
            let mut reveal = open && previous.is_none();
            if open && !options.is_empty() {
                if reveal {
                    highlight = options.iter().position(|o| o.as_ref() == selected).unwrap_or_default();
                }
                ui.ctx().input_mut(|input| {
                    if input.consume_key(Modifiers::NONE, Key::ArrowDown) {
                        highlight = (highlight + 1) % options.len();
                        reveal = true;
                    }
                    if input.consume_key(Modifiers::NONE, Key::ArrowUp) {
                        highlight = (highlight + options.len() - 1) % options.len();
                        reveal = true;
                    }
                    if input.consume_key(Modifiers::NONE, Key::Home) {
                        highlight = 0;
                        reveal = true;
                    }
                    if input.consume_key(Modifiers::NONE, Key::End) {
                        highlight = options.len() - 1;
                        reveal = true;
                    }
                    if input.consume_key(Modifiers::NONE, Key::Enter) {
                        picked = Some(highlight);
                    }
                });
            }
            let pointer_moved = open && !reveal && ui.input(|input| input.pointer.delta() != Vec2::ZERO);
            egui::ScrollArea::vertical()
                .id_salt(base.with("scroll"))
                .min_scrolled_height(0.0)
                .auto_shrink([false, true])
                .scroll_bar_visibility(widgets::scroll_bar_visibility(ui.ctx()))
                .show_rows(ui, MENU_ITEM_HEIGHT, options.len(), |ui, rows| {
                    if reveal && !rows.is_empty() {
                        widgets::reveal_virtual_row(ui, rows.start, highlight, MENU_ITEM_HEIGHT);
                    }
                    for index in rows {
                        let option = options[index].as_ref();
                        let response = allocate_option(ui, base.with(("option", index)), true);
                        if pointer_moved && response.hovered() {
                            highlight = index;
                        }
                        let state = OptionState {
                            selected: option == selected,
                            lit: open && index == highlight,
                            enabled: true,
                        };
                        let row = paint_option(ui, response, option, state, None, palette);
                        if row.clicked() && picked.is_none() {
                            picked = Some(index);
                        }
                    }
                });
        },
    );
    // Persist the highlight only while the open session continues. Every close path — Escape,
    // outside press (`out.close`), pointer selection or Enter — clears it and ends the session so
    // the next open re-initialises from `selected`.
    let stays_open = open && !out.close && picked.is_none();
    if stays_open {
        ui.ctx().data_mut(|d| d.insert_temp(highlight_key, highlight));
    } else if previous.is_some() {
        ui.ctx().data_mut(|d| d.remove::<usize>(highlight_key));
    }
    (picked, out.close)
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::Event;

    #[test]
    fn a_click_is_owned_by_the_press_not_the_last_pointer_position() {
        let ctx = Context::default();
        let click = |x, pressed| Event::PointerButton {
            pos: Pos2::new(x, 20.0),
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        let frame = |events, was_open| {
            let mut outside = false;
            let mut out = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |_| {
                    outside = clicked_outside(
                        &ctx,
                        Id::unique("test-picker"),
                        Rect::NOTHING,
                        Rect::from_min_size(Pos2::new(10.0, 0.0), Vec2::splat(40.0)),
                        was_open,
                    );
                },
            );
            out.textures_delta.clear();
            outside
        };
        assert!(!frame(vec![click(9.0, true), click(9.0, false)], false));
        assert!(!frame(vec![click(11.0, true), click(9.0, false)], true));
        assert!(!frame(vec![click(9.0, true)], true));
        assert!(frame(vec![click(9.0, false)], true));
    }

    fn key_escape() -> Event {
        Event::Key {
            key: Key::Escape,
            physical_key: Some(Key::Escape),
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }
    }

    fn key_press(key: Key) -> Event {
        Event::Key {
            key,
            physical_key: Some(key),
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
                // Painter opacity multiplies the glyph mesh vertex colours, not `opacity_factor`.
                let alpha = t
                    .galley
                    .rows
                    .first()
                    .and_then(|row| row.row.visuals.mesh.vertices.first())
                    .map_or(0.0, |v| f32::from(v.color.a()) / 255.0);
                Some((c.transform_after_tessellation.mul_pos(t.pos), alpha))
            }
            _ => None,
        })
    }

    fn collect_rects(shape: &egui::Shape, out: &mut Vec<(Rect, f32)>) {
        match shape {
            egui::Shape::Rect(r) => out.push((r.rect, f32::from(r.fill.a()) / 255.0)),
            egui::Shape::Vec(shapes) => {
                for s in shapes {
                    collect_rects(s, out);
                }
            }
            _ => {}
        }
    }

    fn panel_surface(shapes: &[egui::epaint::ClippedShape]) -> (Rect, f32) {
        let mut rects = Vec::new();
        for c in shapes {
            let start = rects.len();
            collect_rects(&c.shape, &mut rects);
            for (rect, _) in &mut rects[start..] {
                *rect = c.transform_after_tessellation * *rect;
            }
        }
        rects
            .into_iter()
            .max_by(|a, b| a.0.area().total_cmp(&b.0.area()))
            .expect("menu panel fill rect painted")
    }

    #[test]
    fn a_moving_trigger_opens_its_popup_in_screen_coordinates_and_retires_on_close() {
        let ctx = Context::default();
        motion::set_enabled(&ctx, false);
        let id = Id::unique("moving-trigger");
        let anchor = Rect::from_min_size(Pos2::new(20.0, 25.0), Vec2::new(90.0, 22.0));
        let delta = Vec2::new(90.0, 60.0);
        let frame = |open| {
            let mut panel = None;
            let mut output = ctx.run_ui(Default::default(), |ui| {
                ctx.set_transform_layer(ui.layer_id(), egui::emath::TSTransform::from_translation(delta));
                panel = menu(
                    ui,
                    MenuSpec::new(id, anchor, 140.0, RectAlign::BOTTOM_START),
                    open,
                    Palette::dark(),
                    |ui| {
                        ui.add_space(32.0);
                    },
                )
                .panel;
            });
            output.textures_delta.clear();
            panel
        };
        let panel = frame(true).unwrap();
        assert!((panel.left() - anchor.left() - delta.x).abs() < 1.0);
        assert!(panel.top() >= anchor.bottom() + delta.y);
        assert!(frame(false).is_none() && frame(false).is_none());
        assert!(ctx.data(|d| d.get_temp::<bool>(id.with("dropdown-was-open"))).is_none());
    }

    #[test]
    fn constrained_virtual_select_reveals_initial_and_keyboard_rows_at_the_painted_location() {
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        motion::set_enabled(&ctx, false);
        widgets::set_always_show_scrollbars(&ctx, true);
        let screen = Rect::from_min_size(Pos2::new(105.5, 68.5), Vec2::new(142.0, 153.0));
        let anchor = Rect::from_center_size(screen.center(), Vec2::new(72.0, 34.0));
        let options: Vec<_> = (0..1000).map(|i| format!("Choice {i} 长名称")).collect();
        let base = Id::unique("virtual-select");
        let frame = |events| {
            let mut picked = None;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    picked = run_select_popup(
                        ui,
                        select_menu(base, anchor, 400.0),
                        true,
                        &options[500],
                        &options,
                        Palette::light(),
                    )
                    .0;
                },
            );
            output.textures_delta.clear();
            let layer = LayerId::new(Order::Tooltip, base.with("menu").with("dropdown-layer"));
            let panel = ctx.layer_transform_to_global(layer).unwrap_or_default()
                * AreaState::load(&ctx, layer.id).unwrap().rect();
            assert!(screen.shrink(7.5).contains_rect(panel), "{panel:?} outside {screen:?}");
            let rows = output
                .shapes
                .iter()
                .filter(|s| matches!(s.shape, egui::Shape::Text(_)))
                .count();
            assert!(rows <= 8, "the viewport painted {rows} rows");
            picked
        };
        let visible = |index: usize| {
            let row = ctx
                .read_response(base.with(("option", index)))
                .expect("target row is built");
            let transform = ctx.layer_transform_to_global(row.layer_id).unwrap_or_default();
            assert!(screen.shrink(7.0).contains_rect(transform * row.rect));
            assert!(row.interact_rect.contains(row.rect.center()));
        };
        frame(vec![]);
        frame(vec![]);
        visible(500);
        for (key, index) in [(Key::End, 999), (Key::Home, 0), (Key::ArrowUp, 999)] {
            frame(vec![key_press(key)]);
            frame(vec![]);
            visible(index);
        }
        assert_eq!(frame(vec![key_press(Key::Enter)]), Some(999));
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
                        SelectStyle::Form,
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
        let t_open = base_time + 0.04;
        let first_open = run(base_time + 0.04, vec![mouse(anchor.center(), false)]);
        // First open frame starts at ~0 opacity (no pop-in to 1) and fades in along ENTER_SECONDS.
        let first_alpha = text_pos(&first_open, "Beta").map_or(0.0, |p| p.1);
        assert!(
            first_alpha < 0.05,
            "first open frame is near opacity 0, got {first_alpha}"
        );
        let menu_layer = LayerId::new(
            Order::Tooltip,
            Id::unique("test-dropdown-flash").with("menu").with("dropdown-layer"),
        );
        let to_global_first = ctx
            .layer_transform_to_global(menu_layer)
            .unwrap_or(TSTransform::IDENTITY);
        let area_first = AreaState::load(&ctx, menu_layer.id)
            .expect("menu AreaState on first open frame")
            .rect();
        let panel_first = to_global_first * area_first;
        // A few milliseconds into the clock (before settling) the fade is genuinely part-way.
        let early_open = run(t_open + 0.008, vec![]);

        // Settle fully open: position and layer ownership.
        let mut settled_shapes = Vec::new();
        for i in 0..24 {
            settled_shapes = run(base_time + 0.06 + f64::from(i) * 0.02, vec![]);
        }
        let beta_rest = text_pos(&settled_shapes, "Beta").unwrap();
        assert!(beta_rest.1 > 0.95, "settled menu is opaque, alpha {}", beta_rest.1);
        assert!(
            beta_rest.0.y > anchor.bottom() && beta_rest.0.y < anchor.bottom() + 60.0,
            "menu settles below its trigger: {:?} vs anchor {:?}",
            beta_rest.0,
            anchor
        );
        let area_rest = AreaState::load(&ctx, menu_layer.id).unwrap().rect();
        let to_global_rest = ctx
            .layer_transform_to_global(menu_layer)
            .unwrap_or(TSTransform::IDENTITY);
        let panel_rest = to_global_rest * area_rest;
        // Pivot edge is anchored: first frame's panel sits within the small rise offset of rest.
        assert!(
            (panel_first.min - panel_rest.min).length() < 12.0,
            "first open frame lands at its resting spot, delta {:?}",
            (panel_first.min - panel_rest.min).length()
        );
        let beta_early = text_pos(&early_open, "Beta").expect("Beta painted as opacity leaves 0");
        assert!(
            beta_early.1 > 0.05 && beta_early.1 < 0.95,
            "opacity fades in through intermediate values: first {first_alpha}, early {}",
            beta_early.1
        );
        assert!(
            (beta_early.0 - beta_rest.0).length() < 10.0,
            "arriving label stays near its resting position, delta {:?}",
            (beta_early.0 - beta_rest.0).length()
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
        let beta_closing = text_pos(&close_mid2, "Beta").expect("menu still paints mid-exit");
        assert!(
            beta_closing.1 > 0.05 && beta_closing.1 < 0.95,
            "exit fades opacity instead of popping off, alpha {}",
            beta_closing.1
        );
        assert!(
            !ctx.widget_hits_at(inside_pos)
                .close
                .iter()
                .any(|w| w.layer_id == menu_layer && w.sense.senses_click()),
            "closing menu rows take no pointer hits during exit"
        );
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
    fn pushed_menu_rows_hit_at_painted_positions_on_first_and_settled_frames() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        motion::set_enabled(&ctx, true);
        let palette = Palette::light();
        // Bottom-right trigger: provisional height (280) flips placement and the wide menu is
        // pushed left by `constrain_to_screen`, so provisional and final rects differ a lot.
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0));
        let anchor = Rect::from_min_size(Pos2::new(690.0, 420.0), Vec2::new(104.0, 32.0));
        let spec = MenuSpec::new(Id::unique("pushed-menu"), anchor, 220.0, RectAlign::BOTTOM_START).gap(5.0);
        let labels = ["One", "Two", "Three", "Four"];
        let row_ids: Vec<Id> = (0..4).map(|i| spec.id.with(("row", i))).collect();
        let menu_layer = LayerId::new(Order::Tooltip, spec.id.with("dropdown-layer"));

        let row_rects: Rc<RefCell<Vec<(Id, Rect)>>> = Rc::new(RefCell::new(Vec::new()));
        let clicked: Rc<RefCell<Vec<usize>>> = Rc::new(RefCell::new(Vec::new()));
        let saw_close = Rc::new(RefCell::new(false));
        let open_cell = std::cell::Cell::new(false);
        let mut time = 20.0_f64;

        let run = |time: f64, events: Vec<Event>| {
            row_rects.borrow_mut().clear();
            let mut out = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    predicted_dt: 1.0 / 60.0,
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let out = menu(ui, spec, open_cell.get(), palette, |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        for (i, label) in labels.iter().enumerate() {
                            let row = option_row(ui, row_ids[i], label, i == 0, true, None, palette);
                            row_rects.borrow_mut().push((row.id, row.rect));
                            if row.clicked() {
                                clicked.borrow_mut().push(i);
                            }
                        }
                    });
                    if out.close {
                        *saw_close.borrow_mut() = true;
                    }
                },
            );
            out.textures_delta.clear();
            std::mem::take(&mut out.shapes)
        };

        run(time, vec![]);
        time += 0.02;
        run(time, vec![]);
        open_cell.set(true);
        time += 0.02;
        let first_shapes = run(time, vec![]);

        let size_hint = Vec2::new(
            spec.width.max(80.0),
            spec.max_height.min(screen.height() - SCREEN_INSET * 2.0),
        );
        let initial_align = choose_align(spec.align, screen, &spec.anchor, size_hint, spec.gap);
        let provisional = initial_align.align_rect(&spec.anchor, size_hint, spec.gap);

        let check_hits = |frame_name: &str, shapes: &[egui::epaint::ClippedShape]| {
            let to_global = ctx
                .layer_transform_to_global(menu_layer)
                .unwrap_or(TSTransform::IDENTITY);
            let (panel_painted, _) = panel_surface(shapes);
            for (i, (row_id, local_rect)) in row_rects.borrow().iter().enumerate() {
                let painted_center = to_global * local_rect.center();
                assert!(
                    panel_painted.expand(2.0).contains(painted_center),
                    "{frame_name}: row {i} painted centre {painted_center:?} inside painted panel {panel_painted:?}"
                );
                let painted_row_rect = to_global * *local_rect;
                // Labels lie inside the row rect that also answers hits there.
                if let Some((label_pos, _)) = text_pos(shapes, labels[i]) {
                    assert!(
                        painted_row_rect.expand(1.0).contains(label_pos),
                        "{frame_name}: label {i} at {label_pos:?} lies inside painted row {painted_row_rect:?}"
                    );
                }
                // The old layout/hit rect was in provisional coordinates (local_rect).
                let provisional_center = local_rect.center();
                assert!(
                    (painted_center - provisional_center).length() > 80.0,
                    "{frame_name}: test setup must displace rows from provisional rect ({painted_center:?} vs {provisional_center:?})"
                );
                let hits = ctx.widget_hits_at(painted_center);
                assert_eq!(
                    hits.click.map(|w| w.id),
                    Some(*row_id),
                    "{frame_name}: row {i} answers at its painted centre {painted_center:?}"
                );
                assert!(
                    !ctx.widget_hits_at(provisional_center)
                        .contains_pointer
                        .iter()
                        .any(|w| w.id == *row_id),
                    "{frame_name}: row {i} does not answer at its stale provisional centre {provisional_center:?}"
                );
            }
        };

        check_hits("first open frame", &first_shapes);

        // Settle on the open clock.
        for _ in 0..24 {
            time += 0.02;
            run(time, vec![]);
        }
        let settled_shapes = run(time + 0.001, vec![]);
        // Advance `time` for subsequent clicks.
        time += 0.001;
        check_hits("settled", &settled_shapes);
        assert!(
            (ctx.layer_transform_to_global(menu_layer).unwrap().scaling - 1.0).abs() < 1e-5,
            "settled layer transform has unit scale"
        );
        // Sanity: provisional and painted panel origins genuinely differ.
        let to_global = ctx
            .layer_transform_to_global(menu_layer)
            .unwrap_or(TSTransform::IDENTITY);
        let local_panel = AreaState::load(&ctx, menu_layer.id).unwrap().rect();
        let painted_panel = to_global * local_panel;
        assert!(
            (painted_panel.min - provisional.min).length() > 80.0,
            "painted panel {painted_panel:?} differs from provisional {provisional:?}"
        );

        // A real click on row 2's painted centre picks row 2 and does not count as an outside press.
        let row2_local = row_rects.borrow()[2].1;
        let target = to_global * row2_local.center();
        run(time + 0.02, vec![Event::PointerMoved(target)]);
        run(time + 0.04, vec![mouse(target, true)]);
        run(time + 0.06, vec![mouse(target, false)]);
        assert_eq!(*clicked.borrow(), vec![2], "click at painted centre selects row 2");
        assert!(
            !*saw_close.borrow(),
            "clicking a displaced painted row is inside the menu, never an outside close"
        );
    }

    #[test]
    fn reopen_enter_uses_current_selection_after_pointer_and_escape_closes() {
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        motion::set_enabled(&ctx, false);
        let palette = Palette::light();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0));
        let anchor = Rect::from_min_size(Pos2::new(120.0, 80.0), Vec2::new(160.0, 34.0));
        let options = vec!["First".to_owned(), "Second".to_owned(), "Third".to_owned()];
        let base = Id::unique("test-dropdown-keyboard");
        let mut selected = options[0].clone();
        let mut time = 1.0_f64;

        let step =
            |time: &mut f64, selected: &str, events: Vec<Event>| -> (Vec<egui::epaint::ClippedShape>, Option<usize>) {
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
                            "test-dropdown-keyboard",
                            selected,
                            &options,
                            palette,
                            SelectStyle::Form,
                        );
                    },
                );
                out.textures_delta.clear();
                let shapes = std::mem::take(&mut out.shapes);
                *time += 0.02;
                (shapes, picked)
            };
        let open_via_trigger = |time: &mut f64, selected: &str| {
            step(time, selected, vec![Event::PointerMoved(anchor.center())]);
            step(time, selected, vec![mouse(anchor.center(), true)]);
            let (shapes, _) = step(time, selected, vec![mouse(anchor.center(), false)]);
            assert!(text_pos(&shapes, "Third").is_some(), "menu reopened");
        };

        step(&mut time, &selected, vec![]);
        open_via_trigger(&mut time, &selected);
        step(&mut time, &selected, vec![]);
        // Click option 1 ("Second") while "First" was selected.
        let (opened_shapes, _) = step(&mut time, &selected, vec![]);
        let second_pos = text_pos(&opened_shapes, "Second").unwrap().0;
        let target = Pos2::new(second_pos.x + 10.0, second_pos.y + 6.0);
        step(&mut time, &selected, vec![Event::PointerMoved(target)]);
        step(&mut time, &selected, vec![mouse(target, true)]);
        let (_, picked) = step(&mut time, &selected, vec![mouse(target, false)]);
        assert_eq!(picked, Some(1), "pointer click picks Second");
        selected = options[picked.unwrap()].clone();
        step(&mut time, &selected, vec![]);
        assert!(
            ctx.data(|d| d.get_temp::<usize>(base.with("highlight"))).is_none(),
            "highlight cache is cleared after pointer selection closes the menu"
        );

        // Reopen with selected = "Second" and press Enter without moving the highlight.
        open_via_trigger(&mut time, &selected);
        step(&mut time, &selected, vec![]);
        let (_, picked) = step(&mut time, &selected, vec![key_press(Key::Enter)]);
        assert_eq!(
            picked,
            Some(1),
            "Enter after reopening picks current selection (Second), not stale index 0"
        );
        step(&mut time, &selected, vec![]);

        // Escape close after moving the highlight must also reset highlight for the next open.
        open_via_trigger(&mut time, &selected);
        step(&mut time, &selected, vec![key_press(Key::ArrowDown)]);
        step(&mut time, &selected, vec![key_escape()]);
        step(&mut time, &selected, vec![]);
        assert!(
            ctx.data(|d| d.get_temp::<usize>(base.with("highlight"))).is_none(),
            "Escape close clears cached highlight"
        );
        open_via_trigger(&mut time, &selected);
        step(&mut time, &selected, vec![]);
        let (_, picked) = step(&mut time, &selected, vec![key_press(Key::Enter)]);
        assert_eq!(picked, Some(1), "Enter after Escape reopen still picks selected Second");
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
                        SelectStyle::Form,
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
                    SelectStyle::Form,
                );
            },
        );
        prime.textures_delta.clear();

        ctx.data_mut(|d| d.insert_temp(Id::unique(("dropdown-open", "test-multipass-dropdown")), true));
        // First open frame fades from 0; run past ENTER_SECONDS so the menu is settled open.
        let draw_open = |t: f64| {
            ctx.run_ui(
                egui::RawInput {
                    time: Some(t),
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
                        SelectStyle::Form,
                    );
                    motion::sweep_foreground(ui.ctx(), screen);
                },
            )
        };
        let mut opened = draw_open(1.1);
        for i in 1..12 {
            let t = 1.1 + f64::from(i) * 0.02;
            opened.textures_delta.clear();
            opened = draw_open(t);
        }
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
                time: Some(1.34),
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
                    SelectStyle::Form,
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
