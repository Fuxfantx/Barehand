//! Usage, workspaces, trash and about. These pages are children of the settings sheet so they can
//! share its row, button and type helpers.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::mpsc::TryRecvError;

use crate::format_count;
use crate::gui::background::Worker;
use crate::gui::storage::{self, Change, WorkspaceItem, WorkspaceOpen};
use barehand_core::models::{ConnectionConfig, SERVICES};
use barehand_core::session::{RunState, SessionMeta, SessionStore, load_run_state, recover_run_state};
use barehand_core::time::{civil_from_days, days_from_civil, now_unix};
use barehand_ui::brand::MARK_ASPECT;
use barehand_ui::fonts;
use barehand_ui::theme::Palette;
use barehand_ui::widgets;
use egui::{Color32, Context, FontId, Id, Order, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, Vec2};

use crate::gui::i18n::t;
use crate::plan_limits::{PlanLimit, PlanLimitState, RateWindow};
use barehand_core::config::Language;

use super::{
    App, ButtonKind, CARD_RADIUS, CONTROL_HEIGHT, ROW_MIN, ROW_PAD_X, RowSpec, SectionLead, SegControl, SegMetrics,
    SettingsState, UsagePeriod, allocate_run, button_at, button_at_enabled, button_width, control_rect, draw_rows,
    empty_card, layout_text, section_head, seg_at, seg_width, select_at, text_input_at, text_segment,
};

/// Every settings card anchors its button row to the same inner-footer line, so wrapped text or an
/// inline error can never push the buttons over the page content below the card.
fn card_footer_top(card: Rect, pad: f32, button_h: f32) -> f32 {
    card.bottom() - pad - button_h
}

/// Keep workspace and Trash confirmations in step with the other sheet dialogs.
const CONFIRMATION_WIDTH: f32 = 560.0;
const CONFIRMATION_PAD: f32 = 20.0;
const CONFIRMATION_TITLE_FONT: f32 = 15.5;
const CONFIRMATION_TITLE_LINE: f32 = CONFIRMATION_TITLE_FONT * 1.4;

/// Show a card body as a Rename-style modal. The body is laid out in a centred, auto-sized Area on
/// top of a dimmed interactable backdrop, so its own card becomes the popup panel.
fn confirmation_popup<T>(ctx: &Context, id: &str, body: impl FnOnce(&mut Ui) -> T) -> (T, bool) {
    let screen = ctx.content_rect();
    let mut backdrop_clicked = false;
    let opacity = barehand_ui::motion::appear(ctx, Id::unique((id, "enter")));
    egui::Area::new(Id::unique((id, "backdrop-area")))
        .fade_in(false)
        .order(Order::Foreground)
        .fixed_pos(screen.min)
        .interactable(true)
        .show(ctx, |ui| {
            ui.multiply_opacity(opacity);
            let _ = ui.allocate_exact_size(screen.size(), Sense::hover());
            ui.painter()
                .rect_filled(screen, 0.0, Color32::from_rgba_unmultiplied(10, 10, 14, 102));
            let backdrop = ui.interact(screen, Id::unique((id, "backdrop")), Sense::click());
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
            barehand_ui::motion::Entrance::swift(Id::unique((id, "enter"))).dialog_layer(
                ctx,
                ui.layer_id(),
                ui.min_rect().center(),
            );
            inner
        });
    let escape = ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
    let outside = backdrop_clicked
        && !ctx
            .pointer_interact_pos()
            .is_some_and(|position| shown.response.rect.contains(position));
    (shown.inner, escape || outside)
}

/// The window a form popup opens in: its area, inner width and body maximum height.
#[derive(Clone, Copy)]
pub(super) struct PopupFrame {
    pub(super) area: Rect,
    pub(super) width: f32,
    pub(super) body_max_height: f32,
}

/// Centred form window in the Rename surface style. The body gets a 20 px inner margin and the
/// caller passes the matching inner width.
pub(super) fn form_popup<T>(
    ctx: &Context,
    id: &str,
    frame: PopupFrame,
    palette: Palette,
    dark: bool,
    body: impl FnOnce(&mut Ui, f32) -> T,
) -> (T, bool) {
    let PopupFrame {
        area,
        width,
        body_max_height,
    } = frame;
    let screen = area;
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
            let _ = ui.allocate_exact_size(screen.size(), Sense::hover());
            ui.painter()
                .rect_filled(screen, 0.0, Color32::from_rgba_unmultiplied(10, 10, 14, 102));
            let backdrop = ui.interact(screen, Id::unique((id, "backdrop")), Sense::click());
            backdrop_clicked = backdrop.clicked();
        });
    // The panel lives in the captured foreground order so a closed form replays its last frame
    // while fading, instead of vanishing while its backdrop is still animating. It is painted
    // after the settings sheet and stays below any Tooltip popup opened inside the form.
    let shown = egui::Area::new(Id::unique((id, "panel-area")))
        .fade_in(false)
        .order(Order::Foreground)
        .pivot(egui::Align2::CENTER_CENTER)
        .fixed_pos(screen.center())
        .interactable(true)
        .show(ctx, |ui| {
            ui.multiply_opacity(opacity);
            ui.set_width(width);
            ui.set_max_height((screen.height() - 24.0).max(0.0));
            let panel = egui::Frame::new()
                .fill(palette.raised)
                .stroke(Stroke::new(1.0, palette.hair))
                .corner_radius(14.0)
                .inner_margin(20.0)
                .shadow(barehand_ui::theme::panel_shadow(dark))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    body(ui, body_max_height)
                })
                .inner;
            // Forms are dialogs too: arrive on the shared dialog curve (rise + scale from centre)
            // while the remembered foreground exit replay handles departure.
            entrance.dialog_layer(ctx, ui.layer_id(), ui.min_rect().center());
            panel
        });
    let escape = ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
    let outside = backdrop_clicked
        && !ctx
            .pointer_interact_pos()
            .is_some_and(|position| shown.response.rect.contains(position));
    (shown.inner, escape || outside)
}

/// The service whose usage the page opens on: the open conversation's, otherwise the one a new
/// conversation would use.
pub(super) fn default_usage_service(app: &App) -> String {
    current_usage_service(app, &usage_configured_ids(app))
}

fn current_usage_service(app: &App, configured: &BTreeSet<String>) -> String {
    if !app.view_new
        && let Some(provider) = app.current_meta().and_then(|meta| meta.provider.as_deref())
        && configured.contains(provider.trim())
    {
        return usage_service_label(app, provider);
    }
    app.current_model()
        .and_then(|choice| {
            let provider = choice.reference.provider;
            configured
                .contains(provider.as_str())
                .then(|| usage_service_label(app, &provider))
        })
        .unwrap_or_default()
}

/// The custom profile's name in the Usage filter: its saved label, else the Custom API service
/// name. Returns `None` for a provider that is not a Custom API connection.
fn usage_custom_connection_label(app: &App, provider: &str) -> Option<String> {
    let config = app.cfg.connections.get(provider);
    let custom = config.is_some_and(|config| config.service_id(provider) == "custom")
        || app
            .connections
            .iter()
            .any(|connection| connection.id == provider && connection.service.id == "custom")
        || provider == "custom";
    if !custom {
        return None;
    }
    config
        .and_then(|config| config.label.as_deref())
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            SERVICES
                .iter()
                .find(|service| service.id == "custom")
                .map(|service| service.name.to_owned())
        })
}

/// The service label the usage page groups a session by.
fn usage_service_label(app: &App, provider: &str) -> String {
    usage_service_label_with(provider, |id| usage_custom_connection_label(app, id))
}

fn usage_service_label_with(provider: &str, custom_label: impl Fn(&str) -> Option<String>) -> String {
    let provider = provider.trim();
    if provider.is_empty() {
        return String::new();
    }
    if let Some(label) = custom_label(provider) {
        return label;
    }
    match provider {
        "chatgpt" => "ChatGPT plan".to_owned(),
        "copilot" => "GitHub Copilot".to_owned(),
        "custom" => "Custom API".to_owned(),
        "bedrock" => "Amazon Bedrock".to_owned(),
        "bedrock-openai" => "Bedrock (OpenAI API)".to_owned(),
        "azure-openai" => "Azure OpenAI".to_owned(),
        "azure-claude" => "Azure Foundry Claude".to_owned(),
        // Retired provider id, kept so old conversations still group readably.
        "openai" => "OpenAI API".to_owned(),
        _ => SERVICES
            .iter()
            .find(|service| service.id == provider)
            .map(|service| {
                if service.name.contains("API") {
                    service.name.to_owned()
                } else {
                    format!("{} API", service.name)
                }
            })
            .unwrap_or_else(|| {
                // A removed Custom API profile is still referenced by old conversations; group
                // those under the service name instead of showing a raw `custom-N` id.
                if provider.starts_with("custom-") {
                    "Custom API".to_owned()
                } else {
                    provider.to_owned()
                }
            }),
    }
}

fn usage_matches_service_with(
    provider: Option<&str>,
    service: &str,
    custom_label: impl Fn(&str) -> Option<String>,
) -> bool {
    if service.is_empty() {
        return true;
    }
    let Some(provider) = provider else {
        return false;
    };
    let label = usage_service_label_with(provider, custom_label);
    !label.is_empty() && label == service
}

/// Replace a filter label that a rename or profile removal made unavailable. The open
/// conversation's label is the natural fallback; otherwise the page shows all services.
fn reconcile_usage_selection(selected: &mut String, available: impl Fn(&str) -> bool, current: &str) -> bool {
    if selected.is_empty() || available(selected) {
        return false;
    }
    let fallback = if available(current) { current } else { "" };
    if selected == fallback {
        return false;
    }
    *selected = fallback.to_owned();
    true
}

/// The service labels the Usage filter may offer: the ones the person still has a connection for.
/// A conversation's provider id names that connection; a removed profile or service must not stay
/// selectable just because old conversations still mention it. Built-in services reachable from
/// the environment count as configured too, so a key set outside Settings stays filterable.
fn usage_configured_labels(
    configured: impl Iterator<Item = impl AsRef<str>>,
    custom_label: impl Fn(&str) -> Option<String>,
) -> BTreeSet<String> {
    configured
        .map(|provider| usage_service_label_with(provider.as_ref(), &custom_label))
        .filter(|label| !label.is_empty())
        .collect()
}

/// The provider ids that count as configured right now: every saved profile plus every resolved
/// connection that is ready to be called. This is the Usage filter's only source of options.
fn usage_configured_providers<'a>(
    connections: &'a BTreeMap<String, ConnectionConfig>,
    resolved: impl Iterator<Item = &'a str>,
) -> BTreeSet<String> {
    let mut providers: BTreeSet<_> = connections.keys().cloned().collect();
    providers.extend(resolved.filter(|id| !connections.contains_key(*id)).map(str::to_owned));
    providers
}

/// Provider ids that are still configured or reachable in this installation right now.
/// Conversations remember the provider they used, so historical records whose profile was
/// deleted must be filtered against this set rather than by label alone.
fn usage_configured_ids(app: &App) -> BTreeSet<String> {
    usage_configured_providers(
        &app.cfg.connections,
        app.connections
            .iter()
            .filter(|connection| connection.connected)
            .map(|connection| connection.id.as_str()),
    )
}

/// Whether a recorded session belongs in the Usage totals, chart and model breakdown.
/// Both the "All services" view and a specific service view exclude deleted providers.
fn usage_session_counted(
    provider: Option<&str>,
    service: &str,
    configured: &BTreeSet<String>,
    custom_label: impl Fn(&str) -> Option<String>,
) -> bool {
    let Some(id) = provider.map(str::trim).filter(|id| configured.contains(*id)) else {
        return false;
    };
    usage_matches_service_with(Some(id), service, custom_label)
}

fn draw_usage_service_filter(
    language: Language,
    ui: &mut Ui,
    state: &mut SettingsState,
    width: f32,
    palette: Palette,
    configured: &BTreeSet<String>,
    current: &str,
) {
    // Reconcile before hiding the filter: removing the last profile must clear its label too.
    reconcile_usage_selection(&mut state.usage_service, |label| configured.contains(label), current);
    if configured.is_empty() {
        return;
    }
    let all_label = t(language, "All services", "所有服务");
    let mut labels = Vec::with_capacity(configured.len() + 1);
    labels.push(all_label);
    if configured.contains(current) {
        labels.push(current);
    }
    labels.extend(configured.iter().map(String::as_str).filter(|label| *label != current));
    let selected = if state.usage_service.is_empty() {
        all_label
    } else {
        &state.usage_service
    };
    let label = layout_text(
        ui.ctx(),
        t(language, "Service", "服务"),
        FontId::new(13.0, fonts::regular()),
        palette.muted,
        width,
        Some(13.0 * 1.55),
    );
    let preferred = (width * 0.55).clamp(140.0, 220.0);
    let stacked = preferred + label.size().x + 10.0 > width;
    let combo_width = if stacked { width } else { preferred };
    let row_h = CONTROL_HEIGHT + if stacked { label.size().y + 6.0 } else { 0.0 };
    let (row, _) = ui.allocate_exact_size(Vec2::new(width, row_h), Sense::hover());
    let combo = Rect::from_min_size(
        Pos2::new(row.right() - combo_width, row.bottom() - CONTROL_HEIGHT),
        Vec2::new(combo_width, CONTROL_HEIGHT),
    );
    let axis = if stacked {
        row.top() + label.size().y * 0.5
    } else {
        row.center().y
    };
    widgets::paint_galley_text_band_centered(ui.painter(), row.left(), axis, label);
    if let Some(index) = select_at(ui, combo, "settings-usage-service", selected, &labels, palette) {
        state.usage_service = if index == 0 {
            String::new()
        } else {
            labels[index].to_owned()
        };
    }
    ui.add_space(18.0);
}

fn draw_usage_limits(
    language: Language,
    ui: &mut Ui,
    state: &mut SettingsState,
    width: f32,
    now: f64,
    palette: Palette,
    configured_labels: &BTreeSet<String>,
) {
    let Some(limit) = state.usage_limits.result.as_ref() else {
        return;
    };
    if !configured_labels.contains(&limit.service)
        || (!state.usage_service.is_empty() && state.usage_service != limit.service)
    {
        return;
    }
    let heading = layout_text(
        ui.ctx(),
        t(language, "Plan limits", "套餐额度"),
        FontId::new(14.0, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
        width,
        Some(19.6),
    );
    let (heading_rect, _) = ui.allocate_exact_size(Vec2::new(width, heading.size().y), Sense::hover());
    ui.painter().galley(heading_rect.min, heading, Color32::PLACEHOLDER);
    ui.add_space(8.0);
    let refresh = egui::Frame::new()
        .fill(palette.raised)
        .stroke(Stroke::new(1.0, palette.hair))
        .corner_radius(CARD_RADIUS)
        .inner_margin(egui::Margin {
            left: 24,
            right: 24,
            top: 18,
            bottom: 16,
        })
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = Vec2::ZERO;
            let inner_width = ui.available_width();
            ui.set_width(inner_width);
            draw_usage_limit_group(
                ui,
                state.usage_limits.worker.is_some(),
                limit,
                inner_width,
                now,
                language,
                palette,
            )
        })
        .inner;
    if refresh {
        state.usage_limits.refresh(ui.ctx());
    }
    ui.add_space(18.0);
}

fn draw_usage_limit_group(
    ui: &mut Ui,
    checking: bool,
    limit: &PlanLimit,
    width: f32,
    now: f64,
    language: Language,
    palette: Palette,
) -> bool {
    draw_usage_limit_header(ui, limit, width, palette);
    let refresh = if limit.state == PlanLimitState::Ok {
        for window in &limit.windows {
            draw_usage_limit_window(ui, window, width, now, language, palette);
        }
        false
    } else {
        let hint = usage_limit_hint(limit, language);
        let hint = layout_text(
            ui.ctx(),
            &hint,
            FontId::new(13.0, fonts::regular()),
            palette.muted,
            width,
            Some(13.0 * 1.55),
        );
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, hint.size().y), Sense::hover());
        ui.painter().galley(rect.min, hint, Color32::PLACEHOLDER);
        ui.add_space(12.0);
        for command in [limit.install.as_deref(), limit.login.as_deref()].into_iter().flatten() {
            draw_plan_limit_command(ui, command, width, palette);
            ui.add_space(8.0);
        }
        draw_usage_limit_check_again(ui, checking, limit, width, language, palette)
    };
    draw_usage_limit_footer(ui, limit, width, language, palette);
    refresh
}

