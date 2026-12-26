//! The composer's model menu: search, the connected catalogue, and the model's reasoning effort.
//! It opens above the chip and returns at most one choice to the window.

use std::collections::BTreeMap;

use barehand_ui::fonts;
use barehand_ui::icons::{GlyphStyle, IconCache};
use barehand_ui::theme::Palette;
use barehand_ui::widgets::paint_galley_midline_centered;
use barehand_ui::widgets::{SegFit, SegMetrics, SegOption, layout_text, line, paint_segmented, truncated_line};
use barehand_ui::{motion, theme};
use egui::{Color32, CursorIcon, FontId, Frame, Id, Key, Margin, Pos2, Rect, ScrollArea, Sense, TextEdit, Ui, Vec2};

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
    /// Effort levels this model lists, empty when its provider decides.
    pub efforts: Vec<String>,
}

impl PickerModel {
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
    MARKS.iter().find_map(|(needle, mark)| {
        // Model ids can contain dozens of words and every row lays out a few marks each frame, so
        // match ASCII-insensitively in place instead of lowercasing every word into a fresh Vec.
        [model_id, label]
            .into_iter()
            .any(|name| {
                name.split(|ch: char| !ch.is_ascii_alphanumeric())
                    .filter(|word| !word.is_empty())
                    .any(|word| mark_word_matches(word, needle))
            })
            .then_some(*mark)
    })
}

/// Whether one ASCII word names `needle`, or is `needle` followed only by digits (for example
/// `qwen3` or `gpt4o`). `word` comes from a split on non-ASCII-alphanumeric characters.
fn mark_word_matches(word: &str, needle: &str) -> bool {
    word.eq_ignore_ascii_case(needle)
        || (needle.len() >= 3
            && word.len() >= needle.len()
            && word[..needle.len()].eq_ignore_ascii_case(needle)
            && word.as_bytes()[needle.len()..].iter().all(u8::is_ascii_digit))
}

fn model_position(list: &BTreeMap<String, Vec<String>>, model: &PickerModel) -> Option<usize> {
    list.get(&model.provider)
        .and_then(|ids| ids.iter().position(|id| id == &model.model_id))
}

fn model_is_favorite(model: &PickerModel, favorites: &BTreeMap<String, Vec<String>>) -> bool {
    model_position(favorites, model).is_some()
}

fn model_is_recent(model: &PickerModel, recent: &BTreeMap<String, Vec<String>>) -> bool {
    model_position(recent, model).is_some()
}

fn model_group(
    model: &PickerModel,
    favorites: &BTreeMap<String, Vec<String>>,
    recent: &BTreeMap<String, Vec<String>>,
) -> &'static str {
    if model_is_favorite(model, favorites) {
        "Favorites"
    } else if model_is_recent(model, recent) {
        "Recent"
    } else {
        "All models"
    }
}

/// Favorites in starred order, then recent models in use order, then the catalogue's order.
fn picker_order(
    models: &[PickerModel],
    favorites: &BTreeMap<String, Vec<String>>,
    recent: &BTreeMap<String, Vec<String>>,
) -> Vec<usize> {
    let mut ordered: Vec<usize> = (0..models.len()).collect();
    ordered.sort_by_cached_key(|&index| {
        let model = &models[index];
        if let Some(position) = model_position(favorites, model) {
            (0usize, position)
        } else if let Some(position) = model_position(recent, model) {
            (1usize, position)
        } else {
            (2usize, index)
        }
    });
    ordered
}

/// What the picker asks the window to change.
#[derive(Clone, Debug)]
pub enum PickerChoice {
    /// Select one of the slice indices passed in.
    Model(usize),
    /// Select one effort id offered by the current model.
    Effort(String),
    /// Use a model id that is not in the connection's catalogue.
    Custom(String),
    /// Add or remove one listed model from its connection's favourites.
    ToggleFavorite(usize),
}

