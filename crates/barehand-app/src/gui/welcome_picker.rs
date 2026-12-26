//! The welcome page's project picker: a searchable list of configured folders, "Conversation",
//! and "Add a project…".

use std::collections::HashSet;

use crate::gui::i18n::t;
use barehand_core::config::{Language, Project};
use barehand_ui::fonts;
use barehand_ui::icons::IconCache;
use barehand_ui::theme::Palette;
use barehand_ui::widgets::{line, paint_galley_text_band_centered, truncated_line};
use barehand_ui::{motion, theme};
use egui::{
    Color32, Context, CursorIcon, FontId, Frame, Id, Key, Margin, Modifiers, Order, Pos2, Rect, ScrollArea, Sense,
    Stroke, TextEdit, Vec2,
};

const PANEL_WIDTH: f32 = 300.0;
const PANEL_PAD: f32 = 8.0;
const ROW_HEIGHT: f32 = 42.0;
const LIST_MAX: f32 = 220.0;

/// Picker-local state, reset each time the welcome chip opens it.
#[derive(Clone, Debug, Default)]
pub struct State {
    pub search: String,
    pub focus: bool,
    pub just_opened: bool,
    pub selected: usize,
    /// The raw search text the visible list was filtered for. Comparing raw text avoids
    /// allocating a lowercased query on every hover/pointer frame.
    last_search: String,
    last_query: String,
    source: Vec<Project>,
    available: Vec<bool>,
    catalogue_changed: bool,
    language: Language,
    visible: Vec<Item>,
}

impl State {
    /// Consume the same background availability data as the sidebar. A slow network drive
    /// must not hold up opening the picker. Until checked, a project remains selectable.
    pub(super) fn update_catalogue(
        &mut self,
        projects: &[Project],
        missing: Option<&HashSet<String>>,
        language: Language,
    ) {
        self.language = language;
        let available = |project: &Project| missing.is_none_or(|paths| !paths.contains(&project.path));
        if self.source == projects && self.available.iter().copied().eq(projects.iter().map(available)) {
            return;
        }
        projects.clone_into(&mut self.source);
        self.available.clear();
        self.available.extend(projects.iter().map(available));
        self.catalogue_changed = true;
    }
}

#[derive(Clone, Debug)]
pub enum Choice {
    Conversation,
    Project(String),
    AddProject,
}

