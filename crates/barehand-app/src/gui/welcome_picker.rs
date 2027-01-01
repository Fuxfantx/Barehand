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
use egui::{Context, CursorIcon, FontId, Frame, Id, Key, Margin, Order, Pos2, Rect, ScrollArea, Sense, Stroke, Vec2};

const PANEL_WIDTH: f32 = 300.0;
const PANEL_PAD: f32 = 8.0;
const PANEL_STROKE: f32 = 1.0;
const ROW_HEIGHT: f32 = 50.0;
const LIST_MAX: f32 = 5.0 * ROW_HEIGHT;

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
    /// Consume the same background availability data as the menu. A slow network drive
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
        let same_projects = self.source.len() == projects.len()
            && self
                .source
                .iter()
                .zip(projects)
                .all(|(row, p)| row.path == p.path && row.name == labels.project_label(p));
        if same_projects && self.available.iter().copied().eq(projects.iter().map(available)) {
            return;
        }
        // An availability result can arrive between ArrowDown and Enter. Keep
        // selection attached to the project path, not to the old row number.
        let selected = self.visible.get(self.selected).copied();
        let add = !self.visible.is_empty() && selected.is_none();
        let project = match selected {
            Some(Item::Project(i)) => Some(self.source[i].path.as_str()),
            _ => None,
        };
        self.available.clear();
        self.available.extend(projects.iter().map(available));
        let replacement = (!same_projects).then(|| {
            projects
                .iter()
                .map(|p| Project {
                    path: p.path.clone(),
                    name: labels.project_label(p).to_owned(),
                })
                .collect::<Vec<_>>()
        });
        let source = replacement.as_ref().unwrap_or(&self.source);
        self.visible = visible_items(source, &self.available, &self.last_query);
        self.selected = if add {
            self.visible.len()
        } else {
            self.visible
                .iter()
                .position(|&item| item_is_current(item, project, source))
                .unwrap_or(0)
        };
        if let Some(replacement) = replacement {
            self.source = replacement;
        }
        self.catalogue_changed = true;
    }

    fn refresh_filter(&mut self, current: Option<&str>, opening: bool) -> bool {
        let projects = &self.source;
        let changed = std::mem::take(&mut self.catalogue_changed);
        if !opening && self.last_search == self.search {
            return changed;
        }
        self.last_search.clone_from(&self.search);
        let query = self.search.trim().to_lowercase();
        if !opening && self.last_query == query {
            return changed;
        }
        if !changed || self.last_query != query {
            self.visible = visible_items(projects, &self.available, &query);
            self.last_query = query;
        }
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
    let (step, action) = ctx.input_mut(|input| super::list_keys(input, false));
    if action == Some(Key::Escape) {
        return Outcome::Close;
    }
    let enter = action == Some(Key::Enter);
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
                    let search = widgets::picker_search(
                        ui,
                        &mut state.search,
                        search_id,
                        t(language, "Search projects", "搜索项目"),
                        palette,
                        0.0,
                    );
                    // Text input and Enter may arrive in the same frame. Confirm the freshly
                    // filtered result, never a project from the preceding keystroke.
                    let changed = search.changed() && state.refresh_filter(current, false);
                    let projects = &state.source;
                    let keyboard = step != 0 || refiltered || changed || enter;
                    // Add a project participates in the same keyboard navigation.
                    state.selected = super::stepped_selection(state.selected, state.visible.len() + 1, step);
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
                                // Leave air outside the plate without introducing dead hit zones.
                                let plate = row.shrink2(Vec2::new(0.0, 4.0));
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
                                let hint_font = FontId::new(10.5, fonts::regular());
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
                                // Reserve space below the path for descenders and underscores.
                                // The bands stay fixed as row contents and font fallback change.
                                let x = row.left() + 34.0;
                                let y = plate.center().y;
                                paint_galley_text_band_centered(ui.painter(), x, y - 9.0, name);
                                paint_galley_text_band_centered(ui.painter(), x, y + 8.0, hint);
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
    let fixed = (PANEL_PAD + PANEL_STROKE) * 2.0 + widgets::SEARCH_HEIGHT + 4.0 + 9.0 + 32.0;
    let wanted_list = (rows.max(1) as f32 * ROW_HEIGHT).min(LIST_MAX);
    let panel = crate::gui::dropdown::list_panel(
        screen,
        anchor,
        egui::RectAlign::BOTTOM,
        Vec2::new(PANEL_WIDTH, fixed + wanted_list),
        fixed + ROW_HEIGHT,
    );
    (panel, (panel.height() - fixed).max(1.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::Modifiers;

    #[test]
    fn late_availability_and_reordering_keep_the_selected_project_or_add_action() {
        let mut state = State::default();
        let mut projects = ["a", "b", "c"].map(|name| Project {
            name: name.into(),
            path: format!("C:/{name}"),
        });
        let labels = Default::default();
        state.update_catalogue(&projects, None, Language::English, &labels);
        state.refresh_filter(Some("C:/c"), true);
        assert_eq!(state.selected, 3);
        let missing = HashSet::from([projects[0].path.clone()]);
        state.update_catalogue(&projects, Some(&missing), Language::English, &labels);
        assert!(state.refresh_filter(None, false));
        assert_eq!(state.selected, 2);
        projects.reverse();
        state.update_catalogue(&projects, None, Language::English, &labels);
        state.refresh_filter(None, false);
        assert_eq!(state.selected, 1);
        state.selected = state.visible.len();
        state.update_catalogue(&projects, Some(&missing), Language::English, &labels);
        state.refresh_filter(None, false);
        assert_eq!(state.selected, state.visible.len());
    }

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
    fn project_text_keeps_margins_inside_the_selected_plate() {
        let project = Project {
            name: "Project_gy".into(),
            path: "C:/my_repo/目录".into(),
        };
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0, 2.25] {
            let ctx = Context::default();
            barehand_ui::install(&ctx, false);
            fonts::install(&ctx);
            motion::set_enabled(&ctx, false);
            ctx.set_pixels_per_point(scale);
            let mut state = State {
                just_opened: true,
                source: vec![project.clone()],
                available: vec![true],
                ..Default::default()
            };
            let mut icons = IconCache::new();
            let anchor = Rect::from_min_size(Pos2::new(180.0, 64.0), Vec2::new(150.0, 30.0));
            let current = Some(project.path.as_str());
            let mut draw = || {
                ctx.run_ui(egui::RawInput::default(), |_| {
                    let _ = show(&ctx, anchor, current, &mut state, &mut icons, Palette::light());
                })
            };
            draw().drop_without_applying_deltas();
            let frame = draw();
            let atlas = ctx.fonts(|f| f.image());
            let ink = |label: &str| {
                frame
                    .shapes
                    .iter()
                    .find_map(|s| match &s.shape {
                        egui::Shape::Text(t) if t.galley.text() == label => {
                            Some(crate::test_support::text_ink(t, &atlas, scale))
                        }
                        _ => None,
                    })
                    .unwrap()
            };
            let title = ink(&project.name);
            let path = ink(&project.path);
            let plate = frame
                .shapes
                .iter()
                .find_map(|s| match &s.shape {
                    egui::Shape::Rect(r)
                        if r.fill == Palette::light().hover && r.rect.contains(title.center() / scale) =>
                    {
                        Some(r.rect)
                    }
                    _ => None,
                })
                .unwrap();
            let top = title.top() - plate.top() * scale;
            let gap = path.top() - title.bottom();
            let bottom = plate.bottom() * scale - path.bottom();
            assert!(
                top.min(bottom) >= 5.0 * scale - 0.5 && gap >= 3.0 * scale - 0.5,
                "{scale}x: {top}, {gap}, {bottom}"
            );
            frame.drop_without_applying_deltas();
        }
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
