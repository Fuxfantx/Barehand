//! The composer's model menu: search, the connected catalogue, and the model's reasoning effort.
//! It opens above the chip and returns at most one choice to the window.

use std::collections::BTreeMap;

use crate::gui::i18n::t;
use barehand_core::config::Language;
use barehand_ui::fonts;
use barehand_ui::icons::{GlyphStyle, IconCache};
use barehand_ui::theme::Palette;
use barehand_ui::widgets::{SegFit, SegMetrics, SegOption, layout_text, line, paint_segmented, truncated_line};
use barehand_ui::widgets::{paint_label, paint_weighted_label};
use barehand_ui::{motion, theme, widgets};
use egui::{Color32, CursorIcon, FontId, Id, Key, Pos2, Rect, ScrollArea, Sense, Ui, Vec2};

/// One connected model the picker can offer.
#[derive(Clone, Debug)]
pub struct PickerModel {
    /// Connection/service id, used in the reference.
    pub provider: String,
    /// Model id within that connection.
    pub model_id: String,
    /// Human-facing name; empty for a raw model id.
    pub label: String,
    /// Connection name shown at the right of the row.
    pub service_name: String,
    pub service_id: &'static str,
    /// Effort levels this model lists, empty when its provider decides.
    pub efforts: Vec<String>,
}

impl PickerModel {
    fn local(&self) -> bool {
        #[cfg(feature = "fiatlux")]
        {
            self.provider == super::local_models::LOCAL
        }
        #[cfg(not(feature = "fiatlux"))]
        {
            false
        }
    }

    /// The human-facing name, or the raw id when the catalogue has no label.
    pub fn display_name(&self) -> &str {
        if self.label.trim().is_empty() {
            &self.model_id
        } else {
            &self.label
        }
    }
}

/// The brand mark a model's own name suggests, before falling back to its connection's mark.
pub(super) fn model_mark(model_id: &str, label: &str) -> Option<&'static str> {
    const MARKS: &[(&str, &str)] = &[
        ("claude", "claude"),
        ("anthropic", "claude"),
        ("opus", "claude"),
        ("sonnet", "claude"),
        ("haiku", "claude"),
        ("gpt", "openai"),
        ("chatgpt", "openai"),
        ("openai", "openai"),
        ("o1", "openai"),
        ("o3", "openai"),
        ("o4", "openai"),
        ("gemini", "gemini"),
        ("gemma", "gemini"),
        ("deepseek", "deepseek"),
        ("qwen", "qwen"),
        ("qwq", "qwen"),
        ("kimi", "moonshot"),
        ("moonshot", "moonshot"),
        ("glm", "zhipu"),
        ("chatglm", "zhipu"),
        ("zhipu", "zhipu"),
        ("minimax", "minimax"),
        ("grok", "xai"),
        ("mistral", "mistral"),
        ("mixtral", "mistral"),
        ("codestral", "mistral"),
    ];
    // Preserve catalogue priority even for a vendor-prefixed model. Split the text just once.
    let mut best = MARKS.len();
    for word in [model_id, label]
        .into_iter()
        .flat_map(|name| name.split(|ch: char| !ch.is_ascii_alphanumeric()))
        .filter(|s| !s.is_empty())
    {
        if let Some(index) = MARKS[..best]
            .iter()
            .position(|(needle, _)| mark_word_matches(word, needle))
        {
            best = index;
            if best == 0 {
                break;
            }
        }
    }
    MARKS.get(best).map(|(_, mark)| *mark)
}

/// Only match a whole ASCII word or a known versioned form, not an arbitrary prefix.
fn mark_word_matches(word: &str, needle: &str) -> bool {
    word.eq_ignore_ascii_case(needle)
        || (needle == "gpt" && word.eq_ignore_ascii_case("gpt4o"))
        || (needle.len() >= 3
            && word.len() >= needle.len()
            && word[..needle.len()].eq_ignore_ascii_case(needle)
            && word.as_bytes()[needle.len()..].iter().all(u8::is_ascii_digit))
}

/// Side inset of the picker's text: the search field, the list rows, the group headings, the
/// "Reasoning effort" label and its control all share this one.
const PICKER_INSET: f32 = 10.0;
const HEADINGS: [(&str, &str); 3 + cfg!(feature = "fiatlux") as usize] = [
    ("Favorites", "收藏"),
    ("Recent", "最近使用"),
    ("All models", "所有模型"),
    #[cfg(feature = "fiatlux")]
    (fiatlux::NAME, fiatlux::NAME),
];
const ROW_HEIGHT: f32 = 30.0;
const HEADING_HEIGHT: f32 = 26.0;

// Keep the animation origin with the row when it is reordered. No catalogue-sized
// scratch buffer, per-row animation handles or second list of model strings.
struct Row {
    group: u8,
    order: usize,
    index: usize,
    from_y: f32,
}

impl Row {
    fn rank(&self) -> (u8, usize, usize) {
        (self.group, self.order, self.index)
    }
}

fn model_position(list: &BTreeMap<String, Vec<String>>, model: &PickerModel) -> Option<usize> {
    list.get(&model.provider)
        .and_then(|ids| ids.iter().position(|id| id == &model.model_id))
}

fn group_and_order(
    index: usize,
    model: &PickerModel,
    favorites: &BTreeMap<String, Vec<String>>,
    recent: &BTreeMap<String, Vec<String>>,
) -> (u8, usize) {
    if let Some(position) = model_position(favorites, model) {
        return (0, position);
    }
    #[cfg(feature = "fiatlux")]
    if model.local() {
        // A missing file leaves only the saved favourite ID, never a ghost row.
        // Removing the star restores the local section rather than Recent.
        return (3, index);
    }
    if let Some(position) = model_position(recent, model) {
        (1, position)
    } else {
        (2, index)
    }
}

#[derive(Clone, Copy, Default)]
struct ListLayout {
    // List-local coordinates, independent of scrolling and the popup's bottom anchor.
    headings: [(f32, f32); HEADINGS.len()], // top, visibility
    height: f32,
}

impl ListLayout {
    fn new(rows: &[Row]) -> Self {
        let mut layout = Self::default();
        let mut start = 0;
        for (group, heading) in layout.headings.iter_mut().enumerate() {
            let count = rows[start..].partition_point(|row| usize::from(row.group) == group);
            *heading = (layout.height, f32::from(count > 0));
            if count > 0 {
                layout.height += HEADING_HEIGHT + count as f32 * ROW_HEIGHT;
            }
            start += count;
        }
        layout
    }

    fn row(&self, position: usize, group: u8) -> f32 {
        let headers = self.headings[..=usize::from(group)].iter().map(|h| h.1).sum::<f32>();
        position as f32 * ROW_HEIGHT + HEADING_HEIGHT * headers
    }

    fn between(mut self, target: Self, t: f32) -> Self {
        self.height = egui::lerp(self.height..=target.height, t);
        for ((y, alpha), (to_y, to_alpha)) in self.headings.iter_mut().zip(target.headings) {
            *y = egui::lerp(*y..=to_y, t);
            *alpha = egui::lerp(*alpha..=to_alpha, t);
        }
        self
    }
}

struct Reorder {
    started: f64,
    layout: ListLayout,
    lifted: usize,
}

impl Reorder {
    fn progress(&self, now: f64) -> f32 {
        motion::ease(((now - self.started) / f64::from(motion::CALM_SECONDS)) as f32)
    }
}

/// The filtered order lives only as long as this one catalogue. Keep the original
/// index for actions and as the final tie-breaker across different connections.
#[derive(Default)]
pub(super) struct Filter {
    query: Option<String>,
    rows: Vec<Row>,
    layout: ListLayout,
    reorder: Option<Reorder>,
}