pub enum Outcome {
    None,
    Close,
    Pick(Choice),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Item {
    Conversation,
    Project(usize),
}

/// Paint the picker anchored to the welcome project chip and return what should happen next.
pub fn show(
    ctx: &Context,
    anchor: Rect,
    projects: &[Project],
    current: Option<&str>,
    state: &mut State,
    icons: &mut IconCache,
    palette: Palette,
) -> Outcome {
    let first_frame = state.just_opened;
    state.just_opened = false;
    let source_changed = std::mem::take(&mut state.catalogue_changed) || first_frame;
    let language = state.language;
    if source_changed || state.last_search != state.search {
        let query = state.search.trim().to_lowercase();
        if source_changed || state.last_query != query {
            state.visible = visible_items(projects, &state.available, &query);
            state.selected = if first_frame {
                state
                    .visible
                    .iter()
                    .position(|item| item_is_current(*item, current, projects))
                    .unwrap_or(0)
            } else {
                0
            };
        }
        state.last_query = query;
        state.last_search.clone_from(&state.search);
    }
    let visible = &state.visible;
    let count = visible.len() + 1; // Add a project participates in the same keyboard navigation.
    state.selected = state.selected.min(count - 1);
    if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
        return Outcome::Close;
    }
    let up = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::ArrowUp));
    let down = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::ArrowDown));
    let enter = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter));
    if down {
        state.selected = (state.selected + 1) % count;
    }
    if up {
        state.selected = (state.selected + count - 1) % count;
    }
    if enter {
        return Outcome::Pick(
            visible
                .get(state.selected)
                .map_or(Choice::AddProject, |item| choice_for(*item, projects)),
        );
    }
    let keyboard = up || down || first_frame;
    let pointer_moved = ctx.input(|input| input.pointer.delta() != Vec2::ZERO);
    let screen = ctx.input(|input| input.viewport_rect());
    let (panel, list_height) = picker_geometry(screen, anchor, visible.len());
    let mut picked = None;
    let mut add_clicked = false;
    let area = egui::Area::new(Id::unique("welcome-project-picker"))
        .order(Order::Foreground)
        .fade_in(false)
        .fixed_pos(panel.min)
        .show(ctx, |ui| {
            ui.multiply_opacity(motion::appear(ctx, Id::unique("welcome-project-enter")));
            Frame::new()
                .fill(palette.raised)
                .stroke(Stroke::new(1.0, palette.hair))
                .corner_radius(12.0)
                .inner_margin(Margin::same(PANEL_PAD as i8))
                .shadow(theme::popup_shadow(palette.dark))
                .show(ui, |ui| {
                    ui.set_width((panel.width() - PANEL_PAD * 2.0).max(1.0));
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let search_id = ui.make_persistent_id("welcome-project-search");
                    if state.focus {
                        ui.memory_mut(|memory| memory.request_focus(search_id));
                        state.focus = false;
                    }
                    let _search = ui.add_sized(
                        [ui.available_width(), 36.0],
                        TextEdit::singleline(&mut state.search)
                            .id(search_id)
                            .hint_text(t(language, "Search projects", "搜索项目"))
                            .font(FontId::new(13.0, fonts::regular()))
                            .text_color(palette.ink)
                            .frame(
                                Frame::new()
                                    .fill(palette.fill)
                                    .corner_radius(theme::CONTROL_RADIUS)
                                    .inner_margin(Margin::symmetric(10, 0)),
                            )
                            .align(egui::Align2::LEFT_CENTER)
                            .min_size(Vec2::new(0.0, 36.0))
                            .desired_width(f32::INFINITY),
                    );
                    ui.add_space(4.0);
                    ScrollArea::vertical()
                        .id_salt("welcome-project-list")
                        .max_height(list_height)
                        .auto_shrink([false, true])
                        .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
                        .show(ui, |ui| {
                            if visible.is_empty() {
                                let (row, _) =
                                    ui.allocate_exact_size(Vec2::new(ui.available_width(), ROW_HEIGHT), Sense::hover());
                                let text = line(
                                    ui.ctx(),
                                    t(language, "No project matches", "没有匹配的项目"),
                                    FontId::new(13.0, fonts::regular()),
                                    palette.muted,
                                );
                                ui.painter().galley(
                                    barehand_ui::widgets::text_band_centered_top(
                                        &text,
                                        row.left() + 12.0,
                                        row.center().y,
                                    ),
                                    text,
                                    Color32::PLACEHOLDER,
                                );
                            }
                            for (index, item) in visible.iter().enumerate() {
                                let (row, response) =
                                    ui.allocate_exact_size(Vec2::new(ui.available_width(), ROW_HEIGHT), Sense::click());
                                if !keyboard && pointer_moved && response.hovered() {
                                    state.selected = index;
                                }
                                if keyboard && state.selected == index {
                                    response.scroll_to_me(Some(egui::Align::Center));
                                }
                                let emphasis = motion::row_hover(ui.ctx(), response.id, state.selected == index);
                                ui.painter().rect_filled(
                                    row,
                                    theme::control_radius(32.0),
                                    palette.hover.gamma_multiply(emphasis),
                                );
                                let (name, hint) = match item {
                                    Item::Conversation => (
                                        t(language, "Conversation", "对话"),
                                        t(language, "Its own folder", "独立工作文件夹"),
                                    ),
                                    Item::Project(index) => {
                                        let project = &projects[*index];
                                        (project.name.as_str(), project.path.as_str())
                                    }
                                };
                                let is_current = item_is_current(*item, current, projects);
                                let reserved = if is_current { 22.0 } else { 0.0 };
                                let words_width = (row.width() - 34.0 - reserved - 8.0).max(20.0);
                                let name_font = FontId::new(
                                    13.0,
                                    if is_current {
                                        fonts::named(fonts::SEMIBOLD)
                                    } else {
                                        fonts::regular()
                                    },
                                );
                                let name = truncated_line(ui.ctx(), name, name_font, palette.ink, words_width);
                                let hint_font = FontId::new(11.5, fonts::regular());
                                let hint = truncated_line(ui.ctx(), hint, hint_font, palette.faint, words_width);
                                icons.paint(
                                    ui.ctx(),
                                    ui.painter(),
                                    "folder",
                                    Rect::from_center_size(
                                        Pos2::new(row.left() + 18.0, row.center().y),
                                        Vec2::splat(16.0),
                                    ),
                                    palette.muted,
                                );
                                paint_galley_text_band_centered(
                                    ui.painter(),
                                    row.left() + 34.0,
                                    row.center().y - 8.0,
                                    name,
                                );
                                paint_galley_text_band_centered(
                                    ui.painter(),
                                    row.left() + 34.0,
                                    row.center().y + 8.0,
                                    hint,
                                );
                                if is_current {
                                    icons.paint(
                                        ui.ctx(),
                                        ui.painter(),
                                        "check",
                                        Rect::from_center_size(
                                            Pos2::new(row.right() - 15.0, row.center().y),
                                            Vec2::splat(14.0),
                                        ),
                                        palette.ok,
                                    );
                                }
                                if response.clicked() {
                                    picked = Some(*item);
                                }
                                response.on_hover_cursor(CursorIcon::PointingHand);
                            }
                        });
                    ui.add_space(4.0);
                    let (separator, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
                    ui.painter().rect_filled(separator, 0.0, palette.hair);
                    ui.add_space(4.0);
                    let (row, response) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 32.0), Sense::click());
                    if !keyboard && pointer_moved && response.hovered() {
                        state.selected = visible.len();
                    }
                    let emphasis = motion::row_hover(ui.ctx(), response.id, state.selected == visible.len());
                    ui.painter().rect_filled(
                        row,
                        theme::control_radius(row.height()),
                        palette.hover.gamma_multiply(emphasis),
                    );
                    icons.paint(
                        ui.ctx(),
                        ui.painter(),
                        "plus",
                        Rect::from_center_size(Pos2::new(row.left() + 15.0, row.center().y), Vec2::splat(14.0)),
                        palette.muted,
                    );
                    let add = line(
                        ui.ctx(),
                        t(language, "Add a project…", "添加项目…"),
                        FontId::new(13.0, fonts::regular()),
                        palette.ink,
                    );
                    paint_galley_text_band_centered(ui.painter(), row.left() + 28.0, row.center().y, add);
                    if response.clicked() {
                        add_clicked = true;
                    }
                    response.on_hover_cursor(CursorIcon::PointingHand);
                });
            motion::Entrance::swift(Id::unique("welcome-project-enter")).settle_layer(
                ctx,
                ui.layer_id(),
                Vec2::new(0.0, motion::RISE_FROM),
            );
        });

    if add_clicked {
        return Outcome::Pick(Choice::AddProject);
    }
    if let Some(item) = picked {
        return Outcome::Pick(choice_for(item, projects));
    }
    if !first_frame
        && ctx.input(|input| input.pointer.any_click())
        && ctx
            .pointer_interact_pos()
            .is_some_and(|position| !area.response.rect.contains(position))
    {
        return Outcome::Close;
    }
    Outcome::None
}