/// Paint the menu contents. `current` is the effective model's `(provider, model id)`.
#[allow(clippy::too_many_arguments)]
pub fn show(
    ui: &mut Ui,
    palette: Palette,
    icons: &mut IconCache,
    models: &[PickerModel],
    favorites: &BTreeMap<String, Vec<String>>,
    recent: &BTreeMap<String, Vec<String>>,
    can_custom: bool,
    current: Option<(&str, &str)>,
    offered_efforts: &[String],
    current_effort: Option<&str>,
    search: &mut String,
    focus_search: &mut bool,
    list_max_height: f32,
) -> Option<PickerChoice> {
    let screen = ui.ctx().input(|input| input.viewport_rect());
    let mut bounds = ui.available_rect_before_wrap();
    bounds.max.x = bounds.min.x + bounds.width().min((screen.width() - 28.0).max(0.0));
    // Fresh child: parent minimum width cannot be shrunk in place.
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(bounds)
            .layout(egui::Layout::top_down(egui::Align::Min)),
        |ui| {
            show_contents(
                ui,
                palette,
                icons,
                models,
                favorites,
                recent,
                can_custom,
                current,
                offered_efforts,
                current_effort,
                search,
                focus_search,
                list_max_height,
            )
        },
    )
    .inner
}

#[allow(clippy::too_many_arguments)]
fn show_contents(
    ui: &mut Ui,
    palette: Palette,
    icons: &mut IconCache,
    models: &[PickerModel],
    favorites: &BTreeMap<String, Vec<String>>,
    recent: &BTreeMap<String, Vec<String>>,
    can_custom: bool,
    current: Option<(&str, &str)>,
    offered_efforts: &[String],
    current_effort: Option<&str>,
    search: &mut String,
    focus_search: &mut bool,
    list_max_height: f32,
) -> Option<PickerChoice> {
    let screen = ui.ctx().input(|input| input.viewport_rect());
    ui.set_width(ui.available_width());
    let entrance = ui.scope_id().with("enter");
    ui.multiply_opacity(motion::appear(ui.ctx(), entrance));
    ui.spacing_mut().item_spacing.y = 0.0;
    let search_id = ui.make_persistent_id("model-picker-search");
    let prior_focus = ui.memory(|memory| memory.has_focus(search_id));
    let list_keys = *focus_search || prior_focus || ui.memory(|memory| memory.focused().is_none());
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
    if *focus_search {
        ui.memory_mut(|memory| memory.request_focus(search_id));
    }
    let search_response = ui.add_sized(
        [ui.available_width(), 36.0],
        TextEdit::singleline(search)
            .id(search_id)
            .hint_text("Search models")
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
    if *focus_search {
        search_response.request_focus();
    }
    ui.add_space(4.0);

    let typed = search.trim().to_owned();
    let query = typed.to_lowercase();
    let ordered = picker_order(models, favorites, recent);
    let visible: Vec<usize> = ordered
        .into_iter()
        .filter(|&index| {
            let model = &models[index];
            query.is_empty()
                || model.display_name().to_lowercase().contains(&query)
                || model.model_id.to_lowercase().contains(&query)
                || model.service_name.to_lowercase().contains(&query)
        })
        .collect();
    let custom = can_custom && !typed.is_empty() && visible.is_empty();
    let selection_id = ui.scope_id().with("selection");
    let frame = ui.ctx().cumulative_frame_nr();
    let previous = ui.ctx().data_mut(|data| data.get_temp::<(u64, usize)>(selection_id));
    let first_frame = previous.is_none_or(|(last, _)| frame > last.saturating_add(1) || frame < last);
    let count = if custom { 1 } else { visible.len() };
    let mut selected = if first_frame {
        visible
            .iter()
            .position(|&index| {
                current.is_some_and(|(provider, id)| models[index].provider == provider && models[index].model_id == id)
            })
            .unwrap_or(0)
    } else {
        previous.unwrap().1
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
    let mut chosen = if enter && count > 0 {
        Some(if custom {
            PickerChoice::Custom(typed.clone())
        } else {
            PickerChoice::Model(visible[selected])
        })
    } else {
        None
    };
    if visible.is_empty() && !custom {
        let text = if query.is_empty() {
            "No models available."
        } else {
            "No models match."
        };
        let galley = layout_text(
            ui.ctx(),
            text,
            FontId::new(13.0, fonts::regular()),
            palette.muted,
            (ui.available_width() - 20.0).max(20.0),
            Some(18.0),
        );
        let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), galley.size().y + 20.0), Sense::hover());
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
                    let (heading, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 26.0), Sense::hover());
                    let heading_galley = line(
                        ui.ctx(),
                        "All models",
                        FontId::new(11.0, fonts::named(fonts::SEMIBOLD)),
                        palette.faint,
                    );
                    ui.painter().galley(
                        Pos2::new(
                            heading.left() + 10.0,
                            barehand_ui::widgets::text_band_centered_top(&heading_galley, 0.0, heading.center().y).y,
                        ),
                        heading_galley,
                        Color32::PLACEHOLDER,
                    );
                    let (row, response) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 30.0), Sense::click());
                    let emphasis = motion::row_hover(ui.ctx(), response.id.with("hover"), true);
                    ui.painter()
                        .rect_filled(row, 7.0, Color32::TRANSPARENT.lerp_to_gamma(palette.hover, emphasis));
                    let label = format!("Use “{typed}”");
                    let font = FontId::new(13.0, fonts::regular());
                    let galley = truncated_line(ui.ctx(), &label, font, palette.ink, (row.width() - 20.0).max(0.0));

                    paint_galley_midline_centered(ui.painter(), row.left() + 10.0, row.center().y, galley);
                    if response.clicked() {
                        chosen = Some(PickerChoice::Custom(typed.clone()));
                    }
                    response.on_hover_cursor(CursorIcon::PointingHand);
                } else {
                    let mut section = "";
                    for (position, index) in visible.into_iter().enumerate() {
                        let model = &models[index];
                        let group = model_group(model, favorites, recent);
                        let is_favorite = model_is_favorite(model, favorites);
                        let is_current = current.is_some_and(|(provider, model_id)| {
                            provider == model.provider && model_id == model.model_id
                        });
                        if group != section {
                            let (heading, _) =
                                ui.allocate_exact_size(Vec2::new(ui.available_width(), 26.0), Sense::hover());
                            let heading_galley = line(
                                ui.ctx(),
                                group,
                                FontId::new(11.0, fonts::named(fonts::SEMIBOLD)),
                                palette.faint,
                            );
                            ui.painter().galley(
                                Pos2::new(
                                    heading.left() + 10.0,
                                    barehand_ui::widgets::text_band_centered_top(
                                        &heading_galley,
                                        0.0,
                                        heading.center().y,
                                    )
                                    .y,
                                ),
                                heading_galley,
                                Color32::PLACEHOLDER,
                            );
                            section = group;
                        }
                        let (row, response) =
                            ui.allocate_exact_size(Vec2::new(ui.available_width(), 30.0), Sense::click());
                        if !scroll_selection && pointer_moved && response.hovered() {
                            selected = position;
                        }
                        if scroll_selection && selected == position {
                            response.scroll_to_me_animation(None, egui::style::ScrollAnimation::none());
                        }
                        if !ui.is_rect_visible(row) {
                            continue;
                        }
                        let emphasis = motion::row_hover(
                            ui.ctx(),
                            response.id.with("hover"),
                            selected == position || response.hovered(),
                        );
                        ui.painter()
                            .rect_filled(row, 7.0, Color32::TRANSPARENT.lerp_to_gamma(palette.hover, emphasis));
                        let star_rect =
                            Rect::from_center_size(Pos2::new(row.right() - 18.0, row.center().y), Vec2::splat(16.0));
                        let star_response = ui.interact(
                            star_rect,
                            Id::unique(("model-star", model.provider.as_str(), model.model_id.as_str())),
                            Sense::click(),
                        );
                        let star_clicked = star_response.clicked();
                        let star_hovered = star_response.hovered();
                        let name_family = if is_current {
                            fonts::named(fonts::SEMIBOLD)
                        } else {
                            fonts::regular()
                        };
                        let name_font = FontId::new(13.0, name_family);
                        let source_font = FontId::new(11.5, fonts::regular());
                        let source_galley = truncated_line(
                            ui.ctx(),
                            &model.service_name,
                            source_font,
                            palette.faint,
                            (row.width() * 0.34).min((row.width() - 88.0).max(0.0)),
                        );
                        let source_right = star_rect.left() - 8.0;
                        let source_x = source_right - source_galley.size().x;
                        let icon_rect =
                            Rect::from_center_size(Pos2::new(row.left() + 18.0, row.center().y), Vec2::splat(16.0));
                        let name_x = row.left() + 32.0;
                        let check_width = if is_current { 18.0 } else { 0.0 };
                        let name_width = (source_x - 8.0 - name_x - check_width).max(0.0);
                        let name_galley =
                            truncated_line(ui.ctx(), model.display_name(), name_font, palette.ink, name_width);
                        let name_size = name_galley.size();
                        let painter = &ui.painter().with_clip_rect(row.intersect(ui.clip_rect()));
                        let mark = model_mark(&model.model_id, &model.label)
                            .map(|mark| (mark, palette.ink))
                            .or_else(|| super::service_mark(&model.provider, &palette));
                        if let Some((mark, color)) = mark {
                            icons.paint_mark(ui.ctx(), painter, mark, icon_rect, color);
                        } else {
                            painter.rect_filled(icon_rect, 5.0, palette.fill);
                            let initial = model
                                .service_name
                                .chars()
                                .find(|ch| !ch.is_whitespace())
                                .map(|ch| ch.to_uppercase().collect::<String>())
                                .unwrap_or_else(|| "?".to_owned());
                            let initial_galley = line(
                                ui.ctx(),
                                &initial,
                                FontId::new(10.5, fonts::named(fonts::SEMIBOLD)),
                                palette.muted,
                            );
                            painter.galley(
                                Pos2::new(
                                    icon_rect.center().x - initial_galley.size().x * 0.5,
                                    icon_rect.center().y - initial_galley.size().y * 0.5,
                                ),
                                initial_galley,
                                Color32::PLACEHOLDER,
                            );
                        }
                        paint_galley_midline_centered(painter, name_x, row.center().y, name_galley);
                        if is_current {
                            icons.paint(
                                ui.ctx(),
                                painter,
                                "check",
                                Rect::from_center_size(
                                    Pos2::new(name_x + name_size.x + 10.0, row.center().y),
                                    Vec2::splat(14.0),
                                ),
                                palette.ok,
                            );
                        }
                        paint_galley_midline_centered(painter, source_x, row.center().y, source_galley);
                        if is_favorite || response.hovered() || is_current || star_hovered {
                            icons.paint_styled(
                                ui.ctx(),
                                painter,
                                "star",
                                star_rect,
                                if is_favorite { palette.amber } else { palette.faint },
                                GlyphStyle {
                                    fill: is_favorite,
                                    ..Default::default()
                                },
                            );
                        }
                        if star_clicked {
                            chosen = Some(PickerChoice::ToggleFavorite(index));
                        } else if response.clicked() {
                            chosen = Some(PickerChoice::Model(index));
                        }
                        star_response.on_hover_cursor(CursorIcon::PointingHand);
                        response.on_hover_cursor(CursorIcon::PointingHand);
                    }
                }
            });
    }

    ui.add_space(4.0);
    let (separator, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
    ui.painter().rect_filled(separator, 0.0, palette.hair);
    ui.add_space(6.0);
    let label_galley = line(
        ui.ctx(),
        "Reasoning effort",
        FontId::new(12.0, fonts::regular()),
        palette.muted,
    );
    let label_height = label_galley.size().y;
    let (label, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), label_height), Sense::hover());
    ui.painter().galley(
        Pos2::new(label.left() + 6.0, label.top()),
        label_galley,
        Color32::PLACEHOLDER,
    );
    ui.add_space(6.0);
    if offered_efforts.is_empty() {
        let (track, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 28.0), Sense::hover());
        ui.painter().rect_filled(track, 9.0, palette.fill);
        let note = line(
            ui.ctx(),
            "Set by the model",
            FontId::new(12.0, fonts::regular()),
            palette.muted,
        );
        ui.painter().galley(
            barehand_ui::widgets::text_band_centered_top(&note, track.left() + 8.0, track.center().y),
            note,
            Color32::PLACEHOLDER,
        );
    } else {
        // The exact Settings segmented pill: shared track, sliding inner plate, optical baseline
        // and cubic-bezier selection motion. This block is the picker's one full-width control:
        // the segments share the whole selector width instead of hugging their labels.
        let metrics = SegMetrics::compact();
        // Format labels once into owned strings and borrow them for the segmented control.
        let labels: Vec<String> = offered_efforts
            .iter()
            .map(|effort| super::effort_label(effort, offered_efforts))
            .collect();
        let options: Vec<SegOption<'_>> = labels
            .iter()
            .map(|label| SegOption {
                label: label.as_str(),
                glyph: None,
            })
            .collect();
        let selected = current_effort
            .and_then(|current| offered_efforts.iter().position(|effort| effort == current))
            .unwrap_or(usize::MAX);
        let available = ui.available_width();
        let height = 28.0_f32;
        let (slot, _) = ui.allocate_exact_size(Vec2::new(available.max(1.0), height), Sense::hover());

        if let Some(index) = paint_segmented(
            ui,
            slot,
            &options,
            selected,
            metrics,
            palette,
            Id::unique("model-effort-seg"),
            Some(icons),
            SegFit::Fill,
        ) && let Some(effort) = offered_efforts.get(index)
        {
            chosen = Some(PickerChoice::Effort(effort.clone()));
        }
    }
    ui.add_space(2.0);
    // The popup owns its layer, so the frame and shadow arrive with the contents.
    motion::Entrance::swift(entrance).pop_layer(ui.ctx(), ui.layer_id(), ui.min_rect().right_bottom());
    ui.ctx()
        .data_mut(|data| data.insert_temp(selection_id, (frame, selected)));
    chosen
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
            efforts: Vec::new(),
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
                        &models,
                        &BTreeMap::new(),
                        &BTreeMap::new(),
                        true,
                        None,
                        &[],
                        None,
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
            output.textures_delta.clear();
            (choice, position)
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
        assert!(
            matches!(frame(0.7, vec![key(Key::Enter)]).0, Some(PickerChoice::Custom(id)) if id == "not-in-catalogue")
        );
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
                        &models,
                        &BTreeMap::new(),
                        &BTreeMap::new(),
                        false,
                        None,
                        &efforts,
                        Some("max"),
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
            output.textures_delta.clear();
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
        assert!(
            first.left() <= 8.0,
            "the effort block starts at the selector's left edge: {first:?}"
        );
        assert!(
            selector_width - last.right() <= 8.0,
            "the effort block reaches the selector's right edge: {last:?} in {selector_width}"
        );
        assert!(last.right() - first.left() >= selector_width - 16.0);
        for pair in (0..efforts.len() - 1).map(|index| (column(index), column(index + 1))) {
            assert!(pair.0.right() <= pair.1.left(), "effort columns never overlap");
        }
        assert!(matches!(
            frame(0.3, Some(star_id)),
            Some(PickerChoice::ToggleFavorite(0))
        ));
        assert!(matches!(frame(0.4, Some(effort_id)), Some(PickerChoice::Effort(id)) if id == "max"));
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
                        &models,
                        &BTreeMap::new(),
                        &BTreeMap::new(),
                        false,
                        None,
                        &efforts,
                        Some("max"),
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
        assert_eq!(model_mark("o3-mini", ""), Some("openai"));
        assert_eq!(model_mark("qwen3-32b", ""), Some("qwen"));
        assert_eq!(model_mark("deepseek-chat", ""), Some("deepseek"));
        assert_eq!(model_mark("google/gemini-2.5-pro", ""), Some("gemini"));
        assert_eq!(model_mark("unknown-model", "Mystery"), None);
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
        assert_eq!(picker_order(&models, &favorites, &recent), vec![3, 2, 1, 0]);
        assert_eq!(model_group(&models[3], &favorites, &recent), "Favorites");
        assert_eq!(model_group(&models[1], &favorites, &recent), "Recent");
        assert_eq!(model_group(&models[0], &favorites, &recent), "All models");
        assert!(model_is_favorite(&models[3], &favorites));
        assert!(model_is_recent(&models[1], &recent));
    }
}