impl Filter {
    /// Only the changed provider's favourite ranks can change. Retarget a second click
    /// from the live positions, not from the previous animation's intended destination.
    pub(super) fn favorite_changed(
        &mut self,
        ctx: &egui::Context,
        index: usize,
        models: &[PickerModel],
        favorites: &BTreeMap<String, Vec<String>>,
        recent: &BTreeMap<String, Vec<String>>,
    ) {
        let Some(old) = self.rows.iter().position(|r| r.index == index) else {
            return;
        };
        let now = ctx.input(|i| i.time);
        let origin = motion::enabled(ctx).then(|| {
            let progress = self.reorder.as_ref().map_or(1.0, |r| r.progress(now));
            for (pos, row) in self.rows.iter_mut().enumerate() {
                row.from_y = egui::lerp(row.from_y..=self.layout.row(pos, row.group), progress);
            }
            self.reorder
                .as_ref()
                .map_or(self.layout, |r| r.layout.between(self.layout, progress))
        });
        let model = &models[index];
        let mut moved = self.rows.remove(old);
        if moved.group == 0 {
            let end = self.rows.partition_point(|r| r.group == 0);
            for row in &mut self.rows[..end] {
                if row.order > moved.order && models[row.index].provider == model.provider {
                    row.order -= 1;
                }
            }
            // Equal provider-local ranks are interleaved by catalogue index.
            self.rows[..end].sort_unstable_by_key(Row::rank);
        }
        (moved.group, moved.order) = group_and_order(index, model, favorites, recent);
        let new = self.rows.partition_point(|row| row.rank() < moved.rank());
        self.rows.insert(new, moved);
        self.layout = ListLayout::new(&self.rows);
        self.reorder = origin.map(|layout| Reorder {
            started: now,
            layout,
            lifted: new,
        });
        ctx.request_repaint();
    }

    fn refresh(
        &mut self,
        typed: &str,
        models: &[PickerModel],
        favorites: &BTreeMap<String, Vec<String>>,
        recent: &BTreeMap<String, Vec<String>>,
    ) {
        if self.query.as_deref() == Some(typed) {
            return;
        }
        self.query = Some(typed.to_owned());
        self.reorder = None;
        self.rows.clear();
        let query = typed.to_lowercase();
        let matches = |value: &str| crate::gui::search::contains_lower(value, &query);
        for (index, model) in models.iter().enumerate() {
            #[cfg(feature = "fiatlux")]
            let local_match = model.local() && matches(fiatlux::NAME);
            #[cfg(not(feature = "fiatlux"))]
            let local_match = false;
            if !query.is_empty()
                && !local_match
                && !matches(&model.label)
                && !matches(&model.model_id)
                && !matches(&model.service_name)
            {
                continue;
            }
            let (group, order) = group_and_order(index, model, favorites, recent);
            self.rows.push(Row {
                group,
                order,
                index,
                from_y: 0.0,
            });
        }
        if !favorites.is_empty() || !recent.is_empty() {
            self.rows.sort_unstable_by_key(Row::rank);
        }
        self.layout = ListLayout::new(&self.rows);
    }
}

fn heading(ui: &Ui, row: Rect, title: &str, color: Color32) {
    paint_weighted_label(
        ui.painter(),
        row.shrink2(Vec2::new(PICKER_INSET, 0.0)),
        title,
        11.5,
        egui::Align::Min,
        color,
        1.0,
    );
}

/// What the picker asks the window to change.
#[derive(Clone, Debug)]
pub enum PickerChoice {
    /// Select one of the slice indices passed in.
    Model(usize),
    /// Select one effort id offered by the current model.
    Effort(String),
    /// Add or remove one listed model from its connection's favourites.
    ToggleFavorite(usize),
    ToggleTools,
}

/// Effective selection and provider catalogue for one open menu.
pub(super) struct Menu<'a> {
    pub language: Language,
    pub models: &'a [PickerModel],
    pub favorites: &'a BTreeMap<String, Vec<String>>,
    pub recent: &'a BTreeMap<String, Vec<String>>,
    pub filter: &'a mut Filter,
    pub current: Option<(&'a str, &'a str)>,
    pub offered_efforts: &'a [String],
    pub tools_disabled: bool,
    pub current_effort: Option<&'a str>,
}

const TOOL_TOGGLE: &str = "model-picker-tools";

struct SearchRow {
    language: Language,
    disabled: bool,
    persistent: bool,
}

impl SearchRow {
    fn show(
        self,
        ui: &mut Ui,
        icons: &mut IconCache,
        palette: Palette,
        search: &mut String,
        search_id: Id,
    ) -> (egui::Response, bool) {
        let Self {
            language,
            disabled,
            persistent,
        } = self;
        let id = Id::unique(TOOL_TOGGLE);
        let reveal = motion::toggle(ui.ctx(), id.with("visible"), !persistent);
        let row = ui.available_rect_before_wrap();
        let side = widgets::SEARCH_HEIGHT;
        let trailing = (side + 8.0) * reveal;
        let search = widgets::picker_search(
            ui,
            search,
            search_id,
            t(language, "Search models", "搜索模型"),
            palette,
            trailing,
        );
        if reveal == 0.0 {
            return (search, false);
        }
        let rect = Rect::from_min_size(row.right_top() - Vec2::new(side * reveal, 0.0), Vec2::splat(side));
        let mut button = ui.new_child(egui::UiBuilder::new().max_rect(rect));
        button.shrink_clip_rect(row.expand(2.0));
        button.multiply_opacity(reveal);
        let response = widgets::button_target(&button, rect, id, !persistent);
        let ink = widgets::paint_button(&button, rect, &response, widgets::ButtonKind::Highlight, palette);
        let slash = motion::toggle(ui.ctx(), id.with("slash"), disabled);
        let tint = ink.lerp_to_gamma(palette.red, slash);
        let icon = Rect::from_center_size(rect.center(), Vec2::splat(widgets::BUTTON_ICON));
        // A pixel-aligned wipe keeps shared strokes opaque and both glyphs at a fixed cache size.
        let painter = button.painter();
        let scale = ui.ctx().pixels_per_point();
        let seam = if slash == 0.0 {
            icon.right()
        } else if slash == 1.0 {
            icon.left()
        } else {
            ((icon.right() - icon.width() * slash) * scale).round() / scale
        };
        for (glyph, left, right) in [("terminal", icon.left(), seam), ("terminalOff", seam, icon.right())] {
            if left < right {
                let clip = Rect::from_min_max(Pos2::new(left, icon.top()), Pos2::new(right, icon.bottom()));
                icons.paint(ui.ctx(), &painter.with_clip_rect(clip), glyph, icon, tint);
            }
        }
        let label = t(language, "Tool calling", "工具调用");
        response.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, response.enabled(), !disabled, label));
        let tip = if disabled {
            t(language, "Tool calling disabled", "工具调用已关闭")
        } else {
            t(language, "Tool calling enabled", "工具调用已开启")
        };
        (search, !persistent && response.on_hover_text(tip).clicked())
    }
}