fn draw_usage_limit_header(ui: &mut Ui, limit: &PlanLimit, width: f32, palette: Palette) {
    let name = layout_text(
        ui.ctx(),
        &limit.name,
        FontId::new(14.0, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
        width,
        Some(19.6),
    );
    let plan = limit.plan.as_deref().filter(|s| !s.is_empty()).map(|plan| {
        layout_text(
            ui.ctx(),
            &capitalize_plan(plan),
            FontId::new(11.5, fonts::regular()),
            palette.muted,
            (width - 14.0).max(0.0),
            None,
        )
    });
    let chip = plan.as_ref().map_or(Vec2::ZERO, |g| {
        Vec2::new((g.size().x + 14.0).min(width), (g.size().y + 2.0).max(18.0))
    });
    let stacked = plan.is_some() && name.size().x + 8.0 + chip.x > width;
    let title_h = name.size().y.max(22.0);
    let row_h = if stacked {
        title_h + 4.0 + chip.y
    } else {
        title_h.max(chip.y)
    };
    let (row, _) = ui.allocate_exact_size(Vec2::new(width, row_h), Sense::hover());
    let axis = if stacked {
        row.top() + title_h * 0.5
    } else {
        row.center().y
    };
    let right = row.left() + name.size().x;
    widgets::paint_galley_text_band_centered(ui.painter(), row.left(), axis, name);
    if let Some(plan) = plan {
        let origin = if stacked {
            Pos2::new(row.left(), row.bottom() - chip.y)
        } else {
            Pos2::new(right + 8.0, axis - chip.y * 0.5)
        };
        let chip = Rect::from_min_size(origin, chip);
        ui.painter().rect_filled(chip, 9.0, palette.fill);
        widgets::paint_galley_text_band_centered(ui.painter(), chip.left() + 7.0, chip.center().y, plan);
    }
    ui.add_space(4.0);
}

fn draw_usage_limit_window(
    ui: &mut Ui,
    window: &RateWindow,
    width: f32,
    now: f64,
    language: Language,
    palette: Palette,
) {
    let left = (100.0 - window.used_percent).round().clamp(0.0, 100.0);
    let left_text = match language {
        Language::Chinese => format!("剩余 {left:.0}%"),
        Language::English => format!("{left:.0}% left"),
    };
    let label = layout_text(
        ui.ctx(),
        &left_text,
        FontId::new(13.5, fonts::regular()),
        palette.ink,
        (width - 34.0).max(0.0),
        None,
    );
    let title_width = width - label.size().x - 12.0 - 22.0 - 12.0;
    let stacked = title_width < 90.0;
    let title_width = if stacked { width } else { title_width };
    let title = layout_text(
        ui.ctx(),
        &usage_window_name(window.minutes, language),
        FontId::new(13.5, fonts::regular()),
        palette.ink,
        title_width,
        Some(19.0),
    );
    let reset = usage_reset_text(window.resets_at, now, language).map(|text| {
        layout_text(
            ui.ctx(),
            &text,
            FontId::new(12.0, fonts::regular()),
            palette.muted,
            title_width,
            Some(16.5),
        )
    });
    let reset_h = reset.as_ref().map(|galley| galley.size().y + 2.0).unwrap_or(0.0);
    let left_height = title.size().y + reset_h;
    let gauge_h = label.size().y.max(22.0);
    let content_h = if stacked {
        left_height + 6.0 + gauge_h
    } else {
        left_height.max(gauge_h)
    };
    let row_h = (content_h + 16.0).max(44.0);
    let (row, _) = ui.allocate_exact_size(Vec2::new(width, row_h), Sense::hover());
    let top = if stacked {
        row.top() + 8.0
    } else {
        row.center().y - left_height * 0.5
    };
    ui.painter()
        .galley(Pos2::new(row.left(), top), title, Color32::PLACEHOLDER);
    if let Some(reset) = reset {
        ui.painter().galley(
            Pos2::new(row.left(), top + left_height - reset.size().y),
            reset,
            Color32::PLACEHOLDER,
        );
    }
    let axis = if stacked {
        row.bottom() - 8.0 - gauge_h * 0.5
    } else {
        row.center().y
    };
    let ring_center = Pos2::new(row.right() - 11.0, axis);
    draw_usage_limit_ring(ui, ring_center, left, palette);
    widgets::paint_galley_text_band_centered(ui.painter(), ring_center.x - 11.0 - 12.0 - label.size().x, axis, label);
    ui.painter().rect_filled(
        Rect::from_min_size(Pos2::new(row.left(), row.bottom() - 1.0), Vec2::new(width, 1.0)),
        0.0,
        palette.hair,
    );
}

fn draw_usage_limit_ring(ui: &Ui, center: Pos2, left_percent: f32, palette: Palette) {
    let radius = 8.5;
    let segments = 48;
    let used = 1.0 - left_percent / 100.0;
    ui.painter()
        .circle_stroke(center, radius, Stroke::new(4.0, palette.fill_strong));
    let first = (used * segments as f32).ceil() as usize;
    let mut colored = Vec::with_capacity(segments + 1 - first);
    for index in first..=segments {
        let fraction = index as f32 / segments as f32;
        let angle = -std::f32::consts::FRAC_PI_2 + std::f32::consts::TAU * fraction;
        let point = center + Vec2::new(angle.cos(), angle.sin()) * radius;
        colored.push(point);
    }
    if colored.len() > 1 {
        ui.painter().add(egui::Shape::line(
            colored,
            Stroke::new(4.0, if left_percent <= 10.0 { palette.red } else { palette.ok }),
        ));
    }
}

fn draw_plan_limit_command(ui: &mut Ui, command: &str, width: f32, palette: Palette) {
    let command = layout_text(
        ui.ctx(),
        command,
        FontId::new(12.0, fonts::named(fonts::MONO)),
        palette.ink,
        (width - 18.0).max(40.0),
        None,
    );
    let row_h = command.size().y + 8.0;
    let (row, _) = ui.allocate_exact_size(Vec2::new(width, row_h), Sense::hover());
    let chip = Rect::from_min_size(row.min, Vec2::new((command.size().x + 18.0).min(width), row_h));
    ui.painter().rect_filled(chip, 7.0, palette.codebg);
    ui.painter()
        .rect_stroke(chip, 7.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
    ui.painter().galley(
        barehand_ui::widgets::text_band_centered_top(&command, chip.left() + 9.0, chip.center().y),
        command,
        Color32::PLACEHOLDER,
    );
}

fn draw_usage_limit_check_again(
    ui: &mut Ui,
    checking: bool,
    limit: &PlanLimit,
    width: f32,
    language: Language,
    palette: Palette,
) -> bool {
    let label = if checking {
        t(language, "Checking…", "正在检查…")
    } else {
        t(language, "Check again", "重新检查")
    };
    let label_width = button_width(ui, label, None).min(width);
    let (row, _) = ui.allocate_exact_size(Vec2::new(width, CONTROL_HEIGHT), Sense::hover());
    let rect = Rect::from_min_size(row.min, Vec2::new(label_width, CONTROL_HEIGHT));
    button_at_enabled(
        ui,
        rect,
        label,
        ButtonKind::Secondary,
        Id::unique(("usage-limit-check", limit.id.as_str())),
        palette,
        !checking,
    )
}

fn draw_usage_limit_footer(ui: &mut Ui, limit: &PlanLimit, width: f32, language: Language, palette: Palette) {
    if limit.manage.is_none() && limit.state != PlanLimitState::Ok {
        return;
    }
    ui.add_space(12.0);
    let link = limit.manage.as_deref().map(|url| {
        let text = layout_text(
            ui.ctx(),
            t(language, "Manage usage ↗", "管理用量 ↗"),
            FontId::new(12.5, fonts::regular()),
            palette.accent,
            width,
            None,
        );
        (url, text)
    });
    let link_size = link.as_ref().map_or(Vec2::ZERO, |(_, g)| g.size());
    let stacked = link.is_some() && width - link_size.x < 140.0 && limit.state == PlanLimitState::Ok;
    let report_width = if stacked || link.is_none() {
        width
    } else {
        width - link_size.x - 8.0
    };
    let reported = (limit.state == PlanLimitState::Ok).then(|| match language {
        Language::Chinese => format!("由 {} 按其登录账号报告。", limit.source),
        Language::English => format!("Reported by the {} for the account it is signed in to.", limit.source),
    });
    let reported_galley = reported.map(|text| {
        layout_text(
            ui.ctx(),
            &text,
            FontId::new(12.5, fonts::regular()),
            palette.muted,
            report_width,
            Some(19.0),
        )
    });
    let report_h = reported_galley.as_ref().map_or(0.0, |g| g.size().y);
    let height = if stacked {
        report_h + 6.0 + link_size.y
    } else {
        report_h.max(link_size.y)
    };
    let (row, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    if let Some(galley) = reported_galley {
        ui.painter()
            .galley(Pos2::new(row.left(), row.top()), galley, Color32::PLACEHOLDER);
    }
    if let Some((url, link)) = link {
        let top = if stacked {
            row.bottom() - link_size.y
        } else {
            row.center().y - link_size.y * 0.5
        };
        let link_rect = Rect::from_min_size(Pos2::new(row.right() - link_size.x, top), link_size);
        let response = ui
            .interact(
                link_rect,
                Id::unique(("usage-limit-manage", limit.id.as_str())),
                Sense::click(),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        if response.clicked() {
            let _ = barehand_platform::system::open_url(url);
        }
        ui.painter().galley(link_rect.min, link, Color32::PLACEHOLDER);
    }
}

fn usage_limit_hint(limit: &PlanLimit, language: Language) -> String {
    match limit.state {
        PlanLimitState::Missing => match language {
            Language::Chinese => format!(
                "{} 只会通过 {} 报告套餐剩余额度，而本机尚未安装它。安装并登录后即可在此查看额度。",
                limit.name, limit.source
            ),
            Language::English => format!(
                "{} reports what is left of a plan only through the {}, which is not installed on this computer. Install it and sign in to see your limits here.",
                limit.name, limit.source
            ),
        },
        PlanLimitState::SignedOut => match language {
            Language::Chinese => format!("{} 已安装，但尚未登录。", limit.source),
            Language::English => format!("The {} is installed but not signed in.", limit.source),
        },
        PlanLimitState::Error => {
            let mut hint = match language {
                Language::Chinese => format!("{} 无法报告你的额度。", limit.source),
                Language::English => {
                    format!("The {} could not report your limits.", limit.source)
                }
            };
            if let Some(detail) = limit.detail.as_deref().filter(|detail| !detail.is_empty()) {
                hint.push(' ');
                hint.push_str(detail);
            }
            hint
        }
        PlanLimitState::Ok => String::new(),
    }
}

fn usage_window_name(minutes: Option<u32>, language: Language) -> String {
    match minutes {
        Some(minutes) if minutes >= 10_080 => t(language, "Weekly limit", "每周额度").to_owned(),
        Some(minutes) if minutes >= 1_440 => {
            let days = ((minutes as f32 / 1_440.0).round() as u32).max(1);
            match language {
                Language::Chinese => format!("{days} 天额度"),
                Language::English => format!("{days}-day limit"),
            }
        }
        Some(minutes) if minutes > 0 => {
            let hours = ((minutes as f32 / 60.0).round() as u32).max(1);
            match language {
                Language::Chinese => format!("{hours} 小时额度"),
                Language::English => format!("{hours}h limit"),
            }
        }
        _ => t(language, "Limit", "额度").to_owned(),
    }
}

fn usage_reset_text(resets_at: Option<f64>, now: f64, language: Language) -> Option<String> {
    let resets_at = resets_at?;
    let minutes = ((resets_at - now) / 60.0).round().max(0.0) as u64;
    let days = minutes / 1_440;
    let hours = (minutes % 1_440) / 60;
    let rest = minutes % 60;
    let span = if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {rest}m")
    } else {
        format!("{rest}m")
    };
    Some(match language {
        Language::Chinese => format!("{span} 后重置"),
        Language::English => format!("Resets in {span}"),
    })
}

fn capitalize_plan(plan: &str) -> String {
    let mut chars = plan.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// The header label sits left of the period selector; it wraps into the space the selector leaves.
fn usage_header_width(width: f32, period_width: f32) -> f32 {
    (width - 48.0 - period_width - 12.0).max(0.0)
}

/// Top inset of the usage header's label and the line height it is set in. The label and the
/// 32 px period control on the right share the centre line this defines.
const USAGE_HEADER_TOP: f32 = 22.0;
const USAGE_LABEL_LINE: f32 = 19.375;

/// Height of the usage header from its wrapped label through the optional change line.
fn usage_header_height(label_h: f32, amount_h: f32, change_h: f32) -> f32 {
    USAGE_HEADER_TOP + label_h + 6.0 + amount_h + change_h
}

/// The period selector, centred on the header label's line-box axis rather than on its own top
/// edge; the 32 px control is taller than the 19.375 px label line.
fn usage_period_rect(card: Rect, width: f32) -> Rect {
    let height = 32.0;
    let axis = card.top() + USAGE_HEADER_TOP + USAGE_LABEL_LINE * 0.5;
    Rect::from_min_size(
        Pos2::new(card.right() - 24.0 - width, axis - height * 0.5),
        Vec2::new(width, height),
    )
}

/// Inner text width of one of the four equal metric cells.
fn usage_metrics_cell_width(card_width: f32) -> f32 {
    (card_width / 4.0 - 44.0).max(0.0)
}

/// Height of the metric strip, allowing both its labels and its values to wrap.
fn usage_metrics_height(label_h: f32, value_h: f32) -> f32 {
    16.0 + label_h + 4.0 + value_h + 16.0
}

pub(super) fn draw_usage_page(app: &mut App, ui: &mut Ui, state: &mut SettingsState, width: f32, palette: Palette) {
    let language = app.cfg.language;
    state.usage_limits.poll();
    let configured_ids = usage_configured_ids(app);
    if configured_ids.contains("chatgpt") {
        state.usage_limits.ensure(ui.ctx());
    }
    let now = now_unix();
    let current = current_usage_service(app, &configured_ids);
    let configured_labels = usage_configured_labels(configured_ids.iter(), |id| usage_custom_connection_label(app, id));
    draw_usage_service_filter(language, ui, state, width, palette, &configured_labels, &current);
    draw_usage_limits(language, ui, state, width, now, palette, &configured_labels);
    let providers = if state.usage_service.is_empty() {
        configured_ids
    } else {
        configured_ids
            .iter()
            .filter(|id| {
                usage_session_counted(Some(id), &state.usage_service, &configured_ids, |id| {
                    usage_custom_connection_label(app, id)
                })
            })
            .cloned()
            .collect()
    };
    // The selector can change mid-frame. Paint every part of this report with its own period.
    let period = state.usage_period;
    let key = UsageKey {
        revision: app.session_revision,
        providers,
        period,
        minute: (now / 60.0) as u64,
    };
    let loading = UsageData::default();
    let Ok(report) = state.usage_reads.update(ui.ctx(), &app.store, &app.sessions, key, now) else {
        empty_card(
            ui,
            width,
            palette,
            t(
                language,
                "Could not read local usage. Reopen Settings to retry.",
                "无法读取本地用量。请重新打开设置重试。",
            ),
        );
        return;
    };
    let pending = report.is_none();
    let UsageData {
        totals,
        models,
        series,
        labels,
    } = report.unwrap_or(&loading);
    let change_text = usage_change_text(totals.tokens() as f64, totals.previous_tokens as f64, period, language);
    let change_galley = change_text.map(|change| {
        layout_text(
            ui.ctx(),
            &change,
            FontId::new(12.5, fonts::regular()),
            palette.muted,
            // The card's inner width, matching the label, empty text and notes: a change line
            // must not run past the card's 24 px right inset.
            width - 48.0,
            Some(12.5 * 1.55),
        )
    });
    let period_labels = [
        t(language, "7 days", "7 天"),
        t(language, "This month", "本月"),
        t(language, "This year", "今年"),
    ];
    let period_options = period_labels.map(text_segment);
    let period_selected = period as usize;
    let period_width = seg_width(ui, &period_options, SegMetrics::usage());
    let has_chart = series.iter().any(|value| *value > 0.0);
    let change_h = change_galley.as_ref().map_or(0.0, |galley| 8.0 + galley.size().y);
    // On a narrow sheet the amount and the three-segment period control would overlap.
    // Collapse the period control to one measured select before that happens.
    let label_min_width = 96.0;
    let compact_period = usage_header_width(width, period_width) < label_min_width;
    let period_control_width = (if compact_period { 120.0 } else { period_width }).min((width - 48.0).max(0.0));
    let label_text = match period {
        UsagePeriod::Week => t(language, "Tokens in the last 7 days", "最近 7 天 Token"),
        UsagePeriod::Month => t(language, "Tokens this month", "本月 Token"),
        UsagePeriod::Year => t(language, "Tokens this year", "今年 Token"),
    };
    let label_galley = layout_text(
        ui.ctx(),
        label_text,
        FontId::new(12.5, fonts::regular()),
        palette.muted,
        usage_header_width(width, period_control_width),
        Some(USAGE_LABEL_LINE),
    );
    let label_height = label_galley.size().y.max(USAGE_LABEL_LINE);
    let amount_text = report.map(|_| format_usage_tokens(totals.tokens()));
    let amount = super::layout_text_tracking(
        ui.ctx(),
        amount_text.as_deref().unwrap_or("—"),
        FontId::new(40.0, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
        (width - 60.0).max(0.0),
        Some(40.0),
        -1.4,
    );
    let amount_height = amount.size().y.max(40.0);
    // The total and the four metrics arrive together when the placeholder gives way to data.
    let appearance = barehand_ui::motion::appear(
        ui.ctx(),
        Id::unique(("usage-amount", period, state.usage_service.as_str(), pending)),
    );
    let header_h = usage_header_height(label_height, amount_height, change_h);
    let chart_h = if has_chart || pending {
        30.0 + 190.0 + 30.0
    } else {
        56.0 + 20.15 + 56.0
    };
    let cache_hit = (u128::from(totals.cached) * 100)
        .checked_div(u128::from(totals.input))
        .map_or_else(|| "—".to_owned(), |percent| format!("{percent}%"));
    let metric_rows = [
        (
            t(language, "Conversations", "对话数"),
            format_count(totals.conversations as u64),
        ),
        (
            t(language, "Uncached input", "未缓存输入"),
            format_count(totals.uncached()),
        ),
        (t(language, "Output tokens", "输出 token"), format_count(totals.output)),
        (t(language, "Cache hit", "缓存命中"), cache_hit),
    ];
    let metric_width = usage_metrics_cell_width(width);
    let metric_galleys = metric_rows.map(|(label, value)| {
        (
            layout_text(
                ui.ctx(),
                label,
                FontId::new(13.0, fonts::regular()),
                palette.muted,
                metric_width,
                Some(19.5),
            ),
            layout_text(
                ui.ctx(),
                if pending { "—" } else { &value },
                FontId::new(18.0, fonts::named(fonts::SEMIBOLD)),
                palette.ink,
                metric_width,
                Some(25.2),
            ),
        )
    });
    let metrics_label_h = metric_galleys
        .iter()
        .map(|(label, _)| label.size().y)
        .fold(19.5_f32, f32::max);
    let metrics_value_h = metric_galleys
        .iter()
        .map(|(_, value)| value.size().y)
        .fold(25.2_f32, f32::max);
    let metrics_h = usage_metrics_height(metrics_label_h, metrics_value_h);
    let card_h = header_h + chart_h + 18.0 + metrics_h;
    let (card, _) = ui.allocate_exact_size(Vec2::new(width, card_h), Sense::hover());
    let painter = ui.painter().clone();
    painter.rect_filled(card, CARD_RADIUS, palette.raised);
    painter.rect_stroke(card, CARD_RADIUS, Stroke::new(1.0, palette.hair), StrokeKind::Inside);

    painter.galley(
        Pos2::new(card.left() + 24.0, card.top() + USAGE_HEADER_TOP),
        label_galley,
        Color32::PLACEHOLDER,
    );
    // Keep painting the number every frame and scale only its opacity: gating the galley on
    // `appear > 0` blanked the total for the first frame of every period switch.
    let mut amount_painter = painter.clone();
    amount_painter.set_opacity(appearance);
    amount_painter.galley(
        Pos2::new(card.left() + 24.0, card.top() + USAGE_HEADER_TOP + label_height + 6.0),
        amount,
        Color32::PLACEHOLDER,
    );
    if let Some(galley) = change_galley {
        painter.galley(
            Pos2::new(
                card.left() + 24.0,
                card.top() + USAGE_HEADER_TOP + label_height + 6.0 + amount_height + 8.0,
            ),
            galley,
            Color32::PLACEHOLDER,
        );
    }

    let period_rect = usage_period_rect(card, period_control_width);
    let picked = if compact_period {
        select_at(
            ui,
            period_rect,
            "settings-usage-period-compact",
            period_labels[period_selected],
            &period_labels,
            palette,
        )
    } else {
        seg_at(
            app,
            ui,
            period_rect,
            SegControl {
                options: &period_options,
                selected: period_selected,
                metrics: SegMetrics::usage(),
                id: "settings-usage-period",
            },
            palette,
        )
    };
    if let Some(index) = picked {
        state.usage_period = [UsagePeriod::Week, UsagePeriod::Month, UsagePeriod::Year][index];
        ui.ctx().request_repaint();
    }

    if has_chart {
        draw_usage_chart(
            ui,
            Id::unique(("usage-chart", period, state.usage_service.as_str())),
            card,
            header_h,
            series,
            labels,
            palette,
        );
    } else {
        let empty = layout_text(
            ui.ctx(),
            if pending {
                t(language, "Reading local usage…", "正在读取本地用量…")
            } else {
                t(language, "No token usage in this period.", "此期间没有 Token 用量。")
            },
            FontId::new(13.0, fonts::regular()),
            palette.faint,
            width - 48.0,
            Some(13.0 * 1.55),
        );
        painter.galley(
            Pos2::new(card.center().x - empty.size().x * 0.5, card.top() + header_h + 56.0),
            empty,
            Color32::PLACEHOLDER,
        );
    }

    let metrics_top = card.top() + header_h + chart_h + 18.0;
    painter.rect_filled(
        Rect::from_min_size(
            Pos2::new(card.left() + 1.0, metrics_top),
            Vec2::new(card.width() - 2.0, 1.0),
        ),
        0.0,
        palette.hair,
    );
    for index in 1..4 {
        let x = card.left() + card.width() * index as f32 / 4.0;
        painter.rect_filled(
            Rect::from_min_size(Pos2::new(x, metrics_top), Vec2::new(1.0, card.bottom() - metrics_top)),
            0.0,
            palette.hair,
        );
    }
    for (index, (label_galley, value_galley)) in metric_galleys.iter().enumerate() {
        let cell_left = card.left() + card.width() * index as f32 / 4.0;
        painter.galley(
            Pos2::new(cell_left + 22.0, metrics_top + 16.0),
            label_galley.clone(),
            Color32::PLACEHOLDER,
        );
        let mut value_painter = painter.clone();
        value_painter.set_opacity(appearance);
        value_painter.galley(
            Pos2::new(cell_left + 22.0, metrics_top + 16.0 + metrics_label_h + 4.0),
            value_galley.clone(),
            Color32::PLACEHOLDER,
        );
        // The two computed metrics explain themselves on hover instead of in a footnote under
        // the card that repeats their labels.
        let definition = match index {
            1 => Some(t(
                language,
                "Input that was not served from the prompt cache.",
                "未命中提示缓存的输入。",
            )),
            3 => Some(t(
                language,
                "Cached input divided by total input.",
                "缓存输入除以总输入。",
            )),
            _ => None,
        };
        if let Some(definition) = definition {
            let cell = Rect::from_min_size(
                Pos2::new(cell_left, metrics_top),
                Vec2::new(card.width() / 4.0, card.bottom() - metrics_top),
            );
            ui.interact(cell, Id::unique(("usage-metric-definition", index)), Sense::hover())
                .on_hover_text(definition);
        }
    }

    if !models.is_empty() {
        ui.add_space(24.0);
        let heading = layout_text(
            ui.ctx(),
            t(language, "By model", "按模型"),
            FontId::new(14.0, fonts::named(fonts::SEMIBOLD)),
            palette.ink,
            width,
            Some(19.6),
        );
        let (heading_rect, _) = ui.allocate_exact_size(Vec2::new(width, heading.size().y), Sense::hover());
        ui.painter().galley(heading_rect.min, heading, Color32::PLACEHOLDER);
        ui.add_space(8.0);
        let details: Vec<String> = models
            .iter()
            .map(|usage| {
                let count = format_count(u64::from(usage.conversations));
                let mut detail = match language {
                    Language::Chinese => format!("{count} 个对话"),
                    Language::English => {
                        let plural = if usage.conversations == 1 { "" } else { "s" };
                        format!("{count} conversation{plural}")
                    }
                };
                if totals.tokens() > 0 {
                    detail.push_str(&format!(
                        " · {:.0}%",
                        usage.tokens as f64 / totals.tokens() as f64 * 100.0
                    ));
                }
                detail
            })
            .collect();
        let specs: Vec<RowSpec> = models
            .iter()
            .zip(details.iter())
            .map(|(usage, detail)| RowSpec {
                title: usage.model.as_str(),
                desc: Some(detail.as_str()),
                control_width: 110.0,
                extra_height: 0.0,
            })
            .collect();
        for (control, model) in draw_rows(ui, width, &specs, palette).into_iter().zip(models) {
            draw_right_value(ui, control, &format_usage_tokens(model.tokens), palette);
        }
    }

    ui.add_space(18.0);
    let note = layout_text(
        ui.ctx(),
        t(
            language,
            "Local token counts from session journals, not a provider bill.",
            "来自会话日志的本地 Token 统计，不是服务商账单。",
        ),
        FontId::new(13.0, fonts::regular()),
        palette.muted,
        width,
        Some(13.0 * 1.55),
    );
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, note.size().y), Sense::hover());
    ui.painter().galley(rect.min, note, Color32::PLACEHOLDER);
}

fn draw_usage_chart(ui: &Ui, id: Id, card: Rect, header_h: f32, series: &[f64], labels: &[String], palette: Palette) {
    let plot_left = card.left() + 24.0;
    let plot_right = card.right() - 24.0;
    let plot_top = card.top() + header_h + 30.0;
    let plot_bottom = plot_top + 190.0;
    let max = series.iter().copied().fold(0.0f64, f64::max);
    let count = series.len().max(1);
    let cell = (plot_right - plot_left) / count as f32;
    let bar_w = (cell * 0.78).clamp(3.0, 72.0);
    let painter = ui.painter();
    painter.rect_filled(
        Rect::from_min_size(
            Pos2::new(plot_left, plot_bottom - 1.0),
            Vec2::new(plot_right - plot_left, 1.5),
        ),
        0.0,
        palette.hair,
    );
    for (index, value) in series.iter().enumerate() {
        // Bars rise from the baseline, one after another, as the reference's chart does.
        let rise = barehand_ui::motion::delayed(
            ui.ctx(),
            id.with(index),
            barehand_ui::motion::CHART_SECONDS,
            (index as f32 * barehand_ui::motion::STAGGER_SECONDS).min(barehand_ui::motion::STAGGER_MAX_SECONDS),
        );
        let h = if max > 0.0 {
            ((*value / max) * 190.0).max(3.0) as f32
        } else {
            3.0
        } * rise;
        let bar = Rect::from_min_size(
            Pos2::new(plot_left + index as f32 * cell + (cell - bar_w) * 0.5, plot_bottom - h),
            Vec2::new(bar_w, h),
        );
        painter.rect_filled(
            bar,
            egui::CornerRadius {
                nw: 6,
                ne: 6,
                sw: 0,
                se: 0,
            },
            palette.accent,
        );
    }
    if labels.len() == series.len() {
        let show_all = labels.len() <= 12;
        for (index, label) in labels.iter().enumerate() {
            if !show_all && index + 1 != labels.len() && index % 5 != 0 {
                continue;
            }
            let text = layout_text(
                ui.ctx(),
                label,
                FontId::new(11.0, fonts::regular()),
                palette.faint,
                cell,
                None,
            );
            painter.galley(
                Pos2::new(
                    plot_left + index as f32 * cell + (cell - text.size().x) * 0.5,
                    plot_bottom + 10.0,
                ),
                text,
                Color32::PLACEHOLDER,
            );
        }
    }
}

fn usage_previous_range(period: UsagePeriod, now: f64, cutoff: f64) -> (f64, f64) {
    match period {
        UsagePeriod::Week => (cutoff - 7.0 * 86_400.0, cutoff),
        UsagePeriod::Month => {
            let (year, month, _) = civil_from_days((cutoff / 86_400.0).round() as i64);
            let (previous_year, previous_month) = if month == 1 { (year - 1, 12) } else { (year, month - 1) };
            let start = days_from_civil(previous_year, previous_month, 1) as f64 * 86_400.0;
            (start, (start + (now - cutoff).max(0.0)).min(cutoff))
        }
        UsagePeriod::Year => {
            let (year, _, _) = civil_from_days((cutoff / 86_400.0).round() as i64);
            let start = days_from_civil(year - 1, 1, 1) as f64 * 86_400.0;
            (start, (start + (now - cutoff).max(0.0)).min(cutoff))
        }
    }
}

fn usage_change_text(current: f64, previous: f64, period: UsagePeriod, language: Language) -> Option<String> {
    if previous <= 0.0 || !previous.is_finite() {
        return None;
    }
    let change = current / previous - 1.0;
    let percent = (change.abs() * 100.0).round() as i64;
    let before = match period {
        UsagePeriod::Week => t(language, "the 7 days before", "之前 7 天"),
        UsagePeriod::Month => t(language, "the same days last month", "上个月同期"),
        UsagePeriod::Year => t(language, "the same days last year", "去年同期"),
    };
    let arrow = if change >= 0.0 { "↑" } else { "↓" };
    Some(match language {
        Language::Chinese => format!("{arrow} 相较{before} {percent}%"),
        Language::English => format!("{arrow} {percent}% on {before}"),
    })
}

#[derive(Default)]
struct UsageData {
    totals: UsageTotals,
    models: Vec<ModelUsage>,
    series: Vec<f64>,
    labels: Vec<String>,
}

/// One conversation's totals as they were read, kept while its metadata stamp is unchanged.
struct UsageRead {
    updated: f64,
    run: barehand_core::session::RunState,
}

#[derive(Default)]
struct UsageCache(BTreeMap<String, UsageRead>);

impl UsageCache {
    /// Prune against the entire catalogue, not just the current provider or period. A filter
    /// switch can still reuse the other conversations without reading their journals again.
    fn retain_current(&mut self, sessions: &[SessionMeta]) {
        if self.0.is_empty() {
            return;
        }
        let live: HashMap<_, _> = sessions.iter().map(|meta| (meta.id.as_str(), meta.updated)).collect();
        self.0.retain(|id, entry| live.get(id.as_str()) == Some(&entry.updated));
    }

    fn get_or_try_insert(
        &mut self,
        id: &str,
        updated: f64,
        read: impl FnOnce() -> Option<RunState>,
    ) -> Option<&UsageRead> {
        if self.0.get(id).is_none_or(|entry| entry.updated != updated) {
            let run = read()?;
            self.0.insert(id.to_owned(), UsageRead { updated, run });
        }
        self.0.get(id)
    }
}

#[derive(PartialEq, Eq)]
struct UsageKey {
    revision: u64,
    providers: BTreeSet<String>,
    period: UsagePeriod,
    // The prior-period comparison advances with the clock, even without new messages.
    minute: u64,
}

struct UsageSession {
    id: String,
    updated: f64,
    model: Option<String>,
}

/// Move the read cache into one worker and back. A newer selection cancels obsolete
/// disk reads, but waits for that worker's cache before launching its replacement.
#[derive(Default)]
pub(super) struct UsageReads {
    cache: UsageCache,
    key: Option<UsageKey>,
    data: [Option<UsageData>; 3],
    job: Option<Worker<(UsageCache, Option<UsageData>)>>,
    failed: bool,
}

impl UsageReads {
    fn update(
        &mut self,
        ctx: &Context,
        store: &SessionStore,
        sessions: &[SessionMeta],
        key: UsageKey,
        now: f64,
    ) -> Result<Option<&UsageData>, ()> {
        let mut refresh = self.key.as_ref() != Some(&key);
        let same_providers = self.key.as_ref().is_some_and(|last| last.providers == key.providers);
        let index = key.period as usize;
        if let Some(job) = &self.job {
            match job.try_recv() {
                Ok((cache, data)) => {
                    self.cache = cache;
                    if let Some(data) = data.filter(|_| !job.cancelled())
                        && let Some(last) = &self.key
                    {
                        self.data[last.period as usize] = Some(data);
                    } else {
                        // A → B → A can cancel A and then request it again before the worker
                        // returns. A cached chart is a placeholder, not a completed refresh.
                        refresh = true;
                    }
                }
                Err(TryRecvError::Empty) => {
                    if refresh {
                        job.cancel();
                    }
                    return Ok(if same_providers {
                        self.data[index].as_ref()
                    } else {
                        None
                    });
                }
                Err(TryRecvError::Disconnected) if job.cancelled() => refresh = true,
                Err(TryRecvError::Disconnected) => self.failed = true,
            }
            self.job = None;
        }
        if !refresh {
            return if self.failed {
                Err(())
            } else {
                Ok(self.data[index].as_ref())
            };
        }
        // Keep the current chart while refreshing. Never put another service's totals
        // under the new filter, even for a single frame.
        if !same_providers {
            self.data = Default::default();
        }
        if self.key.as_ref().is_some_and(|last| last.revision != key.revision) {
            self.cache.retain_current(sessions);
        }
        let sessions: Vec<_> = sessions
            .iter()
            .filter(|meta| {
                meta.provider
                    .as_deref()
                    .is_some_and(|id| key.providers.contains(id.trim()))
            })
            .map(|meta| UsageSession {
                id: meta.id.clone(),
                updated: meta.updated,
                model: meta.model.clone(),
            })
            .collect();
        let period = key.period;
        self.key = Some(key);
        self.failed = false;
        let mut cache = std::mem::take(&mut self.cache);
        let store = store.clone();
        match Worker::spawn(ctx, "barehand-usage", move |cancel, done| {
            let data = usage_data(&store, &sessions, &mut cache, period, now, cancel);
            let _ = done.send((cache, data));
        }) {
            Ok(job) => self.job = Some(job),
            Err(_) => {
                self.failed = true;
                return Err(());
            }
        }
        Ok(self.data[index].as_ref())
    }
}

fn usage_data(
    store: &SessionStore,
    sessions: &[UsageSession],
    reads: &mut UsageCache,
    period: UsagePeriod,
    now: f64,
    cancel: &barehand_core::CancelToken,
) -> Option<UsageData> {
    let today = now.div_euclid(86_400.0) as i64;
    let (year, month, _) = civil_from_days(today);
    let mut ranges: Vec<(f64, f64)> = Vec::new();
    let mut labels = Vec::new();
    match period {
        UsagePeriod::Week => {
            for offset in (0..7).rev() {
                let day = today - offset;
                ranges.push((day as f64 * 86_400.0, (day + 1) as f64 * 86_400.0));
                let (_, _, date) = civil_from_days(day);
                labels.push(date.to_string());
            }
        }
        UsagePeriod::Month => {
            let days = days_in_month(year, month);
            for day in 1..=days {
                let start = days_from_civil(year, month, day) as f64 * 86_400.0;
                ranges.push((start, start + 86_400.0));
                labels.push(day.to_string());
            }
        }
        UsagePeriod::Year => {
            for month_index in 1..=12u32 {
                let start = days_from_civil(year, month_index, 1) as f64 * 86_400.0;
                let next = if month_index == 12 {
                    days_from_civil(year + 1, 1, 1)
                } else {
                    days_from_civil(year, month_index + 1, 1)
                } as f64
                    * 86_400.0;
                ranges.push((start, next));
                labels.push(
                    [
                        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
                    ][(month_index - 1) as usize]
                        .to_owned(),
                );
            }
        }
    }
    let cutoff = ranges.first().map(|(start, _)| *start).unwrap_or(now - 7.0 * 86_400.0);
    let (previous_start, previous_end) = usage_previous_range(period, now, cutoff);
    let mut totals = UsageTotals {
        conversations: 0,
        input: 0,
        cached: 0,
        output: 0,
        previous_tokens: 0,
    };
    let mut by_model: BTreeMap<&str, ModelUsage> = BTreeMap::new();
    let mut series = vec![0.0f64; ranges.len()];
    for meta in sessions {
        if cancel.is_cancelled() {
            return None;
        }
        let previous = meta.updated >= previous_start && meta.updated < previous_end;
        let current = (cutoff..=now).contains(&meta.updated);
        if !current && !previous {
            continue;
        }
        let Some(entry) = reads.get_or_try_insert(&meta.id, meta.updated, || {
            let files = store.files(&meta.id).ok()?;
            let mut run = load_run_state(&files).unwrap_or_default();
            if run.turns == 0 && run.input_tokens == 0 && run.output_tokens == 0 {
                let recovered = recover_run_state(&files);
                run.input_tokens = recovered.input_tokens;
                run.cached_tokens = recovered.cached_tokens;
                run.output_tokens = recovered.output_tokens;
            }
            Some(run)
        }) else {
            continue;
        };
        let run = &entry.run;
        let tokens = run.input_tokens.saturating_add(run.output_tokens);
        if previous {
            totals.previous_tokens = totals.previous_tokens.saturating_add(tokens);
            continue;
        }
        totals.conversations += 1;
        totals.input = totals.input.saturating_add(run.input_tokens);
        totals.cached = totals.cached.saturating_add(run.cached_tokens.min(run.input_tokens));
        totals.output = totals.output.saturating_add(run.output_tokens);
        let index = ranges.partition_point(|(_, end)| *end <= meta.updated);
        if let Some(bin) = series.get_mut(index) {
            *bin += tokens as f64;
        }
        let model = usage_model_name(meta.model.as_deref());
        let entry = by_model.entry(model).or_insert_with(|| ModelUsage {
            model: model.to_owned(),
            conversations: 0,
            tokens: 0,
        });
        entry.conversations += 1;
        entry.tokens = entry.tokens.saturating_add(tokens);
    }
    let mut models: Vec<ModelUsage> = by_model.into_values().collect();
    models.sort_by(|a, b| {
        b.tokens
            .cmp(&a.tokens)
            .then_with(|| b.conversations.cmp(&a.conversations))
            .then_with(|| a.model.to_lowercase().cmp(&b.model.to_lowercase()))
    });
    Some(UsageData {
        totals,
        models,
        series,
        labels,
    })
}

#[derive(Default)]
struct UsageTotals {
    conversations: u32,
    input: u64,
    cached: u64,
    output: u64,
    previous_tokens: u64,
}

impl UsageTotals {
    fn tokens(&self) -> u64 {
        self.input.saturating_add(self.output)
    }

    fn uncached(&self) -> u64 {
        self.input.saturating_sub(self.cached)
    }
}

struct ModelUsage {
    model: String,
    conversations: u32,
    tokens: u64,
}

fn usage_model_name(model: Option<&str>) -> &str {
    model
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("Unknown model")
}

fn days_in_month(year: i64, month: u32) -> u32 {
    let (next_year, next_month) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
    (days_from_civil(next_year, next_month, 1) - days_from_civil(year, month, 1)) as u32
}

fn format_usage_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.2}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    const TB: f64 = GB * 1024.0;
    let value = bytes as f64;
    if value < KB {
        format!("{bytes} B")
    } else if value < MB {
        format!("{:.1} KB", value / KB)
    } else if value < GB {
        format!("{:.1} MB", value / MB)
    } else if value < TB {
        format!("{:.2} GB", value / GB)
    } else {
        format!("{:.2} TB", value / TB)
    }
}

fn shorten_path(path: &Path) -> String {
    let text = path.display().to_string();
    if let Ok(profile) = std::env::var("USERPROFILE")
        && !profile.is_empty()
        && let Some(rest) = text.strip_prefix(&profile)
    {
        return format!("~{rest}");
    }
    text
}

fn draw_right_value(ui: &Ui, rect: Rect, value: &str, palette: Palette) {
    let galley = barehand_ui::widgets::truncated_line(
        ui.ctx(),
        value,
        FontId::new(13.5, fonts::regular()),
        palette.muted,
        rect.width(),
    );
    barehand_ui::widgets::paint_galley_text_band_centered(
        &ui.painter().with_clip_rect(rect.intersect(ui.clip_rect())),
        rect.right() - galley.size().x,
        rect.center().y,
        galley,
    );
}

fn inventory_placeholder(ui: &mut Ui, width: f32, palette: Palette, language: Language, error: Option<&str>) {
    let text = match error {
        Some(error) => super::super::detail_text(language, "Could not read folders", "无法读取文件夹", &error),
        None => t(language, "Reading folders…", "正在读取文件夹…").to_owned(),
    };
    empty_card(ui, width, palette, &text);
}

impl App {
    /// Poll even when Settings is closed; a finished copy must still register its project.
    pub(in crate::gui::app) fn poll_storage(&mut self, ctx: &Context) {
        let Some(result) = self.storage.poll() else { return };
        match result {
            Ok(Change::Trimmed(report)) => {
                if report.skipped > 0 {
                    let (done, skipped) = (report.trimmed, report.skipped);
                    self.notice(&match self.cfg.language {
                        Language::Chinese => format!("已整理 {done} 个快照库，另有 {skipped} 个正忙或无法安全整理。"),
                        Language::English => {
                            format!("Snapshot stores trimmed: {done}. Skipped {skipped} busy or unavailable stores.")
                        }
                    });
                } else if report.trimmed == 0 {
                    self.notify_l("No snapshots to trim", "没有需要整理的快照", 3.0, None);
                } else {
                    self.notify_l("Snapshot storage trimmed", "快照已整理", 4.0, Some("check"));
                }
            }
            Ok(Change::MoveReady { source, target }) => {
                // An invalid destination, linked worktree or newly shared folder must not
                // tear down the person's terminal. Stop it only after preflight succeeded.
                if self.workspace_busy(&source) {
                    self.notice_l("A session is working in this folder.", "有会话正在此文件夹中工作。");
                    return;
                }
                self.stop_terminals_for_workspace(&source);
                let language = self.cfg.language;
                let path = source.clone();
                if let Err(error) = self.storage.start(ctx, Some(&path), move || {
                    // A missing parent may have become a junction during the handoff.
                    let target = workspace_destination(&source, &target, language, true)?;
                    move_workspace_tree(&source, &target).map_err(|e| {
                        super::super::detail_text(language, "The workspace could not be moved", "无法移动工作区", &e)
                    })?;
                    Ok(Change::Project(target))
                }) {
                    self.notice_with("The move could not start", "无法开始移动", error);
                }
            }
            Ok(Change::Project(target)) => {
                if let Some(state) = &mut self.settings {
                    state.clear_workspace_promote();
                }
                self.refresh_workbench_files();
                self.check_project(ctx, target, super::super::ProjectAction::Promote);
            }
            Ok(Change::Cleaned(true)) => self.notify_l("Workspace removed", "工作区已删除", 4.0, Some("check")),
            Ok(Change::Cleaned(false)) => self.notice_l(
                "This workspace is now in use and was kept.",
                "此工作区正在使用，已保留。",
            ),
            Ok(Change::Deleted(None)) => self.notify_l("Conversation deleted for good", "对话已永久删除", 3.0, None),
            Ok(Change::Deleted(Some(error))) => self.notice_with(
                "Conversation deleted; its workspace was kept",
                "对话已删除，工作区已保留",
                error,
            ),
            Err(error) => {
                if let Some(state) = &mut self.settings
                    && state.workspace_promote.is_some()
                {
                    state.workspace_promote_error = Some(error);
                    state.workspace_promote_focus = true;
                } else {
                    self.notice(&error);
                }
            }
        }
    }
}

fn show_folder_progress(app: &App, ui: &mut Ui, width: f32, palette: Palette) -> bool {
    if !app.storage.busy() {
        return false;
    }
    empty_card(
        ui,
        width,
        palette,
        t(
            app.cfg.language,
            "Working on files… You can close Settings.",
            "正在处理文件…可关闭设置。",
        ),
    );
    true
}

pub(super) fn draw_workspaces_page(
    app: &mut App,
    ui: &mut Ui,
    state: &mut SettingsState,
    width: f32,
    palette: Palette,
) {
    let language = app.cfg.language;
    if show_folder_progress(app, ui, width, palette) {
        return;
    }
    if app.storage.workspaces.needs_load() {
        let store = app.store.clone();
        app.storage
            .workspaces
            .update(ui.ctx(), move |_, cancel| storage::collect_workspaces(&store, cancel));
    }
    let Some(snapshot) = app.storage.workspaces.value.clone() else {
        inventory_placeholder(ui, width, palette, language, app.storage.workspaces.error.as_deref());
        return;
    };
    let items = &snapshot.items;
    if let Some(form) = &state.workspace_cleanup
        && !items.iter().any(|item| item.id == form.id && item.owners == 0)
    {
        state.workspace_cleanup = None;
    }
    if let Some(id) = state.workspace_promote.as_deref()
        && !items.iter().any(|item| item.id == id && item.can_promote)
    {
        state.clear_workspace_promote();
    }
    let total = items
        .iter()
        .fold(snapshot.snapshot_bytes, |total, item| total.saturating_add(item.bytes));
    let mut desc = t(language, "Workspace files and snapshots", "工作区文件和快照").to_owned();
    if let Some(bytes) = snapshot.free {
        let size = format_size(bytes);
        desc = match language {
            Language::Chinese => format!("{desc} · 磁盘可用 {size}"),
            Language::English => format!("{desc} · {size} free on disk"),
        };
    }
    let mut value = format_size(total);
    if snapshot.partial {
        value.push('+');
    }
    let trim_label = t(language, "Trim", "精简");
    let trim_w = button_width(ui, trim_label, None);
    // Measure the value rather than reserving a fixed 100 px: the row's description can use the
    // width a long value does not need.
    let value_w = barehand_ui::widgets::truncated_line(
        ui.ctx(),
        &value,
        FontId::new(13.5, fonts::regular()),
        palette.muted,
        f32::INFINITY,
    )
    .size()
    .x
    .max(40.0);
    let spec = RowSpec {
        title: t(language, "Space used", "已用空间"),
        desc: Some(&desc),
        control_width: value_w + 8.0 + trim_w,
        extra_height: 0.0,
    };
    let controls = draw_rows(ui, width, &[spec], palette);
    let mut value_rect = controls[0];
    let trim_rect = Rect::from_min_size(
        controls[0].right_top() - Vec2::new(trim_w, 0.0),
        Vec2::new(trim_w, CONTROL_HEIGHT),
    );
    value_rect.set_right(trim_rect.left() - 8.0);
    draw_right_value(ui, value_rect, &value, palette);
    if button_at(
        ui,
        trim_rect,
        trim_label,
        ButtonKind::Secondary,
        Id::unique("settings-trim"),
        palette,
    ) {
        state.workspace_trim = true;
    }
    if state.workspace_trim {
        let ((cancel, trim), close) = confirmation_popup(ui.ctx(), "settings-trim", |ui| {
            let width = super::form_width(ui.ctx().content_rect().width(), CONFIRMATION_WIDTH);
            let (card, _) = confirmation_card(
                app,
                ui,
                width,
                t(language, "Trim snapshot storage?", "精简快照存储？"),
                t(
                    language,
                    "Permanently remove unused snapshots and compact the rest. Your files, conversations and undo history stay intact, even for conversations in Trash. Busy stores are skipped.",
                    "永久删除不再使用的快照数据，并压缩其余快照。工作文件、对话和撤销记录都会保留，回收站里的对话也不例外。忙碌的快照库会跳过。",
                ),
                CONTROL_HEIGHT,
            );
            confirmation_actions(
                app,
                ui,
                card,
                Id::unique("settings-trim-dialog"),
                trim_label,
                ButtonKind::Primary,
            )
        });
        if cancel || close || trim {
            state.workspace_trim = false;
        }
        if trim && !cancel && !close {
            let root = app.store.paths().root().to_owned();
            if let Err(error) = app.storage.start(ui.ctx(), None, move || {
                barehand_snapshot::trim_snapshots(&root)
                    .map(Change::Trimmed)
                    .map_err(|e| {
                        super::super::detail_text(language, "Could not trim snapshot storage", "无法精简快照存储", &e)
                    })
            }) {
                app.notice_with("Could not start Trim", "无法开始精简快照", error);
            }
            return;
        }
    }

    if items.is_empty() {
        section_head(
            app,
            ui,
            width,
            t(language, "Folders", "文件夹"),
            None,
            SectionLead::BetweenSections,
            palette,
        );
        empty_card(ui, width, palette, t(language, "No workspaces yet.", "还没有工作区。"));
    } else {
        // Ownership is expressed by grouping, not repeated in every row's title: rows in use
        // carry the owning conversations' names and Open/Move actions; unused rows carry their
        // folder name and only the Clean up action.
        let used = items.iter().filter(|item| item.owners > 0).count();
        let groups = [
            (t(language, "In use", "使用中"), true, used),
            (t(language, "Not in use", "未在使用"), false, items.len() - used),
        ];
        let open_label = t(language, "Open", "打开");
        let promote_label = t(language, "Move", "移动");
        let cleanup_label = t(language, "Clean up…", "清理…");
        let open_w = button_width(ui, open_label, None);
        let promote_w = button_width(ui, promote_label, None);
        let cleanup_w = button_width(ui, cleanup_label, None);
        let mut open_request: Option<WorkspaceOpen> = None;
        for (heading, in_use, count) in groups {
            if count == 0 {
                continue;
            }
            section_head(app, ui, width, heading, None, SectionLead::BetweenSections, palette);
            let rows = allocate_run(ui, width, std::iter::repeat_n(ROW_MIN, count), palette);
            let group = items.iter().filter(|item| (item.owners > 0) == in_use);
            for (row, item) in rows.into_iter().zip(group) {
                let actions = [
                    (in_use && item.open.is_some()).then_some((WorkspaceAction::Open, open_w)),
                    (in_use && item.can_promote).then_some((WorkspaceAction::Promote, promote_w)),
                    (!in_use).then_some((WorkspaceAction::Cleanup, cleanup_w)),
                ];
                let control_width = 60.0 + actions.iter().flatten().map(|(_, width)| width + 8.0).sum::<f32>();
                let control = control_rect(row, control_width);
                let joined;
                let title = match item.labels.as_slice() {
                    [] => &item.id,
                    [label] => label,
                    labels => {
                        joined = labels.join(", ");
                        &joined
                    }
                };
                let suffix = if item.partial { "+" } else { "" };
                let noun = match language {
                    Language::Chinese => "个文件",
                    Language::English if item.files == 1 => "file",
                    Language::English => "files",
                };
                let detail = format!(
                    "{count}{suffix} {noun} · {path}",
                    count = format_count(item.files),
                    path = shorten_path(&item.path)
                );
                draw_workspace_row_text(ui, row, control.left(), title, &detail, palette);
                let size_rect = Rect::from_min_size(control.min, Vec2::new(60.0, CONTROL_HEIGHT));
                draw_right_value(ui, size_rect, &format_size(item.bytes), palette);
                let mut x = size_rect.right() + 8.0;
                for (action, button_w) in actions.into_iter().flatten() {
                    let button_rect =
                        Rect::from_min_size(Pos2::new(x, control.top()), Vec2::new(button_w, CONTROL_HEIGHT));
                    x += button_w + 8.0;
                    let (label, kind, salt) = match action {
                        WorkspaceAction::Open => (open_label, ButtonKind::Secondary, "settings-workspace-open"),
                        WorkspaceAction::Promote => {
                            (promote_label, ButtonKind::Secondary, "settings-workspace-promote")
                        }
                        WorkspaceAction::Cleanup => (cleanup_label, ButtonKind::Danger, "settings-workspace-cleanup"),
                    };
                    if button_at(
                        ui,
                        button_rect,
                        label,
                        kind,
                        Id::unique((salt, item.id.as_str())),
                        palette,
                    ) {
                        match action {
                            WorkspaceAction::Open => open_request = item.open.clone(),
                            WorkspaceAction::Promote => state.begin_workspace_promote(&item.id),
                            WorkspaceAction::Cleanup => {
                                state.clear_workspace_promote();
                                state.workspace_cleanup = Some(IdConfirmation::new(&item.id));
                            }
                        }
                    }
                }
            }
        }
        if let Some(open) = open_request {
            let ready = if open.archived {
                app.unarchive_session(&open.id)
            } else {
                true
            };
            if ready {
                app.open_session(&open.id);
                if app.view_session.as_deref() == Some(open.id.as_str()) {
                    state.close_requested = true;
                }
            } else {
                app.notice(t(
                    language,
                    "That conversation is no longer available.",
                    "该对话已不存在。",
                ));
            }
        }
    }
    if let Some(form) = &state.workspace_cleanup
        && let Some(item) = items.iter().find(|item| item.id == form.id && item.owners == 0)
        && confirm_removal(
            app,
            ui.ctx(),
            &mut state.workspace_cleanup,
            Removal {
                popup: "settings-workspace-cleanup",
                title: t(
                    language,
                    "Permanently remove this workspace?",
                    "要永久删除这个工作区吗？",
                ),
                description: t(
                    language,
                    "The files in this workspace will be deleted. Files the conversations changed elsewhere are not touched.",
                    "此工作区内的文件将被删除。对话在其他位置改动的文件不会受影响。",
                ),
                id_label: t(language, "Workspace ID", "工作区 ID"),
                mismatch: t(
                    language,
                    "The workspace ID does not match. Type it exactly.",
                    "工作区 ID 不匹配，请完全按原样输入。",
                ),
                action: t(language, "Remove workspace", "删除工作区"),
            },
        )
    {
        if !barehand_core::paths::is_safe_component(&item.id) {
            app.notify(
                t(language, "That workspace could not be removed", "该工作区无法删除"),
                4.0,
                None,
            );
            return;
        }
        if app.workspace_busy(&item.path) {
            return app.notice_l("A session is working in this folder.", "有会话正在此文件夹中工作。");
        }
        let store = app.store.clone();
        let projects = app.cfg.projects.clone();
        let id = item.id.clone();
        match app.storage.start(ui.ctx(), Some(&item.path), move || {
            storage::remove_unowned_workspace(&store, &projects, &id)
                .map(Change::Cleaned)
                .map_err(|e| {
                    super::super::detail_text(language, "That workspace could not be removed", "该工作区无法删除", &e)
                })
        }) {
            Ok(()) => state.workspace_cleanup = None,
            Err(error) => app.notice_with("That workspace could not be removed", "该工作区无法删除", error),
        }
        return;
    }
    if let Some(id) = state.workspace_promote.as_deref()
        && let Some(item) = items.iter().find(|item| item.id == id && item.can_promote)
    {
        let panel_w = super::form_width(ui.ctx().content_rect().width(), CONFIRMATION_WIDTH);
        let (_, close) = confirmation_popup(ui.ctx(), "settings-workspace-promote", |popup_ui| {
            draw_workspace_promote_confirmation(app, popup_ui, state, item, panel_w, palette)
        });
        if close {
            state.clear_workspace_promote();
        }
    }
}

/// Paint a workspace row's label column on one midline: a single-line title and a single-line
/// (middle-elided where needed) path/size line so long folder paths never wrap to three lines.
fn draw_workspace_row_text(ui: &Ui, row: Rect, control_left: f32, title: &str, detail: &str, palette: Palette) {
    let ctx = ui.ctx();
    let max_w = (control_left - super::ROW_GAP - (row.left() + ROW_PAD_X)).max(40.0);
    let title_galley = barehand_ui::widgets::truncated_line(
        ctx,
        title,
        FontId::new(14.0, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
        max_w,
    );
    let detail_galley =
        barehand_ui::widgets::truncated_line(ctx, detail, FontId::new(13.0, fonts::regular()), palette.muted, max_w);
    let content_h = title_galley.size().y + 3.0 + detail_galley.size().y;
    let top = row.center().y - content_h * 0.5;
    let x = row.left() + ROW_PAD_X;
    let painter = ui.painter();
    let title_h = title_galley.size().y;
    let title_top = barehand_ui::widgets::text_band_centered_top(&title_galley, top, top + title_h * 0.5).y;
    painter.galley(Pos2::new(x, title_top), title_galley, Color32::PLACEHOLDER);
    painter.galley(Pos2::new(x, top + title_h + 3.0), detail_galley, Color32::PLACEHOLDER);
}

#[derive(Clone, Copy)]
enum WorkspaceAction {
    Open,
    Promote,
    Cleanup,
}

/// A draft and its error belong to exactly one destructive action and target.
pub(super) struct IdConfirmation {
    id: String,
    draft: String,
    error: bool,
    focus: bool,
}

impl IdConfirmation {
    fn new(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            draft: String::new(),
            error: false,
            focus: true,
        }
    }

    fn confirmed(&mut self, submitted: bool) -> bool {
        let matches = trash_id_matches(&self.draft, &self.id);
        self.error = !matches && (submitted || self.error);
        submitted && matches
    }
}

struct Removal<'a> {
    popup: &'static str,
    title: &'a str,
    description: &'a str,
    id_label: &'a str,
    mismatch: &'a str,
    action: &'a str,
}