fn item_is_current(item: Item, current: Option<&str>, projects: &[Project]) -> bool {
    match item {
        Item::Conversation => current.is_none(),
        Item::Project(index) => current == Some(projects[index].name.as_str()),
    }
}

fn visible_items(projects: &[Project], available: &[bool], query: &str) -> Vec<Item> {
    let mut visible = Vec::new();
    if query.is_empty() || "conversation".contains(query) || "对话".contains(query) {
        visible.push(Item::Conversation);
    }
    for (index, project) in projects.iter().enumerate() {
        if !available.get(index).copied().unwrap_or(false) {
            continue;
        }
        if !query.is_empty()
            && !project.name.to_lowercase().contains(query)
            && !project.path.to_lowercase().contains(query)
        {
            continue;
        }
        visible.push(Item::Project(index));
    }
    visible
}

fn choice_for(item: Item, projects: &[Project]) -> Choice {
    match item {
        Item::Conversation => Choice::Conversation,
        Item::Project(index) => Choice::Project(projects[index].name.clone()),
    }
}

fn picker_geometry(screen: Rect, anchor: Rect, rows: usize) -> (Rect, f32) {
    let bounds = screen.shrink(8.0);
    let width = PANEL_WIDTH.min(bounds.width().max(1.0));
    let fixed = PANEL_PAD * 2.0 + 36.0 + 4.0 + 9.0 + 32.0;
    let wanted_list = (rows.max(1) as f32 * ROW_HEIGHT).min(LIST_MAX);
    let below = (bounds.bottom() - anchor.bottom() - 6.0).max(0.0);
    let above = (anchor.top() - bounds.top() - 6.0).max(0.0);
    let use_below = below >= fixed + wanted_list || below >= above;
    let room = if use_below { below } else { above };
    let height = (fixed + wanted_list)
        .min(room.max(fixed + ROW_HEIGHT))
        .min(bounds.height());
    let top = if use_below {
        anchor.bottom() + 6.0
    } else {
        anchor.top() - 6.0 - height
    }
    .clamp(bounds.top(), (bounds.bottom() - height).max(bounds.top()));
    let left = (anchor.center().x - width * 0.5).clamp(bounds.left(), (bounds.right() - width).max(bounds.left()));
    (
        Rect::from_min_size(Pos2::new(left, top), Vec2::new(width, height)),
        (height - fixed).max(1.0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_can_reach_add_and_stationary_pointer_does_not_steal_selection() {
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        motion::set_enabled(&ctx, false);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 600.0));
        let anchor = Rect::from_min_size(Pos2::new(120.0, 130.0), Vec2::new(150.0, 30.0));
        let mut state = State {
            just_opened: true,
            ..Default::default()
        };
        let mut icons = IconCache::new();
        let mut frame = |time, events| {
            let mut outcome = Outcome::None;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |_| {
                    outcome = show(&ctx, anchor, &[], None, &mut state, &mut icons, Palette::light());
                },
            );
            let conversation = output.shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.job.text == "Conversation" => Some(text.pos),
                _ => None,
            });
            output.textures_delta.clear();
            (outcome, conversation, state.selected)
        };
        frame(0.0, Vec::new());
        let position = frame(0.02, Vec::new()).1.unwrap() + Vec2::new(8.0, 5.0);
        frame(0.04, vec![egui::Event::PointerMoved(position)]);
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        assert_eq!(frame(0.06, vec![key(Key::ArrowDown)]).2, 1);
        assert_eq!(frame(0.08, Vec::new()).2, 1);
        assert!(matches!(
            frame(0.10, vec![key(Key::Enter)]).0,
            Outcome::Pick(Choice::AddProject)
        ));
    }

    #[test]
    fn popup_geometry_fits_narrow_and_offset_viewports_with_a_scroll_budget() {
        for size in [
            Vec2::new(240.0, 320.0),
            Vec2::new(420.0, 340.0),
            Vec2::new(1120.0, 830.0),
        ] {
            let screen = Rect::from_min_size(Pos2::new(100.0, 80.0), size);
            for center in [
                screen.center(),
                screen.left_top() + Vec2::splat(20.0),
                screen.right_bottom() - Vec2::splat(20.0),
            ] {
                let (panel, list) = picker_geometry(screen, Rect::from_center_size(center, Vec2::new(80.0, 30.0)), 100);
                assert!(screen.shrink(7.0).contains_rect(panel), "{screen:?} / {panel:?}");
                assert!(list > 0.0 && list <= LIST_MAX);
                assert!(panel.width() <= PANEL_WIDTH);
            }
        }
    }

    #[test]
    fn filtering_keeps_conversation_and_existing_projects() {
        let root = std::env::temp_dir().join(format!(
            "barehand-welcome-picker-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let alpha = root.join("Alpha");
        let beta = root.join("Beta");
        std::fs::create_dir_all(&alpha).unwrap();
        std::fs::create_dir_all(&beta).unwrap();
        let projects = vec![
            Project {
                name: "Alpha".to_owned(),
                path: alpha.to_string_lossy().into_owned(),
            },
            Project {
                name: "Beta".to_owned(),
                path: beta.to_string_lossy().into_owned(),
            },
            Project {
                name: "Gone".to_owned(),
                path: root.join("Gone").to_string_lossy().into_owned(),
            },
        ];
        assert_eq!(
            visible_items(&projects, &[true, true, false], ""),
            vec![Item::Conversation, Item::Project(0), Item::Project(1)]
        );
        assert_eq!(
            visible_items(&projects, &[true, true, false], "alp"),
            vec![Item::Project(0)]
        );
        assert_eq!(
            visible_items(&projects, &[true, true, false], "conversation"),
            vec![Item::Conversation]
        );
        assert_eq!(
            visible_items(&projects, &[true, true, false], "nowhere"),
            Vec::<Item>::new()
        );
        assert!(item_is_current(Item::Conversation, None, &projects));
        assert!(item_is_current(Item::Project(1), Some("Beta"), &projects));
        assert!(!item_is_current(Item::Project(0), Some("Beta"), &projects));

        // The raw search text is what drives the cache: trim/case folding may change, and
        // repeated frames with an unchanged box must keep the same visible list and selection.
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        motion::set_enabled(&ctx, false);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 600.0));
        let anchor = Rect::from_min_size(Pos2::new(120.0, 130.0), Vec2::new(150.0, 30.0));
        let mut state = State {
            just_opened: true,
            search: " ALP ".to_owned(),
            ..Default::default()
        };
        let mut icons = IconCache::new();
        let mut frame = |state: &mut State| {
            state.update_catalogue(
                &projects,
                Some(&HashSet::from([projects[2].path.clone()])),
                Language::English,
            );
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |_| {
                    let _ = show(&ctx, anchor, &projects, None, state, &mut icons, Palette::light());
                },
            );
            output.textures_delta.clear();
        };
        frame(&mut state);
        assert_eq!(state.last_search, " ALP ");
        assert_eq!(state.visible, vec![Item::Project(0)]);
        assert_eq!(state.selected, 0);
        frame(&mut state);
        assert_eq!(state.visible, vec![Item::Project(0)]);
        state.search = "BETA".to_owned();
        frame(&mut state);
        assert_eq!(state.last_search, "BETA");
        assert_eq!(state.visible, vec![Item::Project(1)]);
        assert_eq!(state.selected, 0);
        state.update_catalogue(
            &projects,
            Some(&HashSet::from([projects[1].path.clone()])),
            Language::Chinese,
        );
        assert_eq!(state.available, [true, false, true]);
        assert!(state.catalogue_changed);
        let _ = std::fs::remove_dir_all(root);
    }
}