pub(super) fn show(
    ui: &mut Ui,
    palette: Palette,
    icons: &mut IconCache,
    menu: Menu<'_>,
    search: &mut String,
    focus_search: &mut bool,
    list_max_height: f32,
) -> Option<PickerChoice> {
    let screen = ui.ctx().content_rect();
    let mut bounds = ui.available_rect_before_wrap();
    bounds.max.x = bounds.min.x + bounds.width().min((screen.width() - 28.0).max(0.0));
    let Menu {
        language,
        models,
        favorites,
        recent,
        filter,
        current,
        offered_efforts,
        current_effort,
        tools_disabled,
    } = menu;
    // Fresh child: parent minimum width cannot be shrunk in place.
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(bounds)
            .layout(egui::Layout::top_down(egui::Align::Min)),
        |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            let search_id = ui.make_persistent_id("model-picker-search");
            let prior_focus = ui.memory(|memory| memory.has_focus(search_id));
            let list_keys =
                ui.is_enabled() && (*focus_search || prior_focus || ui.memory(|memory| memory.focused().is_none()));
            // Leave Enter to Tab-focused star/effort controls.
            let (up, down, enter) = if list_keys {
                ui.input_mut(|input| {
                    (
                        input.consume_key(egui::Modifiers::NONE, Key::ArrowUp),
                        input.consume_key(egui::Modifiers::NONE, Key::ArrowDown),
                        input.consume_key(egui::Modifiers::NONE, Key::Enter),
                    )
                })
            } else {
                (false, false, false)
            };
            if *focus_search && prior_focus {
                *focus_search = false;
            }
            if *focus_search && ui.is_enabled() {
                ui.memory_mut(|memory| memory.request_focus(search_id));
            }
            let persistent = current_effort.is_some_and(barehand_core::models::is_persistent_effort);
            let (search_response, toggle) = SearchRow { language, disabled: tools_disabled, persistent }
                .show(ui, icons, palette, search, search_id);
            if *focus_search && ui.is_enabled() {
                search_response.request_focus();
            }
            ui.add_space(4.0);

            let typed = search.trim();
            filter.refresh(typed, models, favorites, recent);
            let progress = filter
                .reorder
                .as_ref()
                .map_or(1.0, |r| r.progress(ui.input(|i| i.time)));
            if progress >= 1.0 || !motion::enabled(ui.ctx()) {
                filter.reorder = None;
            } else {
                ui.ctx().request_repaint();
            }
            let transition = filter.reorder.as_ref();
            let layout = transition.map_or(filter.layout, |r| r.layout.between(filter.layout, progress));
            let visible = &filter.rows;
            let custom = !typed.is_empty() && visible.is_empty();
            let selection_id = ui.scope_id().with("selection");
            let frame = ui.ctx().cumulative_frame_nr();
            let previous = ui.ctx().data(|data| data.get_temp::<(u64, usize, usize)>(selection_id));
            let first_frame = previous.is_none_or(|(last, ..)| frame > last.saturating_add(1) || frame < last);
            let count = visible.len();
            let mut selected = if first_frame {
                visible
                    .iter()
                    .position(|row| {
                        current.is_some_and(|(provider, id)| {
                            models[row.index].provider == provider && models[row.index].model_id == id
                        })
                    })
                    .unwrap_or(0)
            } else {
                let (_, pos, index) = previous.unwrap();
                // Keyboard selection follows the model, not the slot it left behind.
                if visible.get(pos).is_some_and(|r| r.index == index) || search_response.changed() {
                    pos
                } else {
                    visible.iter().position(|r| r.index == index).unwrap_or(0)
                }
            };
            if search_response.changed() {
                selected = 0;
            }
            if count > 0 {
                selected = selected.min(count - 1);
                if up {
                    selected = (selected + count - 1) % count;
                }
                if down {
                    selected = (selected + 1) % count;
                }
            }
            let scroll_selection = first_frame || up || down || search_response.changed();
            let pointer_moved = ui.input(|input| input.pointer.delta() != Vec2::ZERO);
            let mut chosen = if toggle { Some(PickerChoice::ToggleTools) } else if enter && count > 0 {
                Some(PickerChoice::Model(visible[selected].index))
            } else {
                None
            };
            if visible.is_empty() && !custom {
                let galley = layout_text(
                    ui.ctx(),
                    t(language, "No models available.", "暂无可用模型。"),
                    FontId::new(13.0, fonts::regular()),
                    palette.muted,
                    (ui.available_width() - 20.0).max(20.0),
                    Some(18.0),
                );
                let (rect, _) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), galley.size().y + 20.0), Sense::hover());
                ui.painter().galley(
                    Pos2::new(rect.left() + 10.0, rect.top() + 10.0),
                    galley,
                    Color32::PLACEHOLDER,
                );
            } else {
                ScrollArea::vertical()
                    .id_salt("model-picker-list")
                    .max_height(list_max_height.min((screen.height() - 136.0).max(0.0)))
                    .min_scrolled_height(0.0)
                    .auto_shrink([false, true])
                    .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        if custom {
                            let (_, row) = ui.allocate_space(Vec2::new(ui.available_width(), HEADING_HEIGHT));
                            heading(ui, row, t(language, "Not in this provider's catalogue", "模型列表中没有匹配项"), palette.faint);
                            let text = match language {
                                Language::English => format!("“{typed}” is not listed by this connection. Add it under Settings → Models and give it a context window first."),
                                Language::Chinese => format!("未找到“{typed}”。请先在设置 → 模型中添加该模型，并指定上下文窗口大小。"),
                            };
                            let galley = layout_text(
                                ui.ctx(),
                                &text,
                                FontId::new(12.5, fonts::regular()),
                                palette.muted,
                                (ui.available_width() - 20.0).max(20.0),
                                Some(12.5 * 1.45),
                            );
                            let (row, _) = ui.allocate_exact_size(
                                Vec2::new(ui.available_width(), galley.size().y + 16.0),
                                Sense::hover(),
                            );
                            ui.painter().galley(
                                Pos2::new(row.left() + 10.0, row.top() + 8.0),
                                galley,
                                Color32::PLACEHOLDER,
                            );
                        } else {
                            // One animated extent drives the scroll range and the enclosing panel.
                            let (_, body) = ui.allocate_space(Vec2::new(ui.available_width(), layout.height));
                            let band = |top, height| {
                                Rect::from_min_size(body.min + Vec2::new(0.0, top), Vec2::new(body.width(), height))
                            };
                            let target = |pos: usize| filter.layout.row(pos, visible[pos].group);
                            if scroll_selection {
                                ui.scroll_to_rect_animation(
                                    band(target(selected), ROW_HEIGHT),
                                    None,
                                    egui::style::ScrollAnimation::none(),
                                );
                            }
                            let clip = body.intersect(ui.clip_rect());
                            if !clip.is_positive() {
                                return;
                            }
                            for ((en, zh), (y, alpha)) in HEADINGS.into_iter().zip(layout.headings) {
                                if alpha > 0.0 {
                                    heading(ui, band(y, HEADING_HEIGHT), t(language, en, zh), palette.faint.gamma_multiply(alpha));
                                }
                            }
                            // A star can cross the entire list. Paint it last, over a solid plate,
                            // without walking the intervening off-screen catalogue each frame.
                            let lifted = transition.map(|r| r.lifted);
                            let margin = if lifted.is_some() {
                                ROW_HEIGHT + HEADING_HEIGHT
                            } else {
                                0.0
                            };
                            let first = ((clip.top() - body.top() - margin - HEADING_HEIGHT * HEADINGS.len() as f32)
                                / ROW_HEIGHT)
                                .floor() as usize;
                            let last = ((clip.bottom() - body.top() + margin) / ROW_HEIGHT).ceil() as usize;
                            for position in (first..last.min(count)).filter(|p| Some(*p) != lifted).chain(lifted) {
                                let Row {
                                    group, index, from_y, ..
                                } = visible[position];
                                let y = target(position);
                                let row = band(transition.map_or(y, |_| egui::lerp(from_y..=y, progress)), ROW_HEIGHT);
                                if !row.intersects(clip) {
                                    continue;
                                }
                                let model = &models[index];
                                let is_favorite = group == 0;
                                let is_current = current.is_some_and(|(provider, model_id)| {
                                    provider == model.provider && model_id == model.model_id
                                });
                                if Some(position) == lifted {
                                    ui.painter().rect_filled(row, theme::ROW_RADIUS, palette.raised);
                                }
                                let response =
                                    ui.interact(row, ui.make_persistent_id(("model-row", index)), Sense::click());
                                let star_id =
                                    Id::unique(("model-star", model.provider.as_str(), model.model_id.as_str()));
                                let star = widgets::trailing_action(ui, &response, star_id);
                                if !scroll_selection && pointer_moved && (response.hovered() || star.hovered()) {
                                    selected = position;
                                }
                                let emphasis = motion::row_hover(
                                    ui.ctx(),
                                    response.id.with("hover"),
                                    selected == position || response.has_focus(),
                                );
                                ui.painter().rect_filled(
                                    row,
                                    theme::ROW_RADIUS,
                                    Color32::TRANSPARENT.lerp_to_gamma(palette.hover, emphasis),
                                );
                                paint_model(ui, row, star.rect.left() - 8.0, model, icons, palette, is_current);
                                paint_star(ui, &response, &star, icons, palette, is_current, is_favorite);
                                response.widget_info(|| egui::WidgetInfo::selected(
                                    egui::Role::ListBoxOption, response.enabled(), is_current, model.display_name(),
                                ));
                                let action = if is_favorite {
                                    t(language, "Remove from favorites", "取消收藏")
                                } else {
                                    t(language, "Add to favorites", "收藏模型")
                                };
                                star.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, star.enabled(), action));
                                if star.clicked() {
                                    chosen = Some(PickerChoice::ToggleFavorite(index));
                                } else if response.clicked() {
                                    chosen = Some(PickerChoice::Model(index));
                                }
                                star.on_hover_text(action);
                                response.on_hover_cursor(CursorIcon::PointingHand);
                            }
                        }
                    });
            }

            ui.add_space(4.0);
            let (separator, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
            ui.painter().rect_filled(separator, 0.0, palette.hair);
            let (label, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), HEADING_HEIGHT), Sense::hover());
            heading(ui, label, t(language, "Reasoning effort", "推理强度"), palette.faint);
            if offered_efforts.is_empty() {
                let (slot, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 28.0), Sense::hover());
                // Same side inset as the search field and the list text, and a capsule like the effort
                // control it stands in for.
                let track = slot.shrink2(Vec2::new(PICKER_INSET, 0.0));
                ui.painter().rect_filled(track, track.height() * 0.5, palette.fill);
                paint_weighted_label(
                    ui.painter(),
                    track.shrink2(Vec2::new(PICKER_INSET, 0.0)),
                    t(language, "Set by the model", "由模型决定"),
                    12.0,
                    egui::Align::Min,
                    palette.muted,
                    0.0,
                );
            } else {
                let metrics = SegMetrics::compact();
                let mut standard = [SegOption::default(); 9];
                let mut custom;
                let options = if let Some(options) = standard.get_mut(..offered_efforts.len()) {
                    options
                } else {
                    custom = vec![SegOption::default(); offered_efforts.len()];
                    &mut custom[..]
                };
                for (option, effort) in options.iter_mut().zip(offered_efforts) {
                    option.label = super::effort_label(effort, offered_efforts);
                }
                let selected = current_effort
                    .and_then(|current| offered_efforts.iter().position(|effort| effort == current))
                    .unwrap_or(usize::MAX);
                let available = ui.available_width();
                let height = 28.0_f32;
                let (slot, _) = ui.allocate_exact_size(Vec2::new(available.max(1.0), height), Sense::hover());
                // The effort block shares the picker's one side inset with the label above it.
                let slot = slot.shrink2(Vec2::new(PICKER_INSET, 0.0));

                if let Some(index) = paint_segmented(
                    ui,
                    slot,
                    barehand_ui::widgets::SegControl {
                        options,
                        selected,
                        metrics,
                        id: "model-effort-seg",
                    },
                    palette,
                    Some(icons),
                    if offered_efforts
                        .last()
                        .is_some_and(|id| id == barehand_core::models::EFFORT_PERSISTENT)
                    {
                        SegFit::FillHalfLast
                    } else {
                        SegFit::Fill
                    },
                ) && let Some(effort) = offered_efforts.get(index)
                {
                    chosen = Some(PickerChoice::Effort(effort.clone()));
                }
            }
            ui.add_space(6.0);
            let index = visible.get(selected).map_or(usize::MAX, |row| row.index);
            ui.ctx()
                .data_mut(|data| data.insert_temp(selection_id, (frame, selected, index)));
            chosen
        },
    )
    .inner
}