/// Reserve the measured fields and footer below the wrapped title and description.
fn confirmation_card(app: &App, ui: &mut Ui, width: f32, title: &str, desc: &str, body_h: f32) -> (Rect, f32) {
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
    super::super::overlays::paint_panel_shadow(painter, card, 14.0, app.dark, palette.raised);
    painter.rect_stroke(card, 14.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
    painter.galley(card.min + Vec2::splat(pad), title, Color32::PLACEHOLDER);
    painter.galley(card.min + Vec2::new(pad, desc_y), desc, Color32::PLACEHOLDER);
    (card, card.top() + fields_y)
}

fn confirmation_actions(app: &App, ui: &Ui, card: Rect, id: Id, action: &str, kind: ButtonKind) -> (bool, bool) {
    let cancel = t(app.cfg.language, "Cancel", "取消");
    let y = card_footer_top(card, CONFIRMATION_PAD, CONTROL_HEIGHT);
    let rect = |right: f32, label: &str| {
        let w = button_width(ui, label, None);
        Rect::from_min_size(Pos2::new(right - w, y), Vec2::new(w, CONTROL_HEIGHT))
    };
    let submit = rect(card.right() - CONFIRMATION_PAD, action);
    let back = rect(submit.left() - 8.0, cancel);
    (
        button_at(ui, back, cancel, ButtonKind::Secondary, id.with("cancel"), app.palette),
        button_at(ui, submit, action, kind, id.with("confirm"), app.palette),
    )
}

/// Only a matching, explicitly submitted ID authorizes the caller to start its operation.
/// Keep the draft if starting the operation fails; cancel and dismissal discard it together.
fn confirm_removal(app: &App, ctx: &Context, state: &mut Option<IdConfirmation>, copy: Removal<'_>) -> bool {
    let Some(form) = state.as_mut() else { return false };
    let width = super::form_width(ctx.content_rect().width(), CONFIRMATION_WIDTH);
    let palette = app.palette;
    let ((cancel, submit), close) = confirmation_popup(ctx, copy.popup, |ui| {
        let pad = CONFIRMATION_PAD;
        let inner_w = (width - pad * 2.0).max(20.0);
        let id_label = layout_text(
            ui.ctx(),
            copy.id_label,
            FontId::new(12.0, fonts::regular()),
            palette.muted,
            inner_w,
            Some(18.0),
        );
        let id = layout_text(
            ui.ctx(),
            &form.id,
            FontId::new(13.0, fonts::named(fonts::MONO)),
            palette.ink,
            inner_w,
            Some(18.0),
        );
        let error = form.error.then(|| {
            layout_text(
                ui.ctx(),
                copy.mismatch,
                FontId::new(12.5, fonts::regular()),
                palette.red,
                inner_w,
                Some(18.0),
            )
        });
        let id_label_h = id_label.size().y;
        let id_h = id.size().y;
        let error_h = error.as_ref().map(|galley| 6.0 + galley.size().y).unwrap_or(0.0);
        let input_h = 36.0;
        let fields_h = id_label_h + 4.0 + id_h + 10.0 + input_h + error_h + 14.0 + CONTROL_HEIGHT;
        let (card, mut y) = confirmation_card(app, ui, width, copy.title, copy.description, fields_h);
        let painter = ui.painter().clone();
        let x = card.left() + pad;
        painter.galley(Pos2::new(x, y), id_label, Color32::PLACEHOLDER);
        y += id_label_h + 4.0;
        painter.galley(Pos2::new(x, y), id, Color32::PLACEHOLDER);
        y += id_h + 10.0;
        let dialog_id = Id::unique((copy.popup, form.id.as_str()));
        let input_id = dialog_id.with("input");
        let input_rect = Rect::from_min_size(Pos2::new(x, y), Vec2::new(inner_w, input_h));
        if std::mem::take(&mut form.focus) {
            ui.memory_mut(|memory| memory.request_focus(input_id));
            // Opening a form reveals its card immediately. Reading travel lives in `motion::travel`
            // (the log's find/timeline jumps); egui's distance-based scroll clock belongs to no
            // Barehand surface.
            barehand_ui::widgets::scroll_to_rect_now(ui, card, egui::Align::Center);
        }
        text_input_at(ui, input_rect, input_id, &mut form.draft, "", false, palette);
        y += input_h;
        if let Some(error) = error {
            y += 6.0;
            painter.galley(Pos2::new(x, y), error, Color32::PLACEHOLDER);
        }
        confirmation_actions(app, ui, card, dialog_id, copy.action, ButtonKind::Danger)
    });
    if cancel || close {
        *state = None;
        return false;
    }
    form.confirmed(submit)
}

/// Right-align the actions, or stack them at full width. Copy stays last even when
/// the workspace is shared and there is no Move button.
fn workspace_promote_buttons(width: f32, cancel: f32, move_w: Option<f32>, copy: f32) -> (Rect, Option<Rect>, Rect) {
    let total = cancel + 8.0 + move_w.map_or(0.0, |w| w + 8.0) + copy;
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
    (next(cancel), move_w.map(&mut next), next(copy))
}

fn draw_workspace_promote_confirmation(
    app: &mut App,
    ui: &mut Ui,
    state: &mut SettingsState,
    item: &WorkspaceItem,
    width: f32,
    palette: Palette,
) {
    let language = app.cfg.language;
    let pad = CONFIRMATION_PAD;
    let inner_w = (width - pad * 2.0).max(20.0);
    // A single live owner can still share its workspace with a conversation in Trash.
    let can_move = item.owners == 1 && item.open.is_some();
    let title = t(
        language,
        "Move or copy files to a new project",
        "移动或复制文件到新项目",
    );
    let desc = if can_move {
        t(
            language,
            "The conversation stays here. Copy keeps the originals and skips .git. Move closes workspace terminals and moves all files, so old links may break.",
            "对话会留在原工作区。复制会保留原文件，跳过 .git；移动会关闭工作区终端并移走所有文件（包括 .git），旧链接可能失效。",
        )
    } else {
        t(
            language,
            "This workspace is shared, so you can only copy its files. Copy skips .git and leaves the original files and conversations in place.",
            "这个工作区由多个对话共用，只能复制文件。复制时会跳过 .git，原文件和对话都留在原处。",
        )
    };
    let source = layout_text(
        ui.ctx(),
        &match language {
            Language::Chinese => format!("来源 {}", shorten_path(&item.path)),
            Language::English => format!("From {}", shorten_path(&item.path)),
        },
        FontId::new(12.0, fonts::regular()),
        palette.faint,
        inner_w,
        Some(18.0),
    );
    let error = state.workspace_promote_error.as_ref().map(|text| {
        layout_text(
            ui.ctx(),
            text,
            FontId::new(12.5, fonts::regular()),
            palette.red,
            inner_w,
            Some(18.5),
        )
    });
    let source_h = source.size().y;
    let error_h = error.as_ref().map(|galley| 6.0 + galley.size().y).unwrap_or(0.0);
    let input_h = 36.0;
    let cancel_label = t(language, "Cancel", "取消");
    let copy_label = t(language, "Copy", "复制");
    let move_label = t(language, "Move", "移动");
    let (cancel_rect, move_rect, copy_rect) = workspace_promote_buttons(
        inner_w,
        button_width(ui, cancel_label, None),
        can_move.then(|| button_width(ui, move_label, None)),
        button_width(ui, copy_label, None),
    );
    let footer_h = copy_rect.bottom();
    let body_h = source_h + 14.0 + input_h + error_h + 14.0 + footer_h;
    let (card, mut y) = confirmation_card(app, ui, width, title, desc, body_h);
    let painter = ui.painter().clone();
    let x = card.left() + pad;
    painter.galley(Pos2::new(x, y), source, Color32::PLACEHOLDER);
    y += source_h + 14.0;
    let input_id = Id::unique(("settings-workspace-destination", item.id.as_str()));
    let input_rect = Rect::from_min_size(Pos2::new(x, y), Vec2::new(inner_w, input_h));
    if state.workspace_promote_focus {
        ui.memory_mut(|memory| memory.request_focus(input_id));
        state.workspace_promote_focus = false;
        // Immediate reveal, same policy as the other jump-to-card forms.
        barehand_ui::widgets::scroll_to_rect_now(ui, card, egui::Align::Center);
    }
    if text_input_at(
        ui,
        input_rect,
        input_id,
        &mut state.workspace_destination,
        t(language, "Full path to the new folder", "新文件夹的完整路径"),
        false,
        palette,
    ) {
        state.workspace_promote_error = None;
    }
    y += input_h;
    if let Some(galley) = error {
        y += 6.0;
        painter.galley(Pos2::new(x, y), galley, Color32::PLACEHOLDER);
    }
    let footer = Vec2::new(x, card_footer_top(card, pad, footer_h));
    let cancel = button_at(
        ui,
        cancel_rect.translate(footer),
        cancel_label,
        ButtonKind::Secondary,
        Id::unique(("settings-workspace-promote-cancel", item.id.as_str())),
        palette,
    );
    let move_files = move_rect.is_some_and(|rect| {
        button_at(
            ui,
            rect.translate(footer),
            move_label,
            ButtonKind::Danger,
            Id::unique(("settings-workspace-promote-move", item.id.as_str())),
            palette,
        )
    });
    let copy = button_at(
        ui,
        copy_rect.translate(footer),
        copy_label,
        ButtonKind::Primary,
        Id::unique(("settings-workspace-promote-copy", item.id.as_str())),
        palette,
    );
    if cancel {
        state.clear_workspace_promote();
        return;
    }
    if !copy && !move_files {
        return;
    }
    if state.workspace_destination.trim().is_empty() {
        state.workspace_promote_error = Some(
            t(
                language,
                "Enter the new project folder’s full path.",
                "请填写新项目文件夹的完整路径。",
            )
            .to_owned(),
        );
        state.workspace_promote_focus = true;
        return;
    }
    if app.workspace_busy(&item.path) {
        state.workspace_promote_error = Some(
            t(
                language,
                "A session is working in this folder.",
                "有会话正在此文件夹中工作。",
            )
            .to_owned(),
        );
        return;
    }
    let shared = t(
        language,
        "This workspace is shared with another conversation or Trash entry. Copy it instead, so the other conversation keeps its files.",
        "此工作区与其他对话或回收站条目共享。请改用复制，让另一个对话保留它的文件。",
    );
    let source = item.path.clone();
    let destination = PathBuf::from(state.workspace_destination.trim());
    let owner = item.open.clone();
    let store = app.store.clone();
    let result = app.storage.start(ui.ctx(), Some(&item.path), move || {
        // Move preflight stays read-only until ownership and activity checks succeed.
        let target = workspace_destination(&source, &destination, language, !move_files)?;
        if move_files {
            let owner = owner.ok_or_else(|| shared.to_owned())?;
            if storage::workspace_has_other_owner(&store, &source, Some(&owner.id)).map_err(|e| e.to_string())?
                || !store
                    .load(&owner.id)
                    .is_ok_and(|meta| meta.project.is_none() && crate::same_file_path(Path::new(&meta.cwd), &source))
            {
                return Err(shared.to_owned());
            }
            if source.join(".git").is_file() {
                return Err(t(
                    language,
                    "This is a linked worktree. Manage its location in Git instead.",
                    "这是链接的工作树，请在 Git 中管理它的位置。",
                )
                .to_owned());
            }
            return Ok(Change::MoveReady { source, target });
        }
        copy_workspace_tree(&source, &target, true).map_err(|e| {
            super::super::detail_text(language, "The workspace could not be copied", "无法复制工作区", &e)
        })?;
        Ok(Change::Project(target))
    });
    if let Err(error) = result {
        state.workspace_promote_error = Some(error.to_string());
    }
}

fn workspace_destination(
    source: &Path,
    path: &Path,
    language: Language,
    create_parents: bool,
) -> Result<PathBuf, String> {
    use std::path::Component;
    if !path.is_absolute() {
        return Err(t(language, "Choose an absolute destination path.", "请选择绝对目标路径。").to_owned());
    }
    // Never append a parent traversal or another drive prefix to a canonical path.
    if path.file_name().is_none()
        || path.components().any(|part| match part {
            Component::ParentDir => true,
            Component::Normal(name) => name.to_string_lossy().contains(':'),
            _ => false,
        })
    {
        return Err(t(
            language,
            "Enter a new folder path without '..'.",
            "请输入不含“..”的新文件夹路径。",
        )
        .to_owned());
    }
    let folder_error = |error| {
        super::super::detail_text(
            language,
            "Could not prepare the destination folder",
            "无法准备目标文件夹",
            &error,
        )
    };
    // Resolve the closest existing ancestor before creating anything. Only NotFound
    // means a missing component: unreadable folders and dangling links are not gaps.
    let mut ancestor = path;
    let mut missing = Vec::new();
    while let Err(error) = ancestor.symlink_metadata() {
        if error.kind() != std::io::ErrorKind::NotFound {
            return Err(folder_error(error));
        }
        let (Some(name), Some(parent)) = (ancestor.file_name(), ancestor.parent()) else {
            return Err(folder_error(error));
        };
        missing.push(name);
        ancestor = parent;
    }
    let Some((name, parents)) = missing.split_first() else {
        return Err(t(
            language,
            "The destination already exists. Choose a new name; nothing was overwritten.",
            "目标已存在。请换一个新名称；没有覆盖任何内容。",
        )
        .to_owned());
    };
    let mut parent = ancestor.canonicalize().map_err(folder_error)?;
    if !parent.is_dir() {
        return Err(t(
            language,
            "A file is in the way of the new folder.",
            "目标路径中有同名文件，无法创建文件夹。",
        )
        .to_owned());
    }
    let canonical_source = source.canonicalize().map_err(|error| match language {
        Language::Chinese => format!("无法读取工作区：{error}"),
        Language::English => format!("The workspace could not be read: {error}"),
    })?;
    if path.starts_with(source) || parent.starts_with(canonical_source) {
        return Err(t(
            language,
            "Choose a destination outside the source workspace.",
            "请选择源工作区之外的目标位置。",
        )
        .to_owned());
    }
    // Refuse a concurrent creator instead of traversing an unexpected junction. The
    // transfer still publishes the final folder in one rename, not a partial copy.
    for part in parents.iter().rev() {
        parent.push(part);
        if create_parents {
            std::fs::create_dir(&parent).map_err(folder_error)?;
        }
    }
    Ok(parent.join(name))
}

fn transfer_sibling(path: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    path.with_file_name(format!(
        ".barehand-transfer-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Build the copy out of sight. A destination that appears during the copy is never ours
/// to clean up, nor is an already published project if sidebar registration later fails.
fn copy_workspace_tree(source: &Path, target: &Path, skip_git: bool) -> std::io::Result<()> {
    let staging = transfer_sibling(target);
    std::fs::create_dir(&staging)?;
    let result = copy_workspace_contents(source, &staging, skip_git).and_then(|()| std::fs::rename(&staging, target));
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    result
}

fn copy_workspace_contents(source: &Path, target: &Path, skip_git: bool) -> std::io::Result<()> {
    use std::os::windows::fs::{FileTypeExt, MetadataExt};
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

    let mut folders = vec![(source.to_path_buf(), target.to_path_buf())];
    while let Some((from, to)) = folders.pop() {
        if std::fs::symlink_metadata(&from)?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err(std::io::Error::other(format!(
                "unsupported linked directory {}",
                from.display()
            )));
        }
        for entry in std::fs::read_dir(&from)? {
            let entry = entry?;
            let name = entry.file_name();
            if skip_git && name.eq_ignore_ascii_case(".git") {
                continue;
            }
            let kind = entry.file_type()?;
            let destination = to.join(&name);
            if kind.is_symlink_dir() {
                std::os::windows::fs::symlink_dir(std::fs::read_link(entry.path())?, destination)?;
            } else if kind.is_symlink_file() {
                std::os::windows::fs::symlink_file(std::fs::read_link(entry.path())?, destination)?;
            } else if kind.is_dir() {
                std::fs::create_dir(&destination)?;
                folders.push((entry.path(), destination));
            } else if kind.is_file() {
                std::fs::copy(entry.path(), destination)?;
            } else {
                return Err(std::io::Error::other(format!(
                    "unsupported entry {}",
                    entry.path().display()
                )));
            }
        }
    }
    Ok(())
}

fn move_workspace_tree(source: &Path, target: &Path) -> std::io::Result<()> {
    match std::fs::rename(source, target) {
        Ok(()) => {
            if let Err(error) = std::fs::create_dir_all(source) {
                let _ = std::fs::rename(target, source);
                return Err(error);
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::CrossesDevices => move_across_volumes(source, target),
        Err(error) => Err(error),
    }
}

/// Isolate the tree first: new writes to the working folder must not be swept away after a
/// long copy. Once published, the complete destination is the only safe rollback boundary.
fn move_across_volumes(source: &Path, target: &Path) -> std::io::Result<()> {
    let original = transfer_sibling(source);
    std::fs::rename(source, &original)?;
    if let Err(error) = std::fs::create_dir(source) {
        let _ = std::fs::rename(&original, source);
        return Err(error);
    }
    if let Err(error) = copy_workspace_tree(&original, target, false) {
        if std::fs::remove_dir(source)
            .and_then(|()| std::fs::rename(&original, source))
            .is_err()
        {
            return Err(std::io::Error::other(format!(
                "{error}; original files kept at {}",
                original.display()
            )));
        }
        return Err(error);
    }
    std::fs::remove_dir_all(&original).map_err(|error| {
        std::io::Error::other(format!(
            "{} was copied in full; could not finish cleaning up {}: {error}",
            target.display(),
            original.display()
        ))
    })
}

pub(super) fn draw_trash_page(app: &mut App, ui: &mut Ui, state: &mut SettingsState, width: f32, palette: Palette) {
    let language = app.cfg.language;
    if show_folder_progress(app, ui, width, palette) {
        return;
    }
    if app.storage.trash.needs_load() {
        let store = app.store.clone();
        app.storage
            .trash
            .update(ui.ctx(), move |_, cancel| storage::collect_trash(&store, cancel));
    }
    let Some(items) = app.storage.trash.value.clone() else {
        inventory_placeholder(ui, width, palette, language, app.storage.trash.error.as_deref());
        return;
    };
    if state
        .trash_confirm
        .as_ref()
        .is_some_and(|form| !items.iter().any(|item| item.id == form.id))
    {
        state.trash_confirm = None;
    }
    if items.is_empty() {
        empty_card(ui, width, palette, t(language, "Trash is empty.", "回收站是空的。"));
        trash_note(ui, width, language, palette);
        return;
    }
    let restore_label = t(language, "Restore", "恢复");
    let delete_label = t(language, "Delete for good", "永久删除");
    let restore_w = button_width(ui, restore_label, None);
    let delete_w = button_width(ui, delete_label, None);
    let control_w = restore_w + 8.0 + delete_w;
    let specs: Vec<RowSpec> = items
        .iter()
        .map(|item| RowSpec {
            title: item.title(language),
            desc: Some(item.detail(language)),
            control_width: control_w,
            extra_height: 0.0,
        })
        .collect();
    let mut restore: Option<String> = None;
    for (control, item) in draw_rows(ui, width, &specs, palette).into_iter().zip(items.iter()) {
        let restore_rect = Rect::from_min_size(control.min, Vec2::new(restore_w, CONTROL_HEIGHT));
        let delete_rect = Rect::from_min_size(
            Pos2::new(control.right() - delete_w, control.top()),
            Vec2::new(delete_w, CONTROL_HEIGHT),
        );
        if button_at(
            ui,
            restore_rect,
            restore_label,
            ButtonKind::Secondary,
            Id::unique(("settings-trash-restore", item.id.as_str())),
            palette,
        ) {
            restore = Some(item.id.clone());
        } else if button_at(
            ui,
            delete_rect,
            delete_label,
            ButtonKind::Danger,
            Id::unique(("settings-trash-delete", item.id.as_str())),
            palette,
        ) {
            state.trash_confirm = Some(IdConfirmation::new(&item.id));
        }
    }
    if let Some(id) = restore {
        if app.store.restore(&id).is_ok() {
            app.reload_session(&id);
            app.notify(t(language, "Conversation restored", "对话已恢复"), 3.0, Some("check"));
            state.trash_confirm = None;
            app.storage.invalidate();
        } else {
            app.notify(
                t(language, "That conversation could not be restored", "该对话无法恢复"),
                3.0,
                None,
            );
        }
        return;
    }
    if let Some(form) = &state.trash_confirm
        && let Some(item) = items.iter().find(|item| item.id == form.id)
    {
        let description = match language {
            Language::Chinese => format!("“{}” 将无法再恢复。", item.title(language)),
            Language::English => format!("“{}” will no longer be restorable.", item.title(language)),
        };
        if confirm_removal(
            app,
            ui.ctx(),
            &mut state.trash_confirm,
            Removal {
                popup: "settings-trash-confirm",
                title: t(language, "Delete this conversation for good?", "要永久删除这个对话吗？"),
                description: &description,
                id_label: t(language, "Conversation ID", "对话 ID"),
                mismatch: t(
                    language,
                    "The conversation ID does not match. Type it exactly.",
                    "对话 ID 不匹配，请完全按原样输入。",
                ),
                action: delete_label,
            },
        ) {
            let id = item.id.clone();
            let workspace = app.paths.root().join("conversations").join(&id);
            if app.workspace_busy(&workspace) {
                return app.notice_l("A session is working in this folder.", "有会话正在此文件夹中工作。");
            }
            let store = app.store.clone();
            let projects = app.cfg.projects.clone();
            if let Err(error) = app.storage.start(ui.ctx(), Some(&workspace), move || {
                storage::remove_trashed(&store, &id).map_err(|e| {
                    super::super::detail_text(language, "That conversation could not be deleted", "该对话无法删除", &e)
                })?;
                let warning = storage::remove_unowned_workspace(&store, &projects, &id)
                    .err()
                    .map(|e| e.to_string());
                Ok(Change::Deleted(warning))
            }) {
                app.notice_with("That conversation could not be deleted", "该对话无法删除", error);
            } else {
                state.trash_confirm = None;
                return;
            }
        }
    }
    trash_note(ui, width, language, palette);
}

fn trash_id_matches(typed: &str, id: &str) -> bool {
    typed.trim() == id
}

fn trash_note(ui: &mut Ui, width: f32, language: Language, palette: Palette) {
    ui.add_space(14.0);
    let note = layout_text(
        ui.ctx(),
        t(
            language,
            "Restoring brings back the history, attachments and snapshots. Deleting for good does not touch the files a conversation changed.",
            "恢复会带回历史、附件和快照。永久删除不会改动该对话修改过的文件。",
        ),
        FontId::new(13.0, fonts::regular()),
        palette.muted,
        width,
        Some(13.0 * 1.55),
    );
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, note.size().y), Sense::hover());
    ui.painter().galley(rect.min, note, Color32::PLACEHOLDER);
}

fn copyright_years() -> String {
    copyright_years_at(now_unix())
}

fn copyright_years_at(now: f64) -> String {
    let (year, _, _) = civil_from_days(now.div_euclid(86_400.0) as i64);
    if year <= 2026 {
        "2026".to_owned()
    } else {
        format!("2026-{year}")
    }
}

pub(super) fn draw_about_page(app: &mut App, ui: &mut Ui, width: f32, palette: Palette) {
    let language = app.cfg.language;
    let version = env!("CARGO_PKG_VERSION");
    let title = format!("Barehand {version}");
    let title_galley = layout_text(
        ui.ctx(),
        &title,
        FontId::new(15.0, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
        width - 80.0,
        Some(23.25),
    );
    let tagline = layout_text(
        ui.ctx(),
        t(
            language,
            "One loop, one shell tool, and a transcript the model edits itself.",
            "一个循环、一个 shell 工具，以及由模型自行编辑的转录。",
        ),
        FontId::new(13.0, fonts::regular()),
        palette.muted,
        width - 80.0,
        Some(20.15),
    );
    // The title and its tagline are a stacked pair like every other stack on this page: 2 px
    // between their line boxes, not zero.
    let content_h = title_galley.size().y + 2.0 + tagline.size().y;
    let hero_h = 62.0_f32.max(content_h + 12.0);
    let (hero, _) = ui.allocate_exact_size(Vec2::new(width, hero_h), Sense::hover());
    let tile = Rect::from_min_size(Pos2::new(hero.left(), hero.center().y - 26.0), Vec2::new(52.0, 52.0));
    if let Some(texture) = app.brand.icon(ui.ctx(), 52.0) {
        ui.painter().add(egui::Shape::image(
            texture.id(),
            tile,
            Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        ));
    } else if let Some(texture) = app.brand.mark(ui.ctx(), 34.0) {
        let mark_rect = Rect::from_center_size(tile.center(), Vec2::new(34.0 / MARK_ASPECT, 34.0));
        ui.painter().add(egui::Shape::image(
            texture.id(),
            mark_rect,
            Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        ));
    }
    let text_top = hero.center().y - content_h * 0.5;
    let text_x = hero.left() + 52.0 + 16.0;
    ui.painter()
        .galley(Pos2::new(text_x, text_top), title_galley.clone(), Color32::PLACEHOLDER);
    ui.painter().galley(
        Pos2::new(text_x, text_top + title_galley.size().y + 2.0),
        tagline,
        Color32::PLACEHOLDER,
    );

    let _ = section_head(
        app,
        ui,
        width,
        t(language, "Health", "健康状态"),
        None,
        SectionLead::BetweenSections,
        palette,
    );
    let (settings_value, settings_desc) = settings_file_health(app, language);
    let (shell_value, shell_desc) = shell_health(app, language);
    let (usable, configured, services) = connection_counts(app);
    let models_value = match language {
        Language::Chinese => format!("{usable} 个可用"),
        Language::English => format!("{usable} usable"),
    };
    let models_desc = if usable == 0 {
        t(
            language,
            "No model connection is ready. Add or repair one in Models.",
            "没有就绪的模型连接。请在“模型”页添加或修复。",
        )
        .to_owned()
    } else {
        let mut text = match language {
            Language::Chinese => format!("{services} 个服务中已配置 {configured} 个"),
            Language::English => format!("{configured} configured of {services} services"),
        };
        if let Some(default) = &app.cfg.default_model {
            text.push_str(&match language {
                Language::Chinese => format!(" · 默认 {default}"),
                Language::English => format!(" · default {default}"),
            });
        }
        text
    };
    let data_value = match language {
        Language::Chinese => format!("{} 个活跃", app.sessions.len()),
        Language::English => format!("{} active", app.sessions.len()),
    };
    if !app.storage.busy() && app.storage.trash.needs_load() {
        let store = app.store.clone();
        app.storage
            .trash
            .update(ui.ctx(), move |_, cancel| storage::collect_trash(&store, cancel));
    }
    let trash = about_trash_count(app);
    let data_desc = match language {
        Language::Chinese => format!(
            "回收站 {trash} 个 · 项目 {} 个 · {}",
            app.cfg.projects.len(),
            shorten_path(app.paths.root()),
        ),
        Language::English => format!(
            "{trash} in Trash · {} projects · {}",
            app.cfg.projects.len(),
            shorten_path(app.paths.root()),
        ),
    };
    let health_rows = [
        (t(language, "Settings file", "设置文件"), settings_value, settings_desc),
        (t(language, "PowerShell", "PowerShell"), shell_value, shell_desc),
        (t(language, "Models", "模型"), models_value, models_desc),
        (t(language, "Conversations", "对话"), data_value, data_desc),
    ];
    let health_value_w = 190.0;
    let specs = health_rows.each_ref().map(|(title, _, desc)| RowSpec {
        title,
        desc: Some(desc.as_str()),
        control_width: health_value_w,
        extra_height: 0.0,
    });
    for (control, (_, value, _)) in draw_rows(ui, width, &specs, palette).into_iter().zip(&health_rows) {
        draw_right_value(ui, control, value, palette);
    }

    let _ = section_head(
        app,
        ui,
        width,
        t(language, "Where things are", "文件位置"),
        None,
        SectionLead::BetweenSections,
        palette,
    );
    let settings_path = app.paths.config_file();
    let conversations_path = app.paths.sessions_dir();
    let commands_path = app.paths.root().join("commands");
    let copy_label = t(language, "Copy path", "复制路径");
    let copy_w = button_width(ui, copy_label, None);
    let open_label = t(language, "Open file", "打开文件");
    let open_w = button_width(ui, open_label, None);
    let settings_control_w = open_w + 8.0 + copy_w;
    // Display the `~`-shortened path; copy the real one, which the shell and Explorer resolve.
    let rows_data = [
        (t(language, "Settings", "设置"), settings_path),
        (t(language, "Conversations", "对话"), conversations_path),
        (t(language, "Commands", "命令"), commands_path),
    ];
    let display_paths = rows_data.each_ref().map(|(_, path)| shorten_path(path));
    let specs = std::array::from_fn::<_, 3, _>(|index| RowSpec {
        title: rows_data[index].0,
        desc: Some(display_paths[index].as_str()),
        // The settings file row offers Open file beside Copy path, like upstream.
        control_width: if index == 0 { settings_control_w } else { copy_w },
        extra_height: 0.0,
    });
    for (index, area) in draw_rows(ui, width, &specs, palette).into_iter().enumerate() {
        if index == 0 {
            let open_rect = Rect::from_min_max(area.min, Pos2::new(area.left() + open_w, area.bottom()));
            if button_at_enabled(
                ui,
                open_rect,
                open_label,
                ButtonKind::Secondary,
                Id::unique("settings-about-open-config"),
                palette,
                !app.profile_writes.open,
            ) {
                app.profile_writes.open = true;
            }
        }
        let copy_rect = Rect::from_min_max(
            Pos2::new((area.right() - copy_w).max(area.left()), area.top()),
            area.max,
        );
        if button_at(
            ui,
            copy_rect,
            copy_label,
            ButtonKind::Secondary,
            Id::unique(("settings-about-copy", rows_data[index].0)),
            palette,
        ) {
            ui.ctx().copy_text(rows_data[index].1.display().to_string());
            app.notify(t(language, "Path copied", "路径已复制"), 2.0, None);
        }
    }

    let _ = section_head(
        app,
        ui,
        width,
        t(language, "Build", "构建"),
        None,
        SectionLead::BetweenSections,
        palette,
    );
    let build_label = if cfg!(debug_assertions) {
        t(language, "debug", "调试")
    } else {
        t(language, "release", "发布")
    };
    let platform = format!("{} · {}", std::env::consts::OS, std::env::consts::ARCH);
    let build_rows = [
        (t(language, "Version", "版本"), version.to_owned()),
        (t(language, "Build", "构建类型"), build_label.to_owned()),
        (t(language, "Platform", "平台"), platform),
        (
            t(language, "Copyright", "版权"),
            format!("© {} Barehand Contributors, Under the MIT License", copyright_years()),
        ),
        (
            t(language, "Provider marks", "服务图标"),
            t(language, "LobeHub Icons (see NOTICE)", "LobeHub Icons（见 NOTICE）").to_owned(),
        ),
    ];
    let value_w = 360.0;
    let specs = build_rows.each_ref().map(|(title, _)| RowSpec {
        title,
        desc: None,
        control_width: value_w,
        extra_height: 0.0,
    });
    for (control, (_, value)) in draw_rows(ui, width, &specs, palette).into_iter().zip(&build_rows) {
        draw_right_value(ui, control, value, palette);
    }

    let _ = section_head(
        app,
        ui,
        width,
        t(language, "Diagnostics", "诊断"),
        None,
        SectionLead::BetweenSections,
        palette,
    );
    let diagnostics_label = t(language, "Copy diagnostics", "复制诊断信息");
    let copy_diag_w = button_width(ui, diagnostics_label, None);
    let specs = [RowSpec {
        title: t(language, "Report", "报告"),
        desc: Some(t(
            language,
            "A plain-text summary of this build, settings health and counts. It never includes API keys or message text.",
            "关于本次构建、设置状态和数量的纯文本摘要。不会包含 API 密钥或消息内容。",
        )),
        control_width: copy_diag_w,
        extra_height: 0.0,
    }];
    let controls = draw_rows(ui, width, &specs, palette);
    if button_at(
        ui,
        controls[0],
        diagnostics_label,
        ButtonKind::Secondary,
        Id::unique("settings-about-diagnostics"),
        palette,
    ) {
        let report = diagnostics_report(app);
        ui.ctx().copy_text(report);
        app.notify(t(language, "Diagnostics copied", "诊断信息已复制"), 2.0, Some("check"));
    }
}

/// Archived conversations remain live. Only the Trash inventory counts as deleted.
fn about_trash_count(app: &App) -> String {
    let trash = &app.storage.trash;
    match &trash.value {
        Some(rows) => rows.len().to_string(),
        None if trash.error.is_some() => "—".into(),
        None => "…".into(),
    }
}

fn settings_file_health(app: &App, language: Language) -> (String, String) {
    let mut parts: Vec<String> = Vec::new();
    let status = if app.config_error.is_some() {
        t(language, "Save error", "保存错误")
    } else if let Some(recovery) = &app.config_recovery {
        if recovery.used_backup {
            t(language, "Recovered", "已恢复")
        } else {
            t(language, "Defaults", "使用默认值")
        }
    } else {
        t(language, "OK", "正常")
    };
    if let Some(recovery) = &app.config_recovery {
        parts.push(if recovery.used_backup {
            t(
                language,
                "The last readable backup was restored.",
                "已恢复最近可读的备份。",
            )
            .to_owned()
        } else {
            t(
                language,
                "No readable backup was found; defaults are in use.",
                "没有找到可读的备份，正在使用默认值。",
            )
            .to_owned()
        });
        if let Some(file) = &recovery.quarantine {
            parts.push(match language {
                Language::Chinese => format!("无法读取的文件已保留为 {}。", file.display()),
                Language::English => {
                    format!("The unreadable file is kept as {}.", file.display())
                }
            });
        }
        parts.push(match language {
            Language::Chinese => format!("读取错误：{}", recovery.reason),
            Language::English => format!("Load error: {}", recovery.reason),
        });
        if let Some(error) = &recovery.restore_error {
            parts.push(match language {
                Language::Chinese => {
                    format!("恢复后的设置无法写回：{error}")
                }
                Language::English => {
                    format!("The restored settings could not be written back: {error}")
                }
            });
        }
    }
    if let Some(error) = &app.config_error {
        parts.push(match language {
            Language::Chinese => format!("最近的保存错误：{error}"),
            Language::English => format!("Latest save error: {error}"),
        });
    }
    if parts.is_empty() {
        parts.push(
            t(
                language,
                "No read or write error in this session.",
                "本次会话没有读写错误。",
            )
            .to_owned(),
        );
    }
    (status.to_owned(), parts.join(" "))
}

fn shell_health(app: &App, language: Language) -> (String, String) {
    let Some(engine) = &app.engine else {
        return (
            t(language, "Missing", "缺失").to_owned(),
            t(
                language,
                "PowerShell 7 or Windows PowerShell 5.1 was not found.",
                "未找到 PowerShell 7 或 Windows PowerShell 5.1。",
            )
            .to_owned(),
        );
    };
    let product = if engine.version.trim().is_empty() {
        engine.product.clone()
    } else {
        format!("{} {}", engine.product, engine.version.trim())
    };
    (
        engine.category.label().to_owned(),
        format!("{product} · {}", shorten_path(&engine.path)),
    )
}

fn connection_counts(app: &App) -> (usize, usize, usize) {
    let usable = app
        .connections
        .iter()
        .filter(|connection| connection.connected && !connection.models.is_empty())
        .count();
    let configured = app
        .connections
        .iter()
        .filter(|connection| connection.config.is_some())
        .count();
    (usable, configured, app.connections.len())
}

fn diagnostics_report(app: &App) -> String {
    let (settings_status, settings_detail) = settings_file_health(app, Language::English);
    let (shell_status, shell_detail) = shell_health(app, Language::English);
    let (usable, configured, services) = connection_counts(app);
    let backup = crate::config_health::backup_file(&app.paths);
    let build = if cfg!(debug_assertions) { "debug" } else { "release" };
    [
        format!(
            "Barehand {} ({build}, {}/{})",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH
        ),
        format!("Settings: {settings_status} — {settings_detail}"),
        format!("Settings file: {}", app.paths.config_file().display()),
        format!(
            "Settings backup: {} ({})",
            backup.display(),
            if backup.is_file() { "present" } else { "missing" }
        ),
        format!("Data folder: {}", app.paths.root().display()),
        format!("Commands folder: {}", app.paths.root().join("commands").display()),
        format!(
            "Conversations: {} active, {} in Trash, {} projects",
            app.sessions.len(),
            about_trash_count(app),
            app.cfg.projects.len()
        ),
        format!(
            "Models: {usable} usable, {configured} configured, {services} services; default {}",
            app.cfg.default_model.as_deref().unwrap_or("none")
        ),
        format!("Shell: {shell_status} — {shell_detail}"),
        format!("MCP servers: {}", app.cfg.mcp_servers.len()),
        format!(
            "Side Chat: {} lanes, {} running",
            app.side_chats.len(),
            app.side_running.len()
        ),
    ]
    .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::temp_dir as workspace_test_dir;

    #[test]
    fn confirmation_viewport_grows_for_validation_and_shrinks_to_the_screen() {
        let ctx = Context::default();
        barehand_ui::motion::set_enabled(&ctx, false);
        let mut measured = Rect::NOTHING;
        for (screen_h, body_h) in [(820.0, 250.0), (820.0, 310.0), (220.0, 310.0), (820.0, 250.0)] {
            for _ in 0..3 {
                let output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, screen_h))),
                        ..Default::default()
                    },
                    |_ui| {
                        confirmation_popup(&ctx, "growth-test", |ui| {
                            measured = ui.clip_rect();
                            let _ = ui.allocate_exact_size(Vec2::new(396.0, body_h), Sense::hover());
                        });
                    },
                );
                output.drop_without_applying_deltas();
            }
            assert!(
                measured.height() >= body_h.min(screen_h - 24.0) - 1.0,
                "screen {screen_h}, body {body_h}, clip {measured:?}"
            );
            assert!(measured.height() <= screen_h, "dialog escaped viewport");
        }
    }

    #[test]
    fn form_popup_fades_in_and_replays_an_eased_exit_that_never_takes_input() {
        use barehand_ui::motion;

        let ctx = Context::default();
        motion::set_enabled(&ctx, true);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0));
        let palette = Palette::dark();
        let mut body_calls = 0u32;
        let frame = |time: f64, open: bool, body_calls: &mut u32| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    if open {
                        let _ = form_popup(
                            ui.ctx(),
                            "form-popup-motion-test",
                            PopupFrame {
                                area: screen,
                                width: 360.0,
                                body_max_height: 240.0,
                            },
                            palette,
                            true,
                            |ui, _| {
                                *body_calls += 1;
                                // A distinctive size identifies the painted panel body in the
                                // output, including its replayed ghost.
                                let (rect, _) = ui.allocate_exact_size(Vec2::new(37.0, 23.0), Sense::hover());
                                ui.painter().rect_filled(rect, 0.0, Color32::WHITE);
                            },
                        );
                    }
                    motion::sweep_foreground(ui.ctx(), screen);
                },
            );
            let marker = output.shapes.iter().find_map(|clipped| match &clipped.shape {
                egui::Shape::Rect(rect)
                    if (rect.rect.width() - 37.0).abs() < 0.5 && (rect.rect.height() - 23.0).abs() < 0.5 =>
                {
                    Some((rect.fill, clipped.transform_after_tessellation))
                }
                _ => None,
            });
            output.textures_delta.clear();
            (marker, output.platform_output.num_completed_passes)
        };

        // The first pass may be Area sizing; by the next frame the panel is painted at a
        // partially-eased opacity.
        let _ = frame(0.0, true, &mut body_calls);
        let (during_entry, _) = frame(0.05, true, &mut body_calls);
        let (alpha, _) = during_entry.expect("the entering panel paints its body");
        assert!(alpha.a() > 0 && alpha.a() < 255, "entrance opacity is still animating");
        let (settled, _) = frame(0.30, true, &mut body_calls);
        assert_eq!(settled.expect("settled panel").0.a(), 255);
        let calls_before_close = body_calls;

        // Closing: the same frame re-paints the last frame as a paint-only ghost.
        let (first_exit, _) = frame(0.32, false, &mut body_calls);
        assert_eq!(body_calls, calls_before_close, "a closed form stops taking input");
        assert_eq!(first_exit.expect("exit starts at once").0.a(), 255);
        let (mid_exit, _) = frame(0.42, false, &mut body_calls);
        let (fill, transform) = mid_exit.expect("the exit ghost holds the panel");
        assert!(fill.a() < 255, "the exit ghost fades");
        assert_ne!(transform, egui::emath::TSTransform::IDENTITY, "the exit ghost moves");
        assert!(
            ctx.layer_id_at(screen.center())
                .is_none_or(|layer| layer.order != Order::Foreground),
            "the closing ghost is paint-only and leaves no foreground layer to take input: {:?}",
            ctx.layer_id_at(screen.center())
        );
        assert_eq!(body_calls, calls_before_close);
        let (done, _) = frame(0.58, false, &mut body_calls);
        assert!(done.is_none(), "the ghost is released when the exit clock ends");
    }

    #[test]
    fn copyright_years_stop_at_2026_until_the_year_turns() {
        let late_2026 = days_from_civil(2026, 12, 31) as f64 * 86_400.0;
        assert_eq!(copyright_years_at(late_2026), "2026");
        let early_2027 = days_from_civil(2027, 1, 1) as f64 * 86_400.0;
        assert_eq!(copyright_years_at(early_2027), "2026-2027");
    }

    #[test]
    fn trash_ids_must_match_exactly() {
        assert!(trash_id_matches("s_123_ab_0", "s_123_ab_0"));
        assert!(trash_id_matches("  s_123_ab_0\n", "s_123_ab_0"));
        assert!(!trash_id_matches("S_123_AB_0", "s_123_ab_0"));
        assert!(!trash_id_matches("s_123_ab", "s_123_ab_0"));
        assert!(!trash_id_matches("", "s_123_ab_0"));
    }

    #[test]
    fn removal_requires_a_fresh_submission_after_correcting_an_id() {
        let mut form = IdConfirmation::new("s_123");
        assert!(form.focus);
        form.draft.push_str("s_12");
        assert!(!form.confirmed(false));
        assert!(!form.error);
        assert!(!form.confirmed(true));
        assert!(form.error);
        assert!(!form.confirmed(false));
        assert!(form.error);
        form.draft.push('3');
        assert!(!form.confirmed(false));
        assert!(!form.error);
        assert!(form.confirmed(true));
    }

    #[test]
    fn usage_compares_the_current_period_with_the_stretch_before() {
        let day = 86_400.0;
        let cutoff = 1_700_000_000.0;
        let (start, end) = usage_previous_range(UsagePeriod::Week, cutoff + 5.0 * day, cutoff);
        assert_eq!(start, cutoff - 7.0 * day);
        assert_eq!(end, cutoff);

        let march = days_from_civil(2026, 3, 1) as f64 * day;
        let (start, end) = usage_previous_range(UsagePeriod::Month, march + 10.5 * day, march);
        assert_eq!(start, days_from_civil(2026, 2, 1) as f64 * day);
        assert_eq!(end, start + 10.5 * day);
        let (_, clamped) = usage_previous_range(UsagePeriod::Month, march + 30.0 * day, march);
        assert_eq!(clamped, march);

        let january = days_from_civil(2026, 1, 1) as f64 * day;
        let (start, end) = usage_previous_range(UsagePeriod::Year, january + 30.0 * day, january);
        assert_eq!(start, days_from_civil(2025, 1, 1) as f64 * day);
        assert_eq!(end, start + 30.0 * day);
    }

    #[test]
    fn usage_change_labels_round_and_direction() {
        assert_eq!(
            usage_change_text(130.0, 100.0, UsagePeriod::Week, Language::English).as_deref(),
            Some("↑ 30% on the 7 days before")
        );
        assert_eq!(
            usage_change_text(80.0, 100.0, UsagePeriod::Month, Language::English).as_deref(),
            Some("↓ 20% on the same days last month")
        );
        assert_eq!(usage_change_text(1.0, 0.0, UsagePeriod::Year, Language::English), None);
        assert_eq!(usage_model_name(Some(" gpt-x ")), "gpt-x");
        assert_eq!(usage_model_name(None), "Unknown model");
    }

    #[test]
    fn usage_token_totals_stay_compact() {
        assert_eq!(format_usage_tokens(0), "0");
        assert_eq!(format_usage_tokens(999), "999");
        assert_eq!(format_usage_tokens(12_300), "12.3k");
        assert_eq!(format_usage_tokens(1_500_000), "1.50M");
    }

    #[test]
    fn narrow_plan_card_stacks_the_badge_gauge_and_manage_link() {
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        let mut limit = crate::plan_limits::unavailable("");
        limit.name = "Test provider and extended account heading".into();
        limit.plan = Some("long subscription plan".into());
        limit.state = PlanLimitState::Ok;
        limit.manage = Some("https://example.invalid/usage".into());
        let window = RateWindow {
            id: "test".into(),
            minutes: Some(300),
            used_percent: 5.0,
            resets_at: Some(7320.0),
        };
        for dpi in [1.0, 1.25, 1.5, 2.0] {
            ctx.set_pixels_per_point(dpi);
            let width = 126.0;
            let mut height = 0.0;
            let mut output = ctx.run_ui(Default::default(), |ui| {
                ui.set_width(width);
                ui.spacing_mut().item_spacing.y = 0.0;
                let palette = Palette::light();
                draw_usage_limit_header(ui, &limit, width, palette);
                draw_usage_limit_window(ui, &window, width, 0.0, Language::English, palette);
                draw_usage_limit_footer(ui, &limit, width, Language::English, palette);
                height = ui.min_rect().height();
            });
            output.textures_delta.clear();
            let mut last_bottom = 0.0;
            let mut count = 0;
            for shape in output.shapes {
                if let egui::Shape::Text(text) = shape.shape {
                    let rect = Rect::from_min_size(text.pos, text.galley.size());
                    assert!(rect.left() >= -0.5 && rect.right() <= width + 0.5, "{dpi}x {rect:?}");
                    assert!(
                        rect.top() >= last_bottom - 0.5 && rect.bottom() <= height + 0.5,
                        "{dpi}x {rect:?}"
                    );
                    last_bottom = rect.bottom();
                    count += 1;
                }
            }
            assert_eq!(count, 7);
        }
    }

    #[test]
    fn narrow_usage_header_and_metrics_grow_with_wrapped_labels_and_values() {
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        let mut first = ctx.run_ui(egui::RawInput::default(), |_| {});
        first.textures_delta.clear();
        let palette = Palette::light();
        let label_width = usage_header_width(300.0, 180.0);
        assert_eq!(label_width, 60.0);
        let label = layout_text(
            &ctx,
            "Tokens in the last 7 days",
            FontId::new(12.5, fonts::regular()),
            palette.muted,
            label_width,
            Some(19.375),
        );
        let amount = layout_text(
            &ctx,
            "12.3M",
            FontId::new(40.0, fonts::named(fonts::SEMIBOLD)),
            palette.ink,
            240.0,
            Some(40.0),
        );
        let change = layout_text(
            &ctx,
            "↑ 30% on the 7 days before",
            FontId::new(12.5, fonts::regular()),
            palette.muted,
            240.0,
            Some(12.5 * 1.55),
        );
        assert!(
            label.size().y > 19.375,
            "the label must wrap at the width left beside the period control"
        );
        let change_h = 8.0 + change.size().y;
        let header = usage_header_height(label.size().y, amount.size().y.max(40.0), change_h);
        let old_header = 22.0 + 19.375 + 6.0 + 40.0 + change_h;
        assert!(
            header > old_header,
            "a wrapped header label must push the amount and change line down"
        );

        let cell_width = usage_metrics_cell_width(372.0);
        assert_eq!(cell_width, 49.0);
        let metric_label = layout_text(
            &ctx,
            "Uncached input",
            FontId::new(13.0, fonts::regular()),
            palette.muted,
            cell_width,
            Some(19.5),
        );
        let metric_value = layout_text(
            &ctx,
            "123456789",
            FontId::new(18.0, fonts::named(fonts::SEMIBOLD)),
            palette.ink,
            cell_width,
            Some(25.2),
        );
        let metrics = usage_metrics_height(metric_label.size().y, metric_value.size().y);
        let old_metrics = 16.0 + 19.5 + 4.0 + 25.2 + 16.0;
        assert!(
            metrics > old_metrics,
            "wrapped metric labels and values need more than the old fixed strip"
        );
        assert!(metrics >= 16.0 + metric_label.size().y + 4.0 + metric_value.size().y + 16.0);
    }

    #[test]
    fn usage_services_are_named_and_filtered() {
        let no_custom = |_id: &str| None;
        assert_eq!(usage_service_label_with("chatgpt", no_custom), "ChatGPT plan");
        assert_eq!(usage_service_label_with("copilot", no_custom), "GitHub Copilot");
        assert_eq!(usage_service_label_with("openai", no_custom), "OpenAI API");
        assert_eq!(usage_service_label_with("anthropic", no_custom), "Anthropic API");
        assert_eq!(
            usage_service_label_with("bedrock-openai", no_custom),
            "Bedrock (OpenAI API)"
        );
        assert_eq!(usage_service_label_with("bedrock", no_custom), "Amazon Bedrock");
        assert_eq!(usage_service_label_with("azure-openai", no_custom), "Azure OpenAI");
        assert_eq!(
            usage_service_label_with("azure-claude", no_custom),
            "Azure Foundry Claude"
        );
        assert_eq!(usage_service_label_with("custom", no_custom), "Custom API");
        assert_eq!(usage_service_label_with("mystery", no_custom), "mystery");
        assert_eq!(usage_service_label_with("  ", no_custom), "");

        assert!(usage_matches_service_with(None, "", no_custom));
        assert!(usage_matches_service_with(Some(""), "", no_custom));
        assert!(!usage_matches_service_with(None, "OpenAI API", no_custom));
        assert!(!usage_matches_service_with(Some(""), "OpenAI API", no_custom));
        assert!(usage_matches_service_with(Some("openai"), "", no_custom));
        assert!(usage_matches_service_with(Some("openai"), "OpenAI API", no_custom));
        assert!(!usage_matches_service_with(Some("openai"), "Anthropic API", no_custom));
    }

    #[test]
    fn custom_profiles_are_grouped_under_their_display_name() {
        let labels = |id: &str| match id {
            "custom" => Some("Custom API".to_owned()),
            "custom-2" => Some("Work gateway".to_owned()),
            "custom-3" => Some("Home lab".to_owned()),
            _ => None,
        };
        assert_eq!(usage_service_label_with("custom-2", labels), "Work gateway");
        assert_eq!(usage_service_label_with("custom-3", labels), "Home lab");
        assert_eq!(usage_service_label_with("custom", labels), "Custom API");
        // A history-only provider with no saved profile still must not show as raw custom-N.
        assert_eq!(usage_service_label_with("custom-9", labels), "Custom API");
        // Built-in friendly names win even when a custom lookup exists.
        assert_eq!(usage_service_label_with("chatgpt", labels), "ChatGPT plan");
        assert_eq!(usage_service_label_with("openai", labels), "OpenAI API");

        assert!(usage_matches_service_with(Some("custom-2"), "Work gateway", labels));
        assert!(!usage_matches_service_with(Some("custom-2"), "Custom API", labels));
        assert!(usage_matches_service_with(Some("custom-9"), "Custom API", labels));
        assert!(usage_matches_service_with(Some("openai"), "OpenAI API", labels));
    }

    #[test]
    fn usage_filter_reconciles_a_removed_or_renamed_label() {
        let mut selected = "Old name".to_owned();
        let available = ["New name", "OpenAI API"];
        assert!(reconcile_usage_selection(
            &mut selected,
            |label| available.contains(&label),
            "New name"
        ));
        assert_eq!(selected, "New name");

        let mut selected = "OpenAI API".to_owned();
        assert!(!reconcile_usage_selection(
            &mut selected,
            |label| available.contains(&label),
            "New name"
        ));
        assert_eq!(selected, "OpenAI API");

        let mut selected = "Removed profile".to_owned();
        assert!(reconcile_usage_selection(
            &mut selected,
            |label| available.contains(&label),
            "Also gone"
        ));
        assert!(selected.is_empty());
    }

    #[test]
    fn usage_filter_offers_only_configured_services() {
        let custom = |id: &str| match id {
            "custom-2" => Some("Work gateway".to_owned()),
            "custom" => Some("Custom API".to_owned()),
            _ => None,
        };
        let mut connections = BTreeMap::new();
        connections.insert(
            "custom-2".to_owned(),
            ConnectionConfig {
                service: Some("custom".into()),
                label: Some("Work gateway".into()),
                ..ConnectionConfig::default()
            },
        );
        connections.insert(
            "chatgpt".to_owned(),
            ConnectionConfig {
                service: None,
                label: None,
                ..ConnectionConfig::default()
            },
        );
        // No resolved connection is added in this test, so only the saved profiles count.
        let providers = usage_configured_providers(&connections, std::iter::empty());
        let labels = usage_configured_labels(providers.iter().cloned(), custom);
        assert!(labels.contains("Work gateway"));
        assert!(labels.contains("ChatGPT plan"));
        assert!(!labels.contains("Custom API"));
        // A conversation in a deleted profile is not offered even though it still mentions it.
        assert!(!labels.contains("Home lab"));
    }

    #[test]
    fn a_deleted_service_cannot_stay_selected() {
        let custom = |id: &str| match id {
            "custom-2" => Some("Work gateway".to_owned()),
            "custom" => Some("Custom API".to_owned()),
            _ => None,
        };
        let removed = BTreeMap::new();
        let providers = usage_configured_providers(&removed, std::iter::empty());
        let available = usage_configured_labels(providers.iter().cloned(), custom);
        assert!(available.is_empty());

        // The old filter was "Work gateway"; it may not stay selected once that profile is gone.
        let mut selected = "Work gateway".to_owned();
        assert!(reconcile_usage_selection(
            &mut selected,
            |label| available.contains(label),
            ""
        ));
        assert!(selected.is_empty(), "falls back to All services");

        // A still-configured label stays selected.
        let mut connections = BTreeMap::new();
        connections.insert(
            "custom-2".to_owned(),
            ConnectionConfig {
                service: Some("custom".into()),
                label: Some("Work gateway".into()),
                ..ConnectionConfig::default()
            },
        );
        let providers = usage_configured_providers(&connections, std::iter::empty());
        let available = usage_configured_labels(providers.iter().cloned(), custom);
        let mut selected = "Work gateway".to_owned();
        assert!(!reconcile_usage_selection(
            &mut selected,
            |label| available.contains(label),
            ""
        ));
        assert_eq!(selected, "Work gateway");
    }

    #[test]
    fn a_ready_builtin_connection_is_offered_without_a_saved_profile() {
        let custom = |_id: &str| None;
        let connections = BTreeMap::new();
        let providers = usage_configured_providers(&connections, ["openai"].into_iter());
        let available = usage_configured_labels(providers.iter().cloned(), custom);
        assert_eq!(available, BTreeSet::from(["OpenAI API".to_owned()]));
    }

    #[test]
    fn usage_totals_never_count_sessions_of_a_deleted_provider() {
        let configured = BTreeSet::from(["anthropic".to_owned(), "custom-2".to_owned()]);
        let custom = |id: &str| (id == "custom-2").then(|| "Work gateway".to_owned());
        for service in ["", "Anthropic API", "Work gateway"] {
            assert!(
                !usage_session_counted(Some("openai"), service, &configured, custom),
                "deleted built-in provider counted for {service:?}"
            );
            assert!(
                !usage_session_counted(Some("custom-9"), service, &configured, custom),
                "deleted custom profile counted for {service:?}"
            );
            assert!(!usage_session_counted(None, service, &configured, custom));
            assert!(!usage_session_counted(Some("  "), service, &configured, custom));
        }
        assert!(usage_session_counted(Some("anthropic"), "", &configured, custom));
        assert!(usage_session_counted(
            Some("anthropic"),
            "Anthropic API",
            &configured,
            custom
        ));
        assert!(!usage_session_counted(
            Some("anthropic"),
            "Work gateway",
            &configured,
            custom
        ));
        assert!(usage_session_counted(
            Some("custom-2"),
            "Work gateway",
            &configured,
            custom
        ));
    }

    #[test]
    fn usage_reads_are_kept_while_the_conversation_is_unchanged() {
        use barehand_core::session::RunState;
        let run = |input: u64| RunState {
            input_tokens: input,
            ..RunState::default()
        };
        let mut reads = UsageCache::default();
        assert!(reads.get_or_try_insert("a", 1.0, || Some(run(10))).is_some());
        // An unchanged stamp reuses the stored totals; a new stamp reads again.
        assert_eq!(
            reads
                .get_or_try_insert("a", 1.0, || panic!("re-read unchanged"))
                .unwrap()
                .run
                .input_tokens,
            10
        );
        assert_eq!(
            reads
                .get_or_try_insert("a", 2.0, || Some(run(20)))
                .unwrap()
                .run
                .input_tokens,
            20
        );
        assert!(reads.get_or_try_insert("b", 1.0, || None).is_none());
        assert_eq!(reads.0.len(), 1);
    }

    #[test]
    fn usage_revision_prunes_removed_and_changed_ids_not_other_services() {
        let mut cache = UsageCache::default();
        for id in ["unchanged", "changed", "removed"] {
            cache.get_or_try_insert(id, 1.0, || Some(RunState::default())).unwrap();
        }
        let session = |id: &str, updated| SessionMeta {
            id: id.into(),
            updated,
            provider: Some("other".into()),
            ..Default::default()
        };
        let key = |revision| UsageKey {
            revision,
            providers: BTreeSet::from(["selected".into()]),
            period: UsagePeriod::Week,
            minute: 1,
        };
        let mut reads = UsageReads {
            key: Some(key(1)),
            cache,
            ..Default::default()
        };
        let ctx = Context::default();
        let root = crate::test_support::TempSession::new();
        let store = SessionStore::new(barehand_core::paths::Paths::rooted(&root.files.dir));
        let sessions = [session("unchanged", 1.0), session("changed", 2.0)];
        assert!(reads.update(&ctx, &store, &sessions, key(2), 60.0).unwrap().is_none());
        let (mut cache, data) = reads.job.take().unwrap().finish_writer().unwrap();
        assert_eq!(data.unwrap().totals.conversations, 0);
        assert_eq!(cache.0.len(), 1);
        assert!(cache.0.contains_key("unchanged"));
        cache.retain_current(&[]);
        assert!(cache.0.is_empty());
    }

    #[test]
    fn usage_cancel_then_return_refreshes_the_original_key_and_only_shows_matching_charts() {
        use std::sync::mpsc;
        use std::time::Duration;

        let ctx = Context::default();
        let root = crate::test_support::TempSession::new();
        let store = SessionStore::new(barehand_core::paths::Paths::rooted(&root.files.dir));
        let key = |provider: &str, period| UsageKey {
            revision: 1,
            providers: BTreeSet::from([provider.to_owned()]),
            period,
            minute: 1,
        };
        let report = |input| UsageData {
            totals: UsageTotals {
                input,
                ..Default::default()
            },
            ..Default::default()
        };
        // Completion can race cancellation. Neither a missing result nor a late result
        // from a cancelled job may suppress the replacement read.
        for result in [None, Some(report(99))] {
            let (release, gate) = mpsc::channel();
            let (sent, finished) = mpsc::channel();
            let job = Worker::spawn(&ctx, "usage-cancel-test", move |cancel, sender| {
                gate.recv_timeout(Duration::from_secs(5)).unwrap();
                assert!(cancel.is_cancelled());
                let _ = sender.send((UsageCache::default(), result));
                sent.send(()).unwrap();
            })
            .unwrap();
            let mut reads = UsageReads {
                key: Some(key("a", UsagePeriod::Week)),
                data: [Some(report(1)), Some(report(2)), None],
                job: Some(job),
                ..Default::default()
            };
            let visible = |reads: &mut UsageReads, key| {
                reads
                    .update(&ctx, &store, &[], key, 60.0)
                    .unwrap()
                    .map(|data| data.totals.input)
            };
            assert_eq!(visible(&mut reads, key("b", UsagePeriod::Week)), None);
            assert_eq!(visible(&mut reads, key("a", UsagePeriod::Month)), Some(2));
            assert_eq!(visible(&mut reads, key("a", UsagePeriod::Year)), None);
            assert_eq!(visible(&mut reads, key("a", UsagePeriod::Week)), Some(1));
            release.send(()).unwrap();
            finished.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(visible(&mut reads, key("a", UsagePeriod::Week)), Some(1));
            let replacement = reads.job.take().expect("A was cancelled and needs a fresh read");
            assert!(!replacement.cancelled());
            let (_, data) = replacement.finish_writer().unwrap();
            assert_eq!(data.unwrap().totals.tokens(), 0);
        }
    }

    #[test]
    fn usage_recovers_missing_totals_ignores_future_rows_and_saturates() {
        use barehand_core::session::{JournalEvent, append_journal, save_run_state};
        let root = crate::test_support::TempSession::new();
        let store = SessionStore::new(barehand_core::paths::Paths::rooted(&root.files.dir));
        let now = 10.0 * 86_400.0;
        let mut sessions = Vec::new();
        for (index, when) in [now, now, now + 86_400.0].into_iter().enumerate() {
            let meta = store.create("").unwrap();
            let files = store.files(&meta.id).unwrap();
            if index == 0 {
                append_journal(
                    &files,
                    &JournalEvent::Step {
                        model: None,
                        input_tokens: Some(10),
                        cached_tokens: Some(3),
                        output_tokens: Some(20),
                    },
                )
                .unwrap();
            } else {
                save_run_state(
                    &files,
                    &RunState {
                        input_tokens: u64::MAX,
                        output_tokens: 1,
                        ..RunState::default()
                    },
                )
                .unwrap();
            }
            sessions.push(UsageSession {
                id: meta.id,
                updated: when,
                model: Some("m".into()),
            });
        }
        let mut cache = UsageCache::default();
        let cancel = barehand_core::CancelToken::new();
        let report = usage_data(&store, &sessions, &mut cache, UsagePeriod::Week, now, &cancel).unwrap();
        assert_eq!(report.totals.conversations, 2);
        assert_eq!(report.totals.cached, 3);
        assert_eq!(report.totals.output, 21);
        assert_eq!(report.totals.tokens(), u64::MAX);
        assert_eq!(report.models[0].tokens, u64::MAX);
        assert_eq!(cache.0.len(), 2);
        cancel.cancel();
        assert!(usage_data(&store, &sessions, &mut cache, UsagePeriod::Week, now, &cancel).is_none());
    }

    #[test]
    fn workspace_inventory_counts_files_and_reports_a_cap() {
        let root = workspace_test_dir("inventory");
        std::fs::create_dir_all(root.join("nested")).unwrap();
        std::fs::write(root.join("a.txt"), b"abc").unwrap();
        std::fs::write(root.join("nested").join("b.txt"), b"hello").unwrap();
        assert_eq!(
            storage::workspace_inventory_with_limit(&root, 200_000, &barehand_core::CancelToken::new()),
            (8, 2, false)
        );
        let (bytes, files, partial) =
            storage::workspace_inventory_with_limit(&root, 1, &barehand_core::CancelToken::new());
        assert!(files <= 1);
        assert!(partial);
        assert!(bytes <= 8);
        let empty = root.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert_eq!(
            storage::workspace_inventory_with_limit(&empty, 200_000, &barehand_core::CancelToken::new()),
            (0, 0, false)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn move_item(root: &Path) -> WorkspaceItem {
        WorkspaceItem {
            id: "work".into(),
            path: root.join("work"),
            labels: vec![],
            owners: 1,
            open: Some(WorkspaceOpen {
                id: "chat".into(),
                archived: false,
            }),
            bytes: 0,
            files: 0,
            partial: false,
            can_promote: true,
        }
    }

    #[test]
    fn workspace_move_buttons_use_hand_cursor_and_validate_before_starting_a_job() {
        use crate::gui::app::tests::{click_at, test_app};
        let (mut app, root) = test_app("move-hover");
        let ctx = Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let palette = app.palette;
        let mut state = SettingsState::new(&app, super::super::SettingsTab::Workspaces);
        let item = move_item(&root);
        state.begin_workspace_promote(&item.id);
        let mut frame = |state: &mut SettingsState, events| {
            let output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                    events,
                    ..Default::default()
                },
                |_| {
                    confirmation_popup(&ctx, "settings-workspace-promote", |ui| {
                        draw_workspace_promote_confirmation(&mut app, ui, state, &item, CONFIRMATION_WIDTH, palette);
                    });
                },
            );
            let cursor = output.platform_output.cursor_icon;
            output.drop_without_applying_deltas();
            cursor
        };
        for action in ["cancel", "move", "copy"] {
            for _ in 0..3 {
                frame(&mut state, vec![]);
            }
            let id = Id::unique((format!("settings-workspace-promote-{action}"), item.id.as_str()));
            let pos = ctx.read_response(id).unwrap().rect.center();
            assert_eq!(
                frame(&mut state, vec![egui::Event::PointerMoved(pos)]),
                egui::CursorIcon::PointingHand,
                "{action}"
            );
            if action != "cancel" {
                frame(&mut state, click_at(pos));
                assert!(state.workspace_promote_error.take().is_some());
            }
        }
        assert!(!app.storage.busy());
        drop(app);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn workspace_move_dialog_wraps_one_paragraph_and_paints_cancel_at_rest() {
        use super::super::{SettingsTab, form_width};
        let (mut app, root) = crate::gui::app::tests::test_app("move-dialog");
        let ctx = Context::default();
        fonts::install(&ctx);
        let palette = app.palette;
        let mut state = SettingsState::new(&app, SettingsTab::Workspaces);
        let mut item = move_item(&root);
        for language in [Language::English, Language::Chinese] {
            app.cfg.language = language;
            for owners in [1, 2] {
                item.owners = owners;
                for screen in [420.0, 1024.0] {
                    let width = form_width(screen, CONFIRMATION_WIDTH);
                    let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                        draw_workspace_promote_confirmation(&mut app, ui, &mut state, &item, width, palette);
                    });
                    let mut text = output.shapes.iter().filter_map(|s| match &s.shape {
                        egui::Shape::Text(t) => Some(t),
                        _ => None,
                    });
                    let title = &text.next().unwrap().galley;
                    assert!(title.text().contains(t(language, "Move", "移动")) && title.rows.len() == 1);
                    let desc = &text.next().unwrap().galley;
                    assert!(!desc.text().contains('\n') && !desc.elided);
                    assert!(
                        (2..=3).contains(&desc.rows.len()),
                        "{language:?}, {owners} owners, {width} px: {} lines",
                        desc.rows.len()
                    );
                    let hint = t(language, "Full path to the new folder", "新文件夹的完整路径");
                    let source = text.next().unwrap();
                    let placeholder = text.next().unwrap();
                    assert_eq!(placeholder.galley.text(), hint);
                    assert!(placeholder.pos.y - source.pos.y - source.galley.size().y < 30.0);
                    let cancel = text.find(|s| s.galley.text() == t(language, "Cancel", "取消")).unwrap();
                    let center = cancel.pos + cancel.galley.size() * 0.5;
                    assert!(output.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Rect(r)
                        if r.rect.contains(center) && r.fill == palette.fill && r.corner_radius.nw > 0)));
                    output.drop_without_applying_deltas();
                }
            }
        }
        drop(app);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn workspace_promote_footer_fits_narrow_cards_and_omits_move_when_shared() {
        for width in [96.0, 520.0] {
            for move_w in [None, Some(64.0)] {
                let (cancel, move_rect, copy) = workspace_promote_buttons(width, 70.0, move_w, 60.0);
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

    #[test]
    fn workspace_destination_errors_speak_both_languages() {
        let root = workspace_test_dir("destination-language");
        let source = root.join("source");
        std::fs::create_dir_all(&source).unwrap();
        let english = workspace_destination(&source, Path::new(""), Language::English, false).unwrap_err();
        let chinese = workspace_destination(&source, Path::new(""), Language::Chinese, false).unwrap_err();
        assert!(english.contains("absolute"));
        assert!(chinese.contains("绝对"));
        assert_ne!(english, chinese);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn workspace_destinations_must_be_new_absolute_folders() {
        let root = workspace_test_dir("destination");
        let source = root.join("source");
        std::fs::create_dir_all(source.join("nested")).unwrap();
        std::fs::create_dir_all(root.join("parent")).unwrap();
        let prepare = |path: &Path| workspace_destination(&source, path, Language::English, true);
        assert!(prepare(Path::new("")).is_err());
        assert!(prepare(Path::new("relative\\new")).is_err());
        let existing = root.join("parent").join("existing");
        std::fs::create_dir_all(&existing).unwrap();
        assert!(prepare(&existing).is_err());
        assert!(prepare(&source.join("inside/nested/new")).is_err());
        assert!(prepare(&root.join("missing/../source/inside/new")).is_err());
        assert!(!root.join("missing").exists() && !source.join("inside").exists());
        std::fs::write(root.join("file"), b"keep").unwrap();
        assert!(prepare(&root.join("file/nested/new")).is_err());
        assert_eq!(std::fs::read(root.join("file")).unwrap(), b"keep");
        let good = root.join("parent").join("new");
        let target = prepare(&good).unwrap();
        assert_eq!(target.parent().unwrap(), root.join("parent").canonicalize().unwrap());
        assert_eq!(target.file_name().unwrap(), "new");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn workspace_destination_rechecks_a_junction_created_after_move_preflight() {
        let root = workspace_test_dir("move-junction");
        let source = root.join("source");
        std::fs::create_dir(&source).unwrap();
        let path = root.join("alias/nested/project");
        let target = workspace_destination(&source, &path, Language::English, false).unwrap();
        assert!(!root.join("alias").exists());
        let made = std::process::Command::new("cmd")
            .current_dir(&root)
            .args(["/D", "/C", "mklink", "/J", "alias", "source"])
            .output()
            .unwrap();
        assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
        assert!(workspace_destination(&source, &target, Language::English, true).is_err());
        assert!(!source.join("nested").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_destination_created_after_validation_is_never_erased() {
        let root = workspace_test_dir("racing-destination");
        let source = root.join("source");
        let target = root.join("destination");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("source.txt"), "original").unwrap();
        let target = workspace_destination(&source, &target, Language::English, false).unwrap();
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("user.txt"), "unrelated").unwrap();
        assert!(workspace_destination(&source, &target, Language::English, true).is_err());
        assert!(copy_workspace_tree(&source, &target, true).is_err());
        assert!(move_workspace_tree(&source, &target).is_err());
        assert!(move_across_volumes(&source, &target).is_err());
        assert_eq!(std::fs::read(target.join("user.txt")).unwrap(), b"unrelated");
        assert_eq!(std::fs::read(source.join("source.txt")).unwrap(), b"original");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cross_volume_transfer_publishes_full_tree_then_cleans_only_the_original() {
        let root = workspace_test_dir("volume-transfer");
        let source = root.join("source");
        let target = root.join("destination");
        std::fs::create_dir_all(source.join(".GIT")).unwrap();
        std::fs::write(source.join(".GIT/config"), "git").unwrap();
        std::fs::write(source.join("a"), "alpha").unwrap();
        copy_workspace_tree(&source, &root.join("copy"), true).unwrap();
        assert!(!root.join("copy/.GIT").exists());
        move_across_volumes(&source, &target).unwrap();
        assert_eq!(std::fs::read(target.join(".GIT/config")).unwrap(), b"git");
        assert_eq!(std::fs::read(target.join("a")).unwrap(), b"alpha");
        assert_eq!(std::fs::read_dir(&source).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 3);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn workspace_copy_skips_git_and_a_move_leaves_an_empty_source() {
        let root = workspace_test_dir("copy");
        let source = root.join("source");
        std::fs::create_dir_all(source.join("nested")).unwrap();
        std::fs::create_dir_all(source.join(".git").join("objects")).unwrap();
        std::fs::write(source.join(".git").join("config"), "git").unwrap();
        std::fs::write(source.join("a.txt"), "alpha").unwrap();
        std::fs::write(source.join("nested").join("b.txt"), "beta").unwrap();
        std::fs::write(source.join(".env"), "secret").unwrap();

        let copy = workspace_destination(&source, &root.join("missing/nested/copy"), Language::English, true).unwrap();
        assert!(copy.parent().unwrap().is_dir() && !copy.exists());
        copy_workspace_tree(&source, &copy, true).unwrap();
        assert!(copy.join("a.txt").is_file());
        assert!(copy.join("nested").join("b.txt").is_file());
        assert!(copy.join(".env").is_file());
        assert!(!copy.join(".git").exists());

        let full = root.join("full");
        copy_workspace_tree(&source, &full, false).unwrap();
        assert!(full.join(".git").join("config").is_file());

        let moved = workspace_destination(&source, &root.join("new/nested/moved"), Language::English, false).unwrap();
        assert!(!root.join("new").exists());
        let moved = workspace_destination(&source, &moved, Language::English, true).unwrap();
        assert!(moved.parent().unwrap().is_dir() && !moved.exists());
        move_workspace_tree(&source, &moved).unwrap();
        assert!(moved.join("a.txt").is_file());
        assert!(moved.join(".git").join("config").is_file());
        assert!(source.is_dir());
        assert_eq!(std::fs::read_dir(&source).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn plan_limit_labels_and_reset_times_are_readable() {
        assert_eq!(usage_window_name(Some(300), Language::English), "5h limit");
        assert_eq!(usage_window_name(Some(60), Language::English), "1h limit");
        assert_eq!(usage_window_name(Some(1_440), Language::English), "1-day limit");
        assert_eq!(usage_window_name(Some(10_080), Language::English), "Weekly limit");
        assert_eq!(usage_window_name(None, Language::English), "Limit");
        assert_eq!(usage_window_name(Some(300), Language::Chinese), "5 小时额度");
        assert_eq!(usage_window_name(Some(10_080), Language::Chinese), "每周额度");
        assert_eq!(
            usage_reset_text(Some(1_000.0 + 7_500.0), 1_000.0, Language::English).as_deref(),
            Some("Resets in 2h 5m")
        );
        assert_eq!(
            usage_reset_text(
                Some(1_000.0 + 2.0 * 86_400.0 + 3.0 * 3_600.0),
                1_000.0,
                Language::English,
            )
            .as_deref(),
            Some("Resets in 2d 3h")
        );
        assert_eq!(
            usage_reset_text(Some(1_000.0 - 60.0), 1_000.0, Language::English).as_deref(),
            Some("Resets in 0m")
        );
        assert_eq!(usage_reset_text(None, 1_000.0, Language::English), None);
        assert_eq!(
            usage_reset_text(Some(1_000.0 + 7_500.0), 1_000.0, Language::Chinese).as_deref(),
            Some("2h 5m 后重置")
        );
        assert_eq!(capitalize_plan("plus"), "Plus");
        assert_eq!(capitalize_plan(""), "");
    }
}
