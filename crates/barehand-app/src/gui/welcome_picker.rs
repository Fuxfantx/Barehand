//! The welcome page's project picker: a searchable list of configured folders, "Conversation",
//! and "Add a project…".

use std::collections::HashSet;

use crate::gui::i18n::t;
use barehand_core::config::{Language, Project};
use barehand_ui::fonts;
use barehand_ui::icons::IconCache;
use barehand_ui::theme::Palette;
use barehand_ui::widgets::{self, paint_galley_text_band_centered, truncated_line};
use barehand_ui::{motion, theme};
use egui::{
    Context, CursorIcon, FontId, Frame, Id, Key, Margin, Modifiers, Order, Pos2, Rect, ScrollArea, Sense, Stroke,
    TextEdit, Vec2,
};

const PANEL_WIDTH: f32 = 300.0;
const PANEL_PAD: f32 = 8.0;
const PANEL_STROKE: f32 = 1.0;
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
        labels: &crate::ui_state::UiState,
    ) {
        self.language = language;
        let available = |project: &Project| missing.is_none_or(|paths| !paths.contains(&project.path));
        if self.source.len() == projects.len()
            && self
                .source
                .iter()
                .zip(projects)
                .all(|(row, p)| row.path == p.path && row.name == labels.project_label(p))
            && self.available.iter().copied().eq(projects.iter().map(available))
        {
            return;
        }
        self.source = projects
            .iter()
            .map(|p| Project {
                path: p.path.clone(),
                name: labels.project_label(p).to_owned(),
            })
            .collect();
        self.available.clear();
        self.available.extend(projects.iter().map(available));
        self.catalogue_changed = true;
    }

    fn refresh_filter(&mut self, current: Option<&str>, opening: bool) -> bool {
        let projects = &self.source;
        let changed = std::mem::take(&mut self.catalogue_changed) || opening;
        if !changed && self.last_search == self.search {
            return false;
        }
        self.last_search.clone_from(&self.search);
        let query = self.search.trim().to_lowercase();
        if !changed && self.last_query == query {
            return false;
        }
        self.visible = visible_items(projects, &self.available, &query);
        self.last_query = query;
        self.selected = if opening {
            self.visible
                .iter()
                .position(|item| item_is_current(*item, current, projects))
                .unwrap_or(0)
        } else {
            0
        };
        true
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
    current: Option<&str>,
    state: &mut State,
    icons: &mut IconCache,
    palette: Palette,
) -> Outcome {
    let first_frame = state.just_opened;
    state.just_opened = false;
    let language = state.language;
    let refiltered = state.refresh_filter(current, first_frame);
    let count = state.visible.len() + 1; // Add a project participates in the same keyboard navigation.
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
    let pointer_moved = ctx.input(|input| input.pointer.delta() != Vec2::ZERO);
    let (panel, list_height) = picker_geometry(ctx.content_rect(), anchor, state.visible.len());
    let mut picked = None;
    let mut add_clicked = false;
    let area = egui::Area::new(Id::unique("welcome-project-picker"))
        .order(Order::Foreground)
        .fade_in(false)
        .fixed_pos(panel.min)
        .default_size(panel.size())
        .constrain(false)
        .show(ctx, |ui| {
            ui.multiply_opacity(motion::appear(ctx, Id::unique("welcome-project-enter")));
            ui.set_width(panel.width());
            ui.set_max_height(panel.height());
            Frame::new()
                .fill(palette.raised)
                .stroke(Stroke::new(PANEL_STROKE, palette.hair))
                .corner_radius(theme::MENU_RADIUS)
                .inner_margin(Margin::same(PANEL_PAD as i8))
                .shadow(theme::popup_shadow(palette.dark))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let search_id = ui.make_persistent_id("welcome-project-search");
                    // Area's first sizing pass is invisible and cannot retain text focus.
                    if state.focus && !ui.is_sizing_pass() {
                        ui.memory_mut(|memory| memory.request_focus(search_id));
                        state.focus = false;
                    }
                    let search = ui.add_sized(
                        [ui.available_width(), 36.0],
                        TextEdit::singleline(&mut state.search)
                            .id(search_id)
                            .hint_text(t(language, "Search projects", "搜索项目"))
                            .font(FontId::new(13.0, fonts::regular()))
                            .text_color(palette.ink)
                            .frame(
                                Frame::new()
                                    .fill(palette.fill)
                                    .corner_radius(theme::INPUT_RADIUS)
                                    .inner_margin(Margin::symmetric(10, 0)),
                            )
                            .align(egui::Align2::LEFT_CENTER)
                            .min_size(Vec2::new(0.0, 36.0))
                            .desired_width(f32::INFINITY),
                    );
                    // Text input and Enter may arrive in the same frame. Confirm the freshly
                    // filtered result, never a project from the preceding keystroke.
                    let changed = search.changed() && state.refresh_filter(current, false);
                    let projects = &state.source;
                    let keyboard = up || down || refiltered || changed || enter;
                    let visible = &state.visible;
                    ui.add_space(4.0);
                    ScrollArea::vertical()
                        .id_salt("welcome-project-list")
                        .max_height(list_height)
                        .min_scrolled_height(0.0)
                        .auto_shrink([false, true])
                        .scroll_bar_visibility(widgets::scroll_bar_visibility(ui.ctx()))
                        .show_rows(ui, ROW_HEIGHT, visible.len().max(1), |ui, rows| {
                            if visible.is_empty() {
                                let (row, _) =
                                    ui.allocate_exact_size(Vec2::new(ui.available_width(), ROW_HEIGHT), Sense::hover());
                                widgets::paint_weighted_label(
                                    ui.painter(),
                                    row.shrink2(Vec2::new(12.0, 0.0)),
                                    t(language, "No project matches", "没有匹配的项目"),
                                    13.0,
                                    egui::Align::Min,
                                    palette.muted,
                                    0.0,
                                );
                                return;
                            }
                            if keyboard && state.selected < visible.len() {
                                widgets::reveal_virtual_row(ui, rows.start, state.selected, ROW_HEIGHT);
                            }
                            for index in rows {
                                let item = &visible[index];
                                let (row, response) =
                                    ui.allocate_exact_size(Vec2::new(ui.available_width(), ROW_HEIGHT), Sense::click());
                                if !keyboard && pointer_moved && response.hovered() {
                                    state.selected = index;
                                }
                                let emphasis = motion::row_hover(ui.ctx(), response.id, state.selected == index);
                                // The plate sits 3 px inside the item rect, so it takes the
                                // nested radius rather than a 7 px icon radius.
                                let plate = row.shrink2(Vec2::new(0.0, 3.0));
                                ui.painter().rect_filled(
                                    plate,
                                    theme::control_radius(plate.height()),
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
                                let words_width = (row.width() - 34.0 - reserved - 8.0).max(0.0);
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
                                // Name (13 px, 17.5 box) and hint (11.5 px, 15.4 box) are one stacked
                                // block centred on the row: half their sum plus 2 px of gap puts the
                                // axes at -8.25 and +9.65, instead of overlapping at -8/+8.
                                let name_axis = row.center().y - 8.25;
                                let hint_axis = row.center().y + 9.65;
                                paint_galley_text_band_centered(ui.painter(), row.left() + 34.0, name_axis, name);
                                paint_galley_text_band_centered(ui.painter(), row.left() + 34.0, hint_axis, hint);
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
                    // The add row shares the item rows' columns: icon centre 18, text 34.
                    icons.paint(
                        ui.ctx(),
                        ui.painter(),
                        "plus",
                        Rect::from_center_size(Pos2::new(row.left() + 18.0, row.center().y), Vec2::splat(16.0)),
                        palette.muted,
                    );
                    widgets::paint_weighted_label(
                        ui.painter(),
                        Rect::from_min_max(row.min + Vec2::new(34.0, 0.0), row.max - Vec2::new(8.0, 0.0)),
                        t(language, "Add a project…", "添加项目…"),
                        13.0,
                        egui::Align::Min,
                        palette.ink,
                        0.0,
                    );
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

    if enter {
        return Outcome::Pick(
            state
                .visible
                .get(state.selected)
                .map_or(Choice::AddProject, |item| choice_for(*item, &state.source)),
        );
    }
    if add_clicked {
        return Outcome::Pick(Choice::AddProject);
    }
    if let Some(item) = picked {
        return Outcome::Pick(choice_for(item, &state.source));
    }
    if crate::gui::dropdown::clicked_outside(ctx, area.response.id, anchor, area.response.rect, !first_frame) {
        return Outcome::Close;
    }
    Outcome::None
}

fn item_is_current(item: Item, current: Option<&str>, projects: &[Project]) -> bool {
    match item {
        Item::Conversation => current.is_none(),
        Item::Project(index) => current == Some(projects[index].path.as_str()),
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
            && !crate::gui::search::contains_lower(&project.name, query)
            && !crate::gui::search::contains_lower(&project.path, query)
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
        Item::Project(index) => Choice::Project(projects[index].path.clone()),
    }
}

fn picker_geometry(screen: Rect, anchor: Rect, rows: usize) -> (Rect, f32) {
    let bounds = screen.shrink(8.0);
    let width = PANEL_WIDTH.min(bounds.width().max(1.0));
    let fixed = (PANEL_PAD + PANEL_STROKE) * 2.0 + 36.0 + 4.0 + 9.0 + 32.0;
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
                    outcome = show(&ctx, anchor, None, &mut state, &mut icons, Palette::light());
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
    fn project_picker_virtualizes_rows_and_confirms_the_same_frame_query() {
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        motion::set_enabled(&ctx, false);
        let projects: Vec<_> = (0..1000)
            .map(|i| Project {
                name: format!("Project {i}"),
                path: format!("C:/Projects/长路径/{i}"),
            })
            .collect();
        let mut state = State {
            just_opened: true,
            focus: true,
            ..Default::default()
        };
        state.update_catalogue(&projects, None, Language::English, &Default::default());
        let mut icons = IconCache::new();
        let screen = Rect::from_min_size(Pos2::new(54.0, 28.0), Vec2::new(190.0, 210.0));
        let anchor = Rect::from_center_size(screen.center(), Vec2::new(100.0, 30.0));
        let mut frame = |events| {
            let mut result = Outcome::None;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |_| {
                    result = show(
                        &ctx,
                        anchor,
                        Some(&projects[800].path),
                        &mut state,
                        &mut icons,
                        Palette::light(),
                    )
                },
            );
            output.textures_delta.clear();
            let mut visible = Vec::new();
            for s in &output.shapes {
                if let egui::Shape::Text(text) = &s.shape
                    && text.galley.text().starts_with("Project ")
                {
                    visible.push(text.galley.text());
                }
            }
            assert!(visible.len() <= 3, "painted {} rows", visible.len());
            (result, visible.contains(&"Project 800"))
        };
        frame(vec![]);
        frame(vec![]);
        assert!(frame(vec![]).1);
        let enter = egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        let result = frame(vec![egui::Event::Text("Project 912".into()), enter]).0;
        assert_eq!(state.search, "Project 912", "focus: {:?}", ctx.memory(|m| m.focused()));
        assert_eq!(state.visible, vec![Item::Project(912)]);
        assert!(matches!(result, Outcome::Pick(Choice::Project(path)) if path == projects[912].path));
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
        // The background catalogue owns availability. Filtering must not query the filesystem.
        let projects = ["Alpha", "Beta", "Gone"].map(|name| Project {
            name: name.into(),
            path: format!("C:/Projects/{name}"),
        });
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
        assert!(item_is_current(Item::Project(1), Some(&projects[1].path), &projects));
        assert!(!item_is_current(Item::Project(0), Some(&projects[1].path), &projects));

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
                &Default::default(),
            );
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |_| {
                    let _ = show(&ctx, anchor, None, state, &mut icons, Palette::light());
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
            &Default::default(),
        );
        assert_eq!(state.available, [true, false, true]);
        assert!(state.catalogue_changed);
    }
}