/// Model and provider share the width before the trailing action. Its two faces never
/// participate in measurement, so hovering cannot relayout either label.
fn paint_model(
    ui: &Ui,
    row: Rect,
    right: f32,
    model: &PickerModel,
    icons: &mut IconCache,
    palette: Palette,
    current: bool,
) {
    let painter = &ui.painter().with_clip_rect(row);
    let axis = row.center().y;
    let tile = Rect::from_center_size(Pos2::new(row.left() + 18.0, axis), Vec2::splat(16.0));
    let id = if model.local() { "" } else { model.model_id.as_str() };
    let mark = model_mark(id, &model.label).or_else(|| super::service_mark(model.service_id));
    if let Some(mark) = mark {
        icons.paint_mark(ui.ctx(), painter, mark, tile, palette.ink);
    } else {
        painter.rect_filled(tile, theme::control_radius(tile.height()), palette.fill);
        let initial = model
            .service_name
            .chars()
            .find(|ch| !ch.is_whitespace())
            .unwrap_or('?')
            .to_uppercase()
            .collect::<String>();
        let galley = line(
            ui.ctx(),
            &initial,
            FontId::new(10.5, fonts::named(fonts::SEMIBOLD)),
            palette.muted,
        );
        paint_label(painter, tile.center().x - galley.size().x * 0.5, axis, galley);
    }
    let name_x = row.left() + 32.0;
    let available = (right - name_x).max(0.0);
    let family = if current {
        fonts::named(fonts::SEMIBOLD)
    } else {
        fonts::regular()
    };
    let name = |width| {
        truncated_line(
            ui.ctx(),
            model.display_name(),
            FontId::new(13.0, family.clone()),
            palette.ink,
            width,
        )
    };
    let mut label = name(available);
    let mut name_right = right;
    if available >= 56.0 && !model.service_name.is_empty() {
        let words = available - 8.0;
        let width = (words - label.size().x).max(words * 0.34);
        let source = truncated_line(
            ui.ctx(),
            &model.service_name,
            FontId::new(11.5, fonts::regular()),
            palette.faint,
            width,
        );
        let source_x = right - source.size().x;
        paint_label(painter, source_x, axis, source);
        name_right = source_x - 8.0;
        if label.size().x > name_right - name_x {
            label = name(name_right - name_x);
        }
    }
    if name_right > name_x {
        let slot = Rect::from_min_max(Pos2::new(name_x, row.top()), Pos2::new(name_right, row.bottom()));
        paint_label(&painter.with_clip_rect(slot), name_x, axis, label);
    }
}

fn paint_star(
    ui: &Ui,
    row: &egui::Response,
    star: &egui::Response,
    icons: &mut IconCache,
    palette: Palette,
    current: bool,
    favorite: bool,
) {
    let reveal = if current {
        widgets::trailing_reveal(row, star, false)
    } else {
        1.0
    };
    let ink = widgets::paint_button(ui, star.rect, star, widgets::ButtonKind::Quiet, palette);
    let painter = &ui.painter().with_clip_rect(row.rect);
    let center = Pos2::new(star.rect.center().x, row.rect.center().y);
    if reveal < 1.0 {
        let check = Rect::from_center_size(center - Vec2::new(0.0, motion::RISE_FROM * reveal), Vec2::splat(14.0));
        icons.paint_optical(
            ui.ctx(),
            painter,
            "check",
            check,
            palette.ok.gamma_multiply(1.0 - reveal),
        );
    }
    if reveal > 0.0 {
        let rect = Rect::from_center_size(
            center + Vec2::new(0.0, motion::RISE_FROM * (1.0 - reveal)),
            Vec2::splat(16.0),
        );
        let fill = motion::toggle(ui.ctx(), star.id.with("favorite"), favorite);
        icons.paint_optical(
            ui.ctx(),
            painter,
            "star",
            rect,
            ink.gamma_multiply(reveal * (1.0 - fill)),
        );
        if fill > 0.0 {
            icons.paint_styled_optical(
                ui.ctx(),
                painter,
                "star",
                rect,
                palette.amber.gamma_multiply(reveal * fill),
                GlyphStyle {
                    fill: true,
                    ..Default::default()
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model_from(provider: &str, id: &str, label: &str) -> PickerModel {
        PickerModel {
            provider: provider.to_owned(),
            model_id: id.to_owned(),
            label: label.to_owned(),
            service_name: "OpenRouter".to_owned(),
            service_id: "openrouter",
            efforts: Vec::new(),
        }
    }

    #[test]
    fn model_and_provider_share_the_mark_and_action_axis() {
        use crate::test_support::{icon_axis, text_body};
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            for current in [false, true] {
                let ctx = egui::Context::default();
                fonts::install(&ctx);
                ctx.set_pixels_per_point(scale);
                let row = Rect::from_min_size(Pos2::new(8.0, 10.0), Vec2::new(398.0, 34.0));
                let frame = ctx.run_ui(Default::default(), |ui| {
                    let mut icons = IconCache::new();
                    let model = model_from("provider", "gpt-5", "GPT-5 推理");
                    let palette = Palette::dark();
                    let response = ui.interact(row, ui.scope_id().with("row"), Sense::click());
                    let star = widgets::trailing_action(ui, &response, ui.scope_id().with("star"));
                    paint_model(ui, row, star.rect.left(), &model, &mut icons, palette, current);
                    paint_star(ui, &response, &star, &mut icons, palette, current, false);
                });
                let atlas = ctx.fonts(|f| f.image());
                let axes: Vec<_> = frame
                    .shapes
                    .iter()
                    .filter_map(|shape| match &shape.shape {
                        egui::Shape::Text(text) => Some(text_body(text, &atlas, scale).center().y),
                        egui::Shape::Mesh(mesh) => Some(icon_axis(mesh, &frame, scale)),
                        _ => None,
                    })
                    .collect();
                frame.drop_without_applying_deltas();
                assert_eq!(axes.len(), 4, "{axes:?}");
                assert!(
                    axes.iter().all(|y| (y - row.center().y * scale).abs() <= 0.51),
                    "{scale}x: {axes:?}"
                );
            }
        }
    }

    fn key(key: Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    #[test]
    fn persistent_uses_half_an_equal_share_and_long_effort_labels_fit() {
        for dpi in [1.0, 1.25, 1.5, 1.75, 2.0, 2.25] {
            let ctx = egui::Context::default();
            barehand_ui::install(&ctx, false);
            ctx.set_pixels_per_point(dpi);
            motion::set_enabled(&ctx, false);
            let mut icons = IconCache::new();
            let ladder = [
                "none",
                "minimal",
                "low",
                "medium",
                "high",
                "xhigh",
                "max",
                "ultra",
                "persistent",
            ]
            .map(String::from);
            for efforts in [&ladder[2..], &ladder[1..], &ladder[..8], &ladder[..]] {
                for selected in efforts {
                    let mut cols = Vec::new();
                    let mut output = ctx.run_ui(Default::default(), |ui| {
                        // 340 pt popup minus the frame's 6 pt inset and 1 pt border on both sides.
                        ui.set_width(326.0);
                        show(
                            ui,
                            Palette::light(),
                            &mut icons,
                            Menu {
                                language: Language::English,
                                models: &[],
                                favorites: &BTreeMap::new(),
                                recent: &BTreeMap::new(),
                                filter: &mut Filter::default(),
                                current: None,
                                offered_efforts: efforts,
                                tools_disabled: false,
                                current_effort: Some(selected),
                            },
                            &mut String::new(),
                            &mut false,
                            120.0,
                        );
                        cols = (0..efforts.len())
                            .map(|i| {
                                ctx.read_response(Id::unique("model-effort-seg").with(("seg", i)))
                                    .unwrap()
                                    .rect
                            })
                            .collect();
                    });
                    output.textures_delta.clear();
                    if efforts.last().unwrap() == "persistent" {
                        let equal = cols.iter().map(Rect::width).sum::<f32>() / cols.len() as f32;
                        assert!((cols.last().unwrap().width() - equal * 0.5).abs() < 0.01);
                    }
                    for (effort, column) in efforts.iter().zip(&cols) {
                        let label = super::super::effort_label(effort, efforts);
                        let text = output
                            .shapes
                            .iter()
                            .find_map(|shape| match &shape.shape {
                                egui::Shape::Text(text) if text.galley.text() == label => Some(text),
                                _ => None,
                            })
                            .unwrap();
                        assert!(!text.galley.elided, "{label}, selected {selected} at {dpi}x: {cols:?}");
                        assert!(text.pos.x >= column.left() - 0.5 / dpi);
                        assert!(text.pos.x + text.galley.size().x <= column.right() + 0.5 / dpi);
                    }
                }
            }
        }
    }

    #[test]
    fn check_and_star_swap_in_place_and_only_the_button_lights_its_plate() {
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, false);
        motion::set_enabled(&ctx, false);
        let p = Palette::light();
        let mut icons = IconCache::new();
        let row = Rect::from_min_size(Pos2::new(10.0, 10.0), Vec2::new(310.0, ROW_HEIGHT));
        let center = Pos2::new(row.right() - 15.0, row.center().y);
        let mut draw = |pointer, current, favorite| {
            let output = ctx.run_ui(
                egui::RawInput {
                    events: vec![egui::Event::PointerMoved(pointer)],
                    ..Default::default()
                },
                |ui| {
                    let response = ui.interact(row, Id::unique("test-row"), Sense::click());
                    let star = widgets::trailing_action(ui, &response, Id::unique("test-star"));
                    paint_star(ui, &response, &star, &mut icons, p, current, favorite);
                },
            );
            let glyphs = output
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Mesh(m) => Some((m.calc_bounds().center(), m.vertices[0].color)),
                    _ => None,
                })
                .collect::<Vec<_>>();
            let plate = output.shapes.iter().any(|s| {
                matches!(&s.shape, egui::Shape::Rect(r)
                if r.rect.center() == center && r.fill == p.hover && r.corner_radius.nw > 0)
            });
            output.drop_without_applying_deltas();
            (glyphs, plate)
        };
        for (pointer, current, favorite, expected, hovered) in [
            (Pos2::ZERO, true, false, p.ok, false),
            (row.center(), true, true, p.amber, false),
            (center, true, false, p.ink, true),
            (Pos2::ZERO, false, false, p.muted, false),
            (Pos2::ZERO, false, true, p.amber, false),
        ] {
            let (glyphs, plate) = draw(pointer, current, favorite);
            assert_eq!(plate, hovered);
            let [(bounds, color)] = glyphs.as_slice() else {
                panic!("expected exactly one icon")
            };
            assert_eq!(*color, expected);
            // The filled star's visible rows are asymmetric by one texel. Its texture
            // rectangle may move half a pixel, but the hit plate must never move.
            assert!((bounds.x - center.x).abs() <= 0.51 && (bounds.y - center.y).abs() <= 0.51);
        }
    }

    #[test]
    fn favoriting_animates_rows_and_panel_from_the_same_bottom_anchor() {
        use crate::gui::dropdown;
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, false);
        motion::set_enabled(&ctx, true);
        let models = [model_from("p", "one", ""), model_from("p", "two", "")];
        let mut filter = Filter::default();
        let mut icons = IconCache::new();
        let mut favorites = BTreeMap::new();
        let recent = BTreeMap::from([("p".into(), vec!["one".into(), "two".into()])]);
        let efforts = ["low".to_owned(), "medium".to_owned(), "persistent".to_owned()];
        let id = Id::unique("picker-reflow");
        let anchor = Rect::from_min_size(Pos2::new(500.0, 550.0), Vec2::new(100.0, 30.0));
        let mut frame = |time, events| {
            let mut choice = None;
            let mut button = Rect::NOTHING;
            let output = ctx.run_ui(
                egui::RawInput {
                    events,
                    time: Some(time),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 650.0))),
                    ..Default::default()
                },
                |ui| {
                    let popup = dropdown::menu(
                        ui,
                        dropdown::MenuSpec::new(id, anchor, 340.0, egui::RectAlign::TOP_END)
                            .max_height(470.0)
                            .inset(6.0),
                        true,
                        Palette::light(),
                        |ui| {
                            choice = show(
                                ui,
                                Palette::light(),
                                &mut icons,
                                Menu {
                                    language: Language::English,
                                    models: &models,
                                    favorites: &favorites,
                                    recent: &recent,
                                    filter: &mut filter,
                                    current: Some(("p", "two")),
                                    offered_efforts: &efforts,
                                    tools_disabled: false,
                                    current_effort: Some("medium"),
                                },
                                &mut String::new(),
                                &mut false,
                                340.0,
                            );
                            button = ctx.read_response(Id::unique(("model-star", "p", "two"))).unwrap().rect;
                        },
                    );
                    assert!(!popup.close);
                },
            );
            if let Some(PickerChoice::ToggleFavorite(index)) = choice {
                assert_eq!(index, 1);
                if favorites.is_empty() {
                    favorites.insert("p".into(), vec!["two".into()]);
                } else {
                    favorites.clear();
                }
                filter.favorite_changed(&ctx, index, &models, &favorites, &recent);
            }
            let layer = egui::LayerId::new(egui::Order::Tooltip, id.with("dropdown-layer"));
            let transform = ctx.layer_transform_to_global(layer).unwrap_or_default();
            let panel = transform * egui::AreaState::load(&ctx, layer.id).unwrap().rect();
            if time > 0.2 {
                assert!((panel.bottom() - (anchor.top() - 6.0)).abs() < 0.6, "{panel:?}");
                assert!(
                    output
                        .shapes
                        .iter()
                        .any(|shape| matches!(&shape.shape, egui::Shape::Rect(r)
                    if r.fill == widgets::seg_thumb_color(Palette::light()) && (r.rect.height() - 22.0).abs() < 0.1)),
                    "the effort plate must travel with its track at {time}"
                );
                for name in ["one", "two", "Search models", "Reasoning effort"] {
                    assert!(
                        output
                            .shapes
                            .iter()
                            .any(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.text() == name)),
                        "missing {name} at {time}"
                    );
                }
            }
            output.drop_without_applying_deltas();
            (panel.height(), (transform * button).center(), choice)
        };
        frame(0.0, vec![]);
        let (short, start, _) = frame(0.3, vec![]);
        frame(0.31, vec![egui::Event::PointerMoved(start)]);
        assert!(matches!(
            frame(0.32, crate::test_support::click_at(start)).2,
            Some(PickerChoice::ToggleFavorite(1))
        ));
        let (same, origin, _) = frame(0.32, vec![]);
        assert_eq!((same, origin), (short, start));
        let (mid, moving, _) = frame(0.36, vec![]);
        let (tall, end, _) = frame(0.7, vec![]);
        assert!((tall - short - HEADING_HEIGHT).abs() < 0.6);
        assert!(short < mid && mid < tall && start.y > moving.y && moving.y > end.y);
        assert!(mid - short > (tall - short) * 0.20, "expected a non-linear ease");
        frame(0.71, vec![egui::Event::PointerMoved(end)]);
        assert!(matches!(
            frame(0.72, crate::test_support::click_at(end)).2,
            Some(PickerChoice::ToggleFavorite(1))
        ));
        let (shrinking, _, _) = frame(0.76, vec![]);
        assert!(short < shrinking && shrinking < tall);
        let (settled, back, _) = frame(1.1, vec![]);
        assert_eq!((settled, back), (short, start));
    }

    #[test]
    fn large_catalogue_retargets_in_place_and_paints_only_the_viewport() {
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, false);
        let models: Vec<_> = (0..20_000)
            .map(|index| model_from("p", &format!("model-{index}"), ""))
            .collect();
        let mut icons = IconCache::new();
        let mut filter = Filter::default();
        let mut favorites = BTreeMap::new();
        let recent = BTreeMap::new();
        let mut frame = |time, filter: &mut Filter, favorites: &BTreeMap<String, Vec<String>>| {
            let output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    ..Default::default()
                },
                |ui| {
                    ui.set_width(326.0);
                    show(
                        ui,
                        Palette::light(),
                        &mut icons,
                        Menu {
                            language: Language::English,
                            models: &models,
                            favorites,
                            recent: &recent,
                            filter,
                            current: None,
                            offered_efforts: &[],
                            tools_disabled: false,
                            current_effort: None,
                        },
                        &mut String::new(),
                        &mut false,
                        150.0,
                    );
                },
            );
            let painted = output
                .shapes
                .iter()
                .filter(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.text().starts_with("model-")))
                .count();
            assert!((1..=7).contains(&painted), "{painted} rows");
            output.drop_without_applying_deltas();
        };
        frame(0.0, &mut filter, &favorites);
        let storage = filter.rows.as_ptr();
        favorites.insert("p".into(), vec!["model-3".into()]);
        filter.favorite_changed(&ctx, 3, &models, &favorites, &recent);
        frame(0.05, &mut filter, &favorites);
        let active = filter.reorder.as_ref().unwrap();
        let live = egui::lerp(filter.rows[0].from_y..=HEADING_HEIGHT, active.progress(0.05));
        favorites.clear();
        filter.favorite_changed(&ctx, 3, &models, &favorites, &recent);
        assert_eq!(filter.rows[3].from_y, live);
        frame(0.09, &mut filter, &favorites);
        frame(0.4, &mut filter, &favorites);
        assert!(filter.reorder.is_none());
        assert_eq!(storage, filter.rows.as_ptr());
        motion::set_enabled(&ctx, false);
        favorites.insert("p".into(), vec!["model-3".into()]);
        filter.favorite_changed(&ctx, 3, &models, &favorites, &recent);
        assert!(filter.reorder.is_none());
        assert_eq!(filter.rows[0].index, 3);
    }

    #[test]
    fn keyboard_selects_models_custom_and_preserves_stationary_pointer_selection() {
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, false);
        motion::set_enabled(&ctx, false);
        let models: Vec<_> = (0..20)
            .map(|index| model_from("provider", &format!("model-{index}"), ""))
            .collect();
        let mut icons = IconCache::new();
        let mut search = String::new();
        let mut focus = true;
        let mut frame = |time, events| {
            let mut choice = None;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    events,
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(300.0, 500.0))),
                    ..Default::default()
                },
                |ui| {
                    ui.set_width(280.0);
                    choice = show(
                        ui,
                        Palette::light(),
                        &mut icons,
                        Menu {
                            language: Language::English,
                            models: &models,
                            favorites: &BTreeMap::new(),
                            recent: &BTreeMap::new(),
                            filter: &mut Filter::default(),
                            current: None,
                            offered_efforts: &[],
                            tools_disabled: false,
                            current_effort: None,
                        },
                        &mut search,
                        &mut focus,
                        120.0,
                    );
                },
            );
            let position = output.shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.job.text == "model-0" => Some(text.pos),
                _ => None,
            });
            let texts: Vec<String> = output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) => Some(text.galley.job.text.clone()),
                    _ => None,
                })
                .collect();
            output.textures_delta.clear();
            (choice, position, texts)
        };
        frame(0.0, vec![]);
        let position = frame(0.1, vec![]).1.unwrap() + Vec2::new(4.0, 3.0);
        frame(0.2, vec![egui::Event::PointerMoved(position)]);
        frame(0.3, vec![key(Key::ArrowDown)]);
        frame(0.4, vec![]);
        assert!(matches!(
            frame(0.5, vec![key(Key::Enter)]).0,
            Some(PickerChoice::Model(1))
        ));
        frame(0.6, vec![egui::Event::Text("not-in-catalogue".into())]);
        // An id the connection does not list is explained, never offered: picking it would
        // resolve to a model with no context window and every send would fail.
        let (choice, _, texts) = frame(0.7, vec![key(Key::Enter)]);
        assert!(choice.is_none(), "Enter must not commit an unlisted model id");
        assert!(
            texts.iter().any(|text| text.contains("not listed by this connection")),
            "the picker explains where an unlisted model id has to be added"
        );
        assert!(!texts.iter().any(|text| text.starts_with("Use “")));
    }
    #[test]
    fn effort_block_fills_the_selector_and_tab_focused_controls_keep_enter() {
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, false);
        motion::set_enabled(&ctx, false);
        let models = vec![model_from("provider", "model", "")];
        let efforts: Vec<String> = ["none", "low", "medium", "high", "xhigh", "max"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let mut icons = IconCache::new();
        let mut search = String::new();
        let mut focus = true;
        let star_id = Id::unique(("model-star", "provider", "model"));
        let effort_id = Id::unique("model-effort-seg").with(("seg", 5));
        // Wide enough that `show` does not clamp the selector, so the block must reach both edges.
        let selector_width = 340.0_f32;
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(selector_width + 60.0, 420.0));
        let mut frame = |time, target: Option<Id>| {
            if let Some(id) = target {
                ctx.memory_mut(|memory| memory.request_focus(id));
            }
            let mut choice = None;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    events: if target.is_some() {
                        vec![key(Key::Enter)]
                    } else {
                        vec![]
                    },
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    ui.set_width(selector_width);
                    choice = show(
                        ui,
                        Palette::light(),
                        &mut icons,
                        Menu {
                            language: Language::English,
                            models: &models,
                            favorites: &BTreeMap::new(),
                            recent: &BTreeMap::new(),
                            filter: &mut Filter::default(),
                            current: None,
                            offered_efforts: &efforts,
                            tools_disabled: false,
                            current_effort: Some("max"),
                        },
                        &mut search,
                        &mut focus,
                        120.0,
                    );
                },
            );
            output.textures_delta.clear();
            for shape in &output.shapes {
                if let egui::Shape::Text(text) = &shape.shape {
                    assert!(
                        text.pos.x + text.galley.size().x <= selector_width + 1.0,
                        "{:?}",
                        text.galley.job.text
                    );
                }
            }
            choice
        };
        frame(0.0, None);
        frame(0.1, None);
        frame(0.2, None);
        // The reasoning-effort block is the picker's one full-width control: its segments share
        // the whole selector instead of hugging their labels.
        let column = |index: usize| {
            ctx.read_response(Id::unique("model-effort-seg").with(("seg", index)))
                .map(|response| response.rect)
                .unwrap_or_else(|| panic!("effort column {index} was painted"))
        };
        let first = column(0);
        let last = column(efforts.len() - 1);
        // The block keeps the picker's 10 px text inset on both sides like the label above it,
        // and otherwise fills the selector.
        assert!(
            first.left() <= PICKER_INSET + 4.0,
            "the effort block starts at the selector's text inset: {first:?}"
        );
        assert!(
            selector_width - last.right() <= PICKER_INSET + 4.0,
            "the effort block reaches the selector's text inset: {last:?} in {selector_width}"
        );
        assert!(last.right() - first.left() >= selector_width - 2.0 * PICKER_INSET - 8.0);
        for pair in (0..efforts.len() - 1).map(|index| (column(index), column(index + 1))) {
            assert!(pair.0.right() <= pair.1.left(), "effort columns never overlap");
        }
        assert!(matches!(
            frame(0.3, Some(star_id)),
            Some(PickerChoice::ToggleFavorite(0))
        ));
        assert!(matches!(frame(0.4, Some(effort_id)), Some(PickerChoice::Effort(id)) if id == "max"));
        assert!(matches!(
            frame(0.5, Some(Id::unique(TOOL_TOGGLE))),
            Some(PickerChoice::ToggleTools)
        ));
    }

    #[test]
    fn tools_switch_has_one_highlighted_plate_and_red_only_when_disabled() {
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, false);
        motion::set_enabled(&ctx, false);
        let mut icons = IconCache::new();
        for palette in [Palette::light(), Palette::dark()] {
            for disabled in [false, true, false] {
                let mut output = ctx.run_ui(Default::default(), |ui| {
                    ui.set_width(320.);
                    let _ = SearchRow {
                        language: Language::English,
                        disabled,
                        persistent: false,
                    }
                    .show(ui, &mut icons, palette, &mut String::new(), Id::unique("search"));
                });
                output.textures_delta.clear();
                let rect = ctx.read_response(Id::unique(TOOL_TOGGLE)).unwrap().rect;
                let expected = if disabled { palette.red } else { palette.ink };
                assert!(output.shapes.iter().any(|s| matches!(&s.shape,
                    egui::Shape::Rect(plate) if plate.rect == rect && plate.fill == palette.hover && plate.corner_radius.nw > 0)));
                let glyphs = output.shapes.iter().filter_map(|s| match &s.shape {
                    egui::Shape::Mesh(mesh) if s.clip_rect.contains(rect.center()) && !mesh.vertices.is_empty() => {
                        Some(mesh)
                    }
                    _ => None,
                });
                assert_eq!(
                    glyphs
                        .filter(|glyph| glyph.vertices.iter().all(|v| v.color == expected))
                        .count(),
                    1
                );
            }
        }
    }

    #[test]
    fn tools_and_search_share_one_reversible_transition() {
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, false);
        let mut icons = IconCache::new();
        let mut frame = |step: u32, persistent: bool| {
            let mut width = 0.;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(f64::from(step) / 60.),
                    ..Default::default()
                },
                |ui| {
                    ui.set_width(320.);
                    let (r, clicked) = SearchRow {
                        language: Language::English,
                        disabled: true,
                        persistent,
                    }
                    .show(
                        ui,
                        &mut icons,
                        Palette::dark(),
                        &mut String::new(),
                        Id::unique("search"),
                    );
                    assert!(!clicked);
                    if !persistent && let Some(button) = ctx.read_response(Id::unique(TOOL_TOGGLE)) {
                        assert!(r.rect.right() <= button.rect.left() + 0.5);
                    }
                    width = r.rect.width();
                },
            );
            output.textures_delta.clear();
            width
        };
        motion::set_enabled(&ctx, true);
        let narrow = frame(0, false);
        frame(1, true);
        let middle = frame(2, true);
        for step in 3..12 {
            frame(step, true);
        }
        let wide = frame(12, true);
        assert!(narrow < middle && middle < wide, "{narrow} {middle} {wide}");
        assert!(ctx.read_response(Id::unique(TOOL_TOGGLE)).is_none());
        frame(13, false);
        assert!(frame(14, false) < wide);
        motion::set_enabled(&ctx, false);
        assert_eq!(frame(15, true), wide);
        assert_eq!(frame(16, false), narrow);
    }

    #[test]
    fn current_model_reserves_one_fixed_slot_for_check_and_star() {
        for dpi in [1.0, 1.25, 1.5, 2.0] {
            let ctx = egui::Context::default();
            barehand_ui::install(&ctx, false);
            ctx.set_pixels_per_point(dpi);
            motion::set_enabled(&ctx, false);
            let mut model = model_from("openai", "gpt", "A");
            model.service_name = "Custom provider connection".into();
            let mut icons = IconCache::new();
            for width in [340.0, 180.0] {
                let mut output = ctx.run_ui(Default::default(), |ui| {
                    ui.set_width(width);
                    show(
                        ui,
                        Palette::light(),
                        &mut icons,
                        Menu {
                            language: Language::English,
                            models: std::slice::from_ref(&model),
                            favorites: &BTreeMap::new(),
                            recent: &BTreeMap::new(),
                            filter: &mut Filter::default(),
                            current: Some(("openai", "gpt")),
                            offered_efforts: &[],
                            tools_disabled: false,
                            current_effort: None,
                        },
                        &mut String::new(),
                        &mut false,
                        120.0,
                    );
                });
                output.textures_delta.clear();
                let text = |value: &str| {
                    output
                        .shapes
                        .iter()
                        .find_map(|s| match &s.shape {
                            egui::Shape::Text(text) if text.galley.text() == value => Some(text),
                            _ => None,
                        })
                        .unwrap()
                };
                let name = text("A");
                let service = text(&model.service_name);
                let star = ctx
                    .read_response(Id::unique(("model-star", "openai", "gpt")))
                    .unwrap()
                    .rect;
                assert!(name.pos.x + name.galley.size().x + 7.5 <= service.pos.x);
                assert!(service.pos.x + service.galley.size().x + 7.5 <= star.left());
                assert_eq!(star.size(), Vec2::splat(24.0));
                assert_eq!(service.galley.elided, width < 200.0, "{dpi}x at {width}");
            }
        }
    }

    #[test]
    fn narrow_selector_squeezes_the_effort_columns_without_overflow() {
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, false);
        motion::set_enabled(&ctx, false);
        let models = vec![model_from("provider", "model", "")];
        let efforts: Vec<String> = ["none", "low", "medium", "high", "xhigh", "max"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let mut icons = IconCache::new();
        let mut search = String::new();
        let mut focus = true;
        let screen_width = 220.0_f32;
        // `show` clamps the selector to the screen minus its 28 px margin.
        let selector_width = 340.0_f32.min(screen_width - 28.0);
        for time in [0.0, 0.1] {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(screen_width, 420.0))),
                    ..Default::default()
                },
                |ui| {
                    ui.set_width(340.0);
                    show(
                        ui,
                        Palette::light(),
                        &mut icons,
                        Menu {
                            language: Language::English,
                            models: &models,
                            favorites: &BTreeMap::new(),
                            recent: &BTreeMap::new(),
                            filter: &mut Filter::default(),
                            current: None,
                            offered_efforts: &efforts,
                            tools_disabled: false,
                            current_effort: Some("max"),
                        },
                        &mut search,
                        &mut focus,
                        120.0,
                    );
                },
            );
            output.textures_delta.clear();
            for shape in &output.shapes {
                if let egui::Shape::Text(text) = &shape.shape {
                    assert!(
                        text.pos.x + text.galley.size().x <= selector_width + 1.0,
                        "{:?} overflows a {selector_width} px selector",
                        text.galley.job.text
                    );
                }
            }
        }
        let column = |index: usize| {
            ctx.read_response(Id::unique("model-effort-seg").with(("seg", index)))
                .map(|response| response.rect)
                .unwrap_or_else(|| panic!("effort column {index} was painted"))
        };
        for index in 0..efforts.len() - 1 {
            assert!(
                column(index).right() <= column(index + 1).left() + 0.01,
                "columns overlap"
            );
        }
        assert!(column(efforts.len() - 1).right() <= selector_width + 0.01);
    }
    #[test]
    fn model_names_choose_brand_marks() {
        assert_eq!(model_mark("anthropic/claude-opus-4.5", ""), Some("claude"));
        assert_eq!(model_mark("openai/gpt-4o", ""), Some("openai"));
        assert_eq!(model_mark("vendor/GPT4o-mini", ""), Some("openai"));
        assert_eq!(model_mark("openai/claude", ""), Some("claude"));
        assert_eq!(model_mark("gptish", ""), None);
        assert_eq!(model_mark("o3-mini", ""), Some("openai"));
        assert_eq!(model_mark("qwen3-32b", ""), Some("qwen"));
        assert_eq!(model_mark("deepseek-chat", ""), Some("deepseek"));
        assert_eq!(model_mark("google/gemini-2.5-pro", ""), Some("gemini"));
        assert_eq!(model_mark("unknown-model", "Mystery"), None);
    }

    #[test]
    fn incremental_favorites_match_a_fresh_sort_across_connections_and_searches() {
        let models = [
            model_from("a", "one", ""),
            model_from("a", "two", ""),
            model_from("b", "one", ""),
            model_from("b", "two", ""),
        ];
        let ctx = egui::Context::default();
        let recent = BTreeMap::from([("b".into(), vec!["two".into()])]);
        let mut favorites = BTreeMap::new();
        let mut filter = Filter::default();
        filter.refresh("", &models, &favorites, &recent);
        for (provider, ids, index) in [
            ("a", vec!["two"], 1),
            ("b", vec!["two"], 3),
            ("a", vec!["two", "one"], 0),
            ("b", vec!["two", "one"], 2),
            ("a", vec!["one"], 1),
        ] {
            favorites.insert(provider.into(), ids.into_iter().map(String::from).collect());
            filter.favorite_changed(&ctx, index, &models, &favorites, &recent);
            let mut expected = Filter::default();
            expected.refresh("", &models, &favorites, &recent);
            assert!(
                filter
                    .rows
                    .iter()
                    .map(Row::rank)
                    .eq(expected.rows.iter().map(Row::rank))
            );
        }
        filter.refresh("two", &models, &favorites, &recent);
        assert!(filter.reorder.is_none());
        assert!(filter.rows.iter().map(|row| row.index).eq([3, 1]));
    }

    #[cfg(feature = "fiatlux")]
    #[test]
    fn fiatlux_catalogue_has_a_dedicated_searchable_group() {
        let provider = crate::gui::app::local_models::LOCAL;
        let mut local = model_from(provider, "C:/local/q.gguf", "Qwen4");
        local.service_name = "Q4_K_M".into();
        let models = [model_from("remote", "other", "Other"), local];
        let empty = BTreeMap::new();
        let mut filter = Filter::default();
        filter.refresh("", &models, &empty, &empty);
        assert_eq!((filter.rows[0].group, filter.rows[1].group), (2, 3));
        for query in ["Fiatlux", "q4_k_m", "Qwen4"] {
            filter.refresh(query, &models, &empty, &empty);
            assert_eq!(filter.rows.len(), 1);
            assert_eq!(filter.rows[0].group, 3);
            assert_eq!(HEADINGS[3], ("Fiatlux", "Fiatlux"));
            let ctx = egui::Context::default();
            let favorite = BTreeMap::from([(provider.into(), vec![models[1].model_id.clone()])]);
            filter.favorite_changed(&ctx, 1, &models, &favorite, &empty);
            assert_eq!(filter.rows[0].group, 0);
            filter.favorite_changed(&ctx, 1, &models, &empty, &empty);
            assert_eq!(filter.rows[0].group, 3);
        }
    }

    #[test]
    fn favorites_and_recent_order_before_the_catalogue() {
        let models = vec![
            model_from("anthropic", "one", ""),
            model_from("openrouter", "two", ""),
            model_from("openrouter", "three", ""),
            model_from("openrouter", "four", ""),
        ];
        let favorites = BTreeMap::from([("openrouter".to_owned(), vec!["four".to_owned(), "three".to_owned()])]);
        let recent = BTreeMap::from([("openrouter".to_owned(), vec!["two".to_owned(), "four".to_owned()])]);
        let mut filter = Filter::default();
        filter.refresh("", &models, &favorites, &recent);
        assert!(
            filter
                .rows
                .iter()
                .map(Row::rank)
                .eq([(0, 0, 3), (0, 1, 2), (1, 0, 1), (2, 0, 0)])
        );
        filter.refresh("THrEe", &models, &favorites, &recent);
        assert!(filter.rows.iter().map(Row::rank).eq([(0, 1, 2)]));
        filter.favorite_changed(&egui::Context::default(), 2, &models, &BTreeMap::new(), &recent);
        assert!(filter.rows.iter().map(Row::rank).eq([(2, 2, 2)]));
    }
}
