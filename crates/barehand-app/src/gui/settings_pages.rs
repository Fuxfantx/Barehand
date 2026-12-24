//! Usage, workspaces, trash and about. These pages are children of the settings sheet so they can
//! share its row, button and type helpers.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::gui::storage::{self, TrashItem, WorkspaceItem, WorkspaceOpen};
use barehand_core::models::{ConnectionConfig, SERVICES};
use barehand_core::session::{SessionMeta, load_run_state};
use barehand_ui::brand::MARK_ASPECT;
use barehand_ui::fonts;
use barehand_ui::theme::Palette;
use egui::{Color32, Context, FontId, Id, Order, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, Vec2};

use crate::gui::i18n::t;
use crate::plan_limits::{PlanLimit, PlanLimitState, RateWindow};
use barehand_core::config::Language;

use super::{
    App, ButtonKind, CARD_RADIUS, CONTROL_HEIGHT, ROW_MIN, ROW_PAD_X, RowSpec, SectionLead, SegControl, SegMetrics,
    SegOption, SettingsState, UsagePeriod, allocate_run, button_at, button_width, control_rect, draw_row_text,
    empty_card, layout_text, row_heights, section_head, seg_at, seg_width, select_at, text_input_at,
};

/// Every settings card anchors its button row to the same inner-footer line, so wrapped text or an
/// inline error can never push the buttons over the page content below the card.
fn card_footer_top(card: Rect, pad: f32, button_h: f32) -> f32 {
    card.bottom() - pad - button_h
}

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
            let panel = egui::Frame::new()
                .fill(palette.raised)
                .stroke(Stroke::new(1.0, palette.hair))
                .corner_radius(14.0)
                .inner_margin(20.0)
                .shadow(barehand_ui::theme::panel_shadow(dark))
                .show(ui, |ui| {
                    ui.set_width((width - 40.0).max(0.0));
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
    if !app.view_new
        && let Some(provider) = app.current_meta().and_then(|meta| meta.provider.as_deref())
        && !provider.trim().is_empty()
    {
        return usage_service_label(app, provider);
    }
    app.current_model()
        .map(|choice| usage_service_label(app, &choice.reference.provider))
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

fn usage_matches_service(app: &App, provider: Option<&str>, service: &str) -> bool {
    usage_matches_service_with(provider, service, |id| usage_custom_connection_label(app, id))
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

/// Changes whenever a conversation's provider or a connection's label/service changes, so the
/// cached Usage filter rebuilds even when the conversation count stays the same.
fn usage_cache_fingerprint(sessions: &[SessionMeta], connections: &BTreeMap<String, ConnectionConfig>) -> u64 {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    sessions.len().hash(&mut hasher);
    for meta in sessions {
        meta.id.hash(&mut hasher);
        meta.provider.hash(&mut hasher);
    }
    connections.len().hash(&mut hasher);
    for (id, config) in connections {
        id.hash(&mut hasher);
        config.service.hash(&mut hasher);
        config.label.hash(&mut hasher);
    }
    hasher.finish()
}

fn draw_usage_service_filter(app: &mut App, ui: &mut Ui, state: &mut SettingsState, width: f32, palette: Palette) {
    let language = app.cfg.language;
    let current = default_usage_service(app);
    // Grouping every conversation by service is linear and allocates one label per conversation
    // that is not the open one, so the labels are kept until the conversations change.
    let key = (
        app.sessions.len(),
        app.view_session.clone(),
        app.view_new,
        usage_cache_fingerprint(&app.sessions, &app.cfg.connections),
    );
    if state.usage_sessions_key != key {
        state.usage_sessions_key = key;
        let mut services = BTreeSet::new();
        for meta in &app.sessions {
            let Some(provider) = meta.provider.as_deref().map(str::trim) else {
                continue;
            };
            if provider.is_empty() || usage_service_label(app, provider).is_empty() {
                continue;
            }
            services.insert(usage_service_label(app, provider));
        }
        state.usage_sessions = services.into_iter().collect();
    }
    let mut services: BTreeSet<&str> = state.usage_sessions.iter().map(String::as_str).collect();
    if !current.is_empty() {
        services.insert(current.as_str());
    }
    // A rename can remove the label the page was filtered by. Fall back to the open
    // conversation's label instead of leaving an empty, unreachable selection.
    reconcile_usage_selection(&mut state.usage_service, |label| services.contains(label), &current);
    if services.is_empty() && state.usage_limits.result.is_none() {
        return;
    }
    if state.usage_limits.result.is_some() {
        services.insert("ChatGPT plan");
    }
    let mut labels: Vec<String> = services.into_iter().map(str::to_owned).collect();
    if !current.is_empty()
        && let Some(position) = labels.iter().position(|label| label == &current)
    {
        let label = labels.remove(position);
        labels.insert(0, label);
    }
    let mut options = Vec::with_capacity(labels.len() + 1);
    let all_label = t(language, "All services", "所有服务");
    options.push(all_label.to_owned());
    options.extend(labels.iter().cloned());
    let selected = if state.usage_service.is_empty() {
        all_label.to_owned()
    } else {
        state.usage_service.clone()
    };
    let combo_width = 220.0_f32.min((width * 0.55).max(140.0));
    let row_h = 34.0;
    let (row, _) = ui.allocate_exact_size(Vec2::new(width, row_h), Sense::hover());
    let combo = Rect::from_min_size(
        Pos2::new(row.right() - combo_width, row.top()),
        Vec2::new(combo_width, row_h),
    );
    let label = layout_text(
        ui.ctx(),
        t(language, "Service", "服务"),
        FontId::new(13.0, fonts::regular()),
        palette.muted,
        (combo.left() - row.left() - 10.0).max(20.0),
        Some(13.0 * 1.55),
    );
    ui.painter().galley(
        barehand_ui::widgets::text_band_centered_top(&label, row.left(), row.center().y),
        label,
        Color32::PLACEHOLDER,
    );
    if let Some(index) = select_at(app, ui, combo, "settings-usage-service", &selected, &options, palette) {
        state.usage_service = if index == 0 {
            String::new()
        } else {
            labels.get(index - 1).cloned().unwrap_or_default()
        };
    }
    ui.add_space(18.0);
}

fn draw_usage_limits(app: &mut App, ui: &mut Ui, state: &mut SettingsState, width: f32, now: f64, palette: Palette) {
    let language = app.cfg.language;
    let Some(limit) = state.usage_limits.result.clone() else {
        return;
    };
    if !state.usage_service.is_empty() && state.usage_service != limit.service {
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
    let inner_width = (width - 48.0).max(120.0);
    egui::Frame::new()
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
            ui.set_width(inner_width);
            draw_usage_limit_group(
                app,
                ui,
                state,
                &UsageGroup {
                    limit: &limit,
                    width: inner_width,
                    now,
                },
                language,
                palette,
            );
        });
    ui.add_space(18.0);
}

/// One plan-limit card: its data, column width and the time the chart ends at.
struct UsageGroup<'a> {
    limit: &'a PlanLimit,
    width: f32,
    now: f64,
}

fn draw_usage_limit_group(
    app: &mut App,
    ui: &mut Ui,
    state: &mut SettingsState,
    group: &UsageGroup,
    language: Language,
    palette: Palette,
) {
    let UsageGroup { limit, width, now } = *group;
    draw_usage_limit_header(ui, limit, width, palette);
    if limit.state == PlanLimitState::Ok {
        for window in &limit.windows {
            draw_usage_limit_window(ui, window, width, now, language, palette);
        }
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
        draw_usage_limit_check_again(app, ui, state, limit, width, language, palette);
    }
    draw_usage_limit_footer(ui, limit, width, language, palette);
}

fn draw_usage_limit_header(ui: &mut Ui, limit: &PlanLimit, width: f32, palette: Palette) {
    let row_h = 22.0;
    let (row, _) = ui.allocate_exact_size(Vec2::new(width, row_h), Sense::hover());
    let name = layout_text(
        ui.ctx(),
        &limit.name,
        FontId::new(14.0, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
        width,
        Some(19.6),
    );
    let name_width = name.size().x;
    ui.painter().galley(
        barehand_ui::widgets::text_band_centered_top(&name, row.left(), row.center().y),
        name,
        Color32::PLACEHOLDER,
    );
    if let Some(plan) = limit.plan.as_deref().map(capitalize_plan)
        && !plan.is_empty()
    {
        let plan = layout_text(
            ui.ctx(),
            &plan,
            FontId::new(11.5, fonts::regular()),
            palette.muted,
            (width - name_width - 8.0).max(1.0),
            None,
        );
        let chip = Rect::from_min_size(
            Pos2::new(row.left() + name_width + 8.0, row.center().y - 9.0),
            Vec2::new(plan.size().x + 14.0, 18.0),
        );
        ui.painter().rect_filled(chip, 999.0, palette.fill);
        ui.painter().galley(
            barehand_ui::widgets::text_band_centered_top(&plan, chip.left() + 7.0, chip.center().y),
            plan,
            Color32::PLACEHOLDER,
        );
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
        f32::INFINITY,
        None,
    );
    let title_width = (width - label.size().x - 12.0 - 22.0 - 12.0).max(60.0);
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
    let row_h = (left_height.max(label.size().y).max(22.0) + 16.0).max(44.0);
    let (row, _) = ui.allocate_exact_size(Vec2::new(width, row_h), Sense::hover());
    let top = row.top() + (row_h - left_height) * 0.5;
    ui.painter()
        .galley(Pos2::new(row.left(), top), title, Color32::PLACEHOLDER);
    if let Some(reset) = reset {
        ui.painter().galley(
            Pos2::new(row.left(), top + left_height - reset.size().y),
            reset,
            Color32::PLACEHOLDER,
        );
    }
    let ring_center = Pos2::new(row.right() - 11.0, row.center().y);
    draw_usage_limit_ring(ui, ring_center, left, palette);
    ui.painter().galley(
        Pos2::new(
            ring_center.x - 11.0 - 12.0 - label.size().x,
            barehand_ui::widgets::text_band_centered_top(&label, 0.0, row.center().y).y,
        ),
        label,
        Color32::PLACEHOLDER,
    );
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
    let mut background = Vec::with_capacity(segments + 1);
    let mut colored = Vec::new();
    for index in 0..=segments {
        let fraction = index as f32 / segments as f32;
        let angle = -std::f32::consts::FRAC_PI_2 + std::f32::consts::TAU * fraction;
        let point = center + Vec2::new(angle.cos(), angle.sin()) * radius;
        background.push(point);
        if fraction >= used {
            colored.push(point);
        }
    }
    ui.painter()
        .add(egui::Shape::line(background, Stroke::new(4.0, palette.fill_strong)));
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
    app: &mut App,
    ui: &mut Ui,
    state: &mut SettingsState,
    limit: &PlanLimit,
    width: f32,
    language: Language,
    palette: Palette,
) {
    let label = if state.usage_limits.worker.is_some() {
        t(language, "Checking…", "正在检查…")
    } else {
        t(language, "Check again", "重新检查")
    };
    let label_width = button_width(ui, label, None);
    let (row, _) = ui.allocate_exact_size(Vec2::new(width, CONTROL_HEIGHT), Sense::hover());
    let rect = Rect::from_min_size(row.min, Vec2::new(label_width, CONTROL_HEIGHT));
    if button_at(
        app,
        ui,
        rect,
        label,
        None,
        ButtonKind::Normal,
        Id::unique(("usage-limit-check", limit.id.as_str())),
        palette,
    ) && !state.usage_limits.worker.is_some()
    {
        state.usage_limits.refresh(ui.ctx());
    }
}

fn draw_usage_limit_footer(ui: &mut Ui, limit: &PlanLimit, width: f32, language: Language, palette: Palette) {
    ui.add_space(12.0);
    let link = layout_text(
        ui.ctx(),
        t(language, "Manage usage ↗", "管理用量 ↗"),
        FontId::new(12.5, fonts::regular()),
        palette.accent,
        f32::INFINITY,
        None,
    );
    let link_width = link.size().x;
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
            (width - link_width - 8.0).max(10.0),
            Some(19.0),
        )
    });
    let height = reported_galley
        .as_ref()
        .map(|galley| galley.size().y.max(link.size().y))
        .unwrap_or(link.size().y);
    let (row, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    if let Some(galley) = reported_galley {
        ui.painter()
            .galley(Pos2::new(row.left(), row.top()), galley, Color32::PLACEHOLDER);
    }
    if let Some(url) = limit.manage.as_deref() {
        let link_rect = Rect::from_min_size(
            Pos2::new(row.right() - link_width, row.top() + (height - link.size().y) * 0.5),
            link.size(),
        );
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

pub(super) fn draw_usage_page(app: &mut App, ui: &mut Ui, state: &mut SettingsState, width: f32, palette: Palette) {
    let language = app.cfg.language;
    state.usage_limits.poll();
    state.usage_limits.ensure(ui.ctx());
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0);
    draw_usage_service_filter(app, ui, state, width, palette);
    draw_usage_limits(app, ui, state, width, now, palette);
    let UsageData {
        totals,
        models,
        series,
        labels,
    } = usage_data(
        app,
        &mut state.usage_reads,
        state.usage_period,
        now,
        &state.usage_service,
    );
    let change_text = usage_change_text(
        totals.tokens() as f64,
        totals.previous_tokens as f64,
        state.usage_period,
        language,
    );
    let change_galley = change_text.map(|change| {
        layout_text(
            ui.ctx(),
            &change,
            FontId::new(12.5, fonts::regular()),
            palette.muted,
            width - 60.0,
            Some(12.5 * 1.55),
        )
    });
    let period_options = [
        SegOption {
            label: t(language, "7 days", "7 天"),
            glyph: None,
        },
        SegOption {
            label: t(language, "This month", "本月"),
            glyph: None,
        },
        SegOption {
            label: t(language, "This year", "今年"),
            glyph: None,
        },
    ];
    let period_selected = match state.usage_period {
        UsagePeriod::Week => 0,
        UsagePeriod::Month => 1,
        UsagePeriod::Year => 2,
    };
    let period_width = seg_width(ui, &period_options, SegMetrics::usage());
    let has_chart = series.iter().any(|value| *value > 0.0);
    let change_h = change_galley.as_ref().map_or(0.0, |galley| 8.0 + galley.size().y);
    let header_h = 22.0 + 19.375 + 6.0 + 40.0 + change_h;
    let chart_h = if has_chart {
        30.0 + 190.0 + 30.0
    } else {
        56.0 + 20.15 + 56.0
    };
    let metrics_h = 16.0 + 19.5 + 4.0 + 25.2 + 16.0;
    let card_h = header_h + chart_h + 18.0 + metrics_h;
    let (card, _) = ui.allocate_exact_size(Vec2::new(width, card_h), Sense::hover());
    let painter = ui.painter().clone();
    painter.rect_filled(card, CARD_RADIUS, palette.raised);
    painter.rect_stroke(card, CARD_RADIUS, Stroke::new(1.0, palette.hair), StrokeKind::Inside);

    let label = match state.usage_period {
        UsagePeriod::Week => t(language, "Tokens in the last 7 days", "最近 7 天 Token"),
        UsagePeriod::Month => t(language, "Tokens this month", "本月 Token"),
        UsagePeriod::Year => t(language, "Tokens this year", "今年 Token"),
    };
    let label_galley = layout_text(
        ui.ctx(),
        label,
        FontId::new(12.5, fonts::regular()),
        palette.muted,
        width - 60.0,
        Some(19.375),
    );
    painter.galley(
        Pos2::new(card.left() + 24.0, card.top() + 22.0),
        label_galley,
        Color32::PLACEHOLDER,
    );
    let amount_text = format_usage_tokens(totals.tokens());
    let amount = super::layout_text_tracking(
        ui.ctx(),
        &amount_text,
        FontId::new(40.0, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
        width - 60.0,
        Some(40.0),
        -1.4,
    );
    painter.galley(
        Pos2::new(card.left() + 24.0, card.top() + 22.0 + 19.375 + 6.0),
        amount,
        Color32::PLACEHOLDER,
    );
    if let Some(galley) = change_galley {
        painter.galley(
            Pos2::new(card.left() + 24.0, card.top() + 22.0 + 19.375 + 6.0 + 40.0 + 8.0),
            galley,
            Color32::PLACEHOLDER,
        );
    }

    // On a narrow sheet the amount and the three-segment period control would overlap.
    // Collapse the period control to one measured select before that happens.
    let compact_period = width < 400.0;
    let period_rect = Rect::from_min_size(
        Pos2::new(
            card.right() - 24.0 - if compact_period { 120.0 } else { period_width },
            card.top() + 22.0,
        ),
        Vec2::new(if compact_period { 120.0 } else { period_width }, 32.0),
    );
    if compact_period {
        let labels: Vec<String> = period_options.iter().map(|option| option.label.to_owned()).collect();
        if let Some(index) = select_at(
            app,
            ui,
            period_rect,
            "settings-usage-period-compact",
            labels[period_selected].as_str(),
            &labels,
            palette,
        ) {
            state.usage_period = [UsagePeriod::Week, UsagePeriod::Month, UsagePeriod::Year][index];
        }
    } else if let Some(index) = seg_at(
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
    ) {
        state.usage_period = [UsagePeriod::Week, UsagePeriod::Month, UsagePeriod::Year][index];
    }

    if has_chart {
        draw_usage_chart(
            ui,
            Id::unique(("usage-chart", state.usage_period, state.usage_service.as_str())),
            card,
            header_h,
            &series,
            &labels,
            palette,
        );
    } else {
        let empty = layout_text(
            ui.ctx(),
            t(language, "No token usage in this period.", "此期间没有 Token 用量。"),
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
    let cache_hit = (totals.cached * 100)
        .checked_div(totals.input)
        .map_or_else(|| "—".to_owned(), |percent| format!("{percent}%"));
    let metrics = [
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
    for (index, (label, value)) in metrics.iter().enumerate() {
        let cell_left = card.left() + card.width() * index as f32 / 4.0;
        let label_galley = layout_text(
            ui.ctx(),
            label,
            FontId::new(13.0, fonts::regular()),
            palette.muted,
            card.width() / 4.0 - 44.0,
            Some(19.5),
        );
        painter.galley(
            Pos2::new(cell_left + 22.0, metrics_top + 16.0),
            label_galley,
            Color32::PLACEHOLDER,
        );
        let value_galley = layout_text(
            ui.ctx(),
            value,
            FontId::new(18.0, fonts::named(fonts::SEMIBOLD)),
            palette.ink,
            card.width() / 4.0 - 44.0,
            Some(25.2),
        );
        painter.galley(
            Pos2::new(cell_left + 22.0, metrics_top + 16.0 + 19.5 + 4.0),
            value_galley,
            Color32::PLACEHOLDER,
        );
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
        let values: Vec<String> = models.iter().map(|usage| format_usage_tokens(usage.tokens)).collect();
        let specs: Vec<RowSpec> = models
            .iter()
            .zip(details.iter())
            .map(|(usage, detail)| RowSpec {
                title: usage.model.as_str(),
                desc: Some(detail.as_str()),
                control_width: 110.0,
            })
            .collect();
        let heights = row_heights(ui, width, &specs);
        let rows = allocate_run(ui, width, &heights, palette);
        for (index, spec) in specs.iter().enumerate() {
            draw_row_text(ui, rows[index], spec, palette);
            draw_right_value(ui, control_rect(rows[index], 110.0), &values[index], palette);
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
    ui.add_space(8.0);
    let note = layout_text(
        ui.ctx(),
        t(
            language,
            "A conversation counts in the period it was last used in, whole. Uncached input is input not served from the prompt cache; cache hit is cached input divided by total input.",
            "一个对话整体计入它最后一次使用的期间。未缓存输入是未命中提示缓存的输入；缓存命中率为缓存输入除以总输入。",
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

/// The Usage page's per-conversation reads, kept between frames.
#[derive(Default)]
pub(super) struct UsageReads(BTreeMap<String, UsageRead>);

impl UsageReads {
    fn get_or_try_insert(
        &mut self,
        id: &str,
        updated: f64,
        read: impl FnOnce() -> Option<barehand_core::session::RunState>,
    ) -> Option<&UsageRead> {
        if self.0.get(id).is_none_or(|entry| entry.updated != updated) {
            let run = read()?;
            self.0.insert(id.to_owned(), UsageRead { updated, run });
        }
        self.0.get(id)
    }

    /// Drop reads of conversations the list no longer contains.
    fn discard_unlisted(&mut self, sessions: &[barehand_core::session::SessionMeta]) {
        self.0.retain(|id, _| sessions.iter().any(|meta| &meta.id == id));
    }
}

fn usage_data(app: &App, reads: &mut UsageReads, period: UsagePeriod, now: f64, service: &str) -> UsageData {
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
    reads.discard_unlisted(&app.sessions);
    let mut totals = UsageTotals {
        conversations: 0,
        input: 0,
        cached: 0,
        output: 0,
        previous_tokens: 0,
    };
    let mut by_model: BTreeMap<String, ModelUsage> = BTreeMap::new();
    let mut series = vec![0.0f64; ranges.len()];
    for meta in &app.sessions {
        if !usage_matches_service(app, meta.provider.as_deref(), service) {
            continue;
        }
        let current = meta.updated >= cutoff;
        let previous = meta.updated >= previous_start && meta.updated < previous_end;
        if !current && !previous {
            continue;
        }
        // The run state is a file read. It is kept while the conversation's `updated` stamp and
        // the totals it was read for are unchanged, so repainting or changing the period does
        // not read the profile again.
        if reads
            .get_or_try_insert(&meta.id, meta.updated, || {
                app.store
                    .files(&meta.id)
                    .ok()
                    .and_then(|files| load_run_state(&files).ok())
            })
            .is_none()
        {
            continue;
        }
        let run = &reads.0[&meta.id].run;
        let model_name = current.then(|| usage_model_name(meta.model.as_deref()));
        if current {
            totals.conversations += 1;
            if let Some(name) = &model_name {
                let entry = by_model.entry(name.clone()).or_insert_with(|| ModelUsage {
                    model: name.clone(),
                    conversations: 0,
                    tokens: 0,
                });
                entry.conversations += 1;
            }
        }
        if previous {
            totals.previous_tokens += run.input_tokens + run.output_tokens;
        }
        if !current {
            continue;
        }
        totals.input += run.input_tokens;
        totals.cached += run.cached_tokens;
        totals.output += run.output_tokens;
        let tokens = run.input_tokens + run.output_tokens;
        if let Some(index) = ranges
            .iter()
            .position(|(start, end)| meta.updated >= *start && meta.updated < *end)
        {
            series[index] += tokens as f64;
        }
        if let Some(name) = &model_name
            && let Some(entry) = by_model.get_mut(name)
        {
            entry.tokens += tokens;
        }
    }
    let mut models: Vec<ModelUsage> = by_model.into_values().collect();
    models.sort_by(|a, b| {
        b.tokens
            .cmp(&a.tokens)
            .then_with(|| b.conversations.cmp(&a.conversations))
            .then_with(|| a.model.to_lowercase().cmp(&b.model.to_lowercase()))
    });
    let (totals, models, series) = (totals, models, series);
    UsageData {
        totals,
        models,
        series,
        labels,
    }
}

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

fn usage_model_name(model: Option<&str>) -> String {
    model
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("Unknown model")
        .to_owned()
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp as u32 + 3 } else { mp as u32 - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + d as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

fn days_in_month(year: i64, month: u32) -> u32 {
    let (next_year, next_month) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
    (days_from_civil(next_year, next_month, 1) - days_from_civil(year, month, 1)) as u32
}

fn format_count(value: u64) -> String {
    let text = value.to_string();
    let mut out = String::new();
    for (index, character) in text.chars().rev().enumerate() {
        if index > 0 && index % 3 == 0 {
            out.push(',');
        }
        out.push(character);
    }
    out.chars().rev().collect()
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

pub(super) fn draw_workspaces_page(
    app: &mut App,
    ui: &mut Ui,
    state: &mut SettingsState,
    width: f32,
    palette: Palette,
) {
    let language = app.cfg.language;
    let store = app.store.clone();
    app.storage.workspaces.update(ui.ctx(), move |previous, cancel| {
        storage::collect_workspaces(&store, previous, cancel)
    });
    let Some(snapshot) = app.storage.workspaces.value.clone() else {
        inventory_placeholder(ui, width, palette, language, app.storage.workspaces.error.as_deref());
        return;
    };
    let items = &snapshot.items;
    if let Some(id) = state.workspace_cleanup.clone()
        && !items.iter().any(|item| item.id == id && item.owners == 0)
    {
        state.clear_workspace_cleanup();
    }
    if let Some(id) = state.workspace_promote.clone()
        && !items.iter().any(|item| item.id == id && item.can_promote)
    {
        state.clear_workspace_promote();
    }
    let total = items.iter().fold(0u64, |total, item| total.saturating_add(item.bytes));
    let free = snapshot.free;
    let desc = free
        .map(|bytes| match language {
            Language::Chinese => format!("此磁盘剩余 {}", format_size(bytes)),
            Language::English => format!("{} free on this disk", format_size(bytes)),
        })
        .unwrap_or_else(|| t(language, "Free space is unavailable.", "无法获取剩余空间。").to_owned());
    let value = format_size(total);
    let value_w = 100.0;
    let spec = RowSpec {
        title: t(language, "Space used", "已用空间"),
        desc: Some(&desc),
        control_width: value_w,
    };
    let heights = row_heights(ui, width, std::slice::from_ref(&spec));
    let rows = allocate_run(ui, width, &heights, palette);
    draw_row_text(ui, rows[0], &spec, palette);
    draw_right_value(ui, control_rect(rows[0], value_w), &value, palette);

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
        let unused = t(language, "Not in use", "未在使用");
        let groups = [
            (
                t(language, "In use", "使用中"),
                items.iter().filter(|item| item.owners > 0).collect::<Vec<_>>(),
            ),
            (unused, items.iter().filter(|item| item.owners == 0).collect::<Vec<_>>()),
        ];
        let open_label = t(language, "Open", "打开");
        let promote_label = t(language, "Move…", "移动…");
        let cleanup_label = t(language, "Clean up…", "清理…");
        let open_w = button_width(ui, open_label, None);
        let promote_w = button_width(ui, promote_label, None);
        let cleanup_w = button_width(ui, cleanup_label, None);
        let mut open_request: Option<WorkspaceOpen> = None;
        for (heading, group_items) in groups {
            if group_items.is_empty() {
                continue;
            }
            section_head(app, ui, width, heading, None, SectionLead::BetweenSections, palette);
            let group_sizes: Vec<String> = group_items.iter().map(|item| format_size(item.bytes)).collect();
            let group_titles: Vec<String> = group_items
                .iter()
                .map(|item| {
                    if item.labels.is_empty() {
                        item.id.clone()
                    } else {
                        item.labels.join(", ")
                    }
                })
                .collect();
            let group_details: Vec<String> = group_items
                .iter()
                .map(|item| {
                    let suffix = if item.partial { "+" } else { "" };
                    let noun = match language {
                        Language::Chinese => "个文件",
                        Language::English => {
                            if item.files == 1 {
                                "file"
                            } else {
                                "files"
                            }
                        }
                    };
                    format!(
                        "{count}{suffix} {noun} · {path}",
                        count = format_count(item.files),
                        path = shorten_path(&item.path)
                    )
                })
                .collect();
            let group_actions: Vec<Vec<(WorkspaceAction, f32)>> = group_items
                .iter()
                .map(|item| {
                    if item.owners == 0 {
                        vec![(WorkspaceAction::Cleanup, cleanup_w)]
                    } else {
                        let mut row = Vec::new();
                        if item.open.is_some() {
                            row.push((WorkspaceAction::Open, open_w));
                        }
                        if item.can_promote {
                            row.push((WorkspaceAction::Promote, promote_w));
                        }
                        row
                    }
                })
                .collect();
            let group_control_widths: Vec<f32> = group_actions
                .iter()
                .map(|actions| {
                    if actions.is_empty() {
                        60.0
                    } else {
                        60.0 + 8.0
                            + actions.iter().map(|(_, width)| *width).sum::<f32>()
                            + 8.0 * (actions.len() - 1) as f32
                    }
                })
                .collect();
            let heights = vec![ROW_MIN; group_items.len()];
            let rows = allocate_run(ui, width, &heights, palette);
            for (index, item) in group_items.iter().enumerate() {
                let row = rows[index];
                let control = control_rect(row, group_control_widths[index]);
                draw_workspace_row_text(
                    ui,
                    row,
                    control.left(),
                    &group_titles[index],
                    &group_details[index],
                    palette,
                );
                let size_rect = Rect::from_min_size(
                    Pos2::new(control.left(), control.center().y - CONTROL_HEIGHT * 0.5),
                    Vec2::new(60.0, CONTROL_HEIGHT),
                );
                draw_right_value(ui, size_rect, &group_sizes[index], palette);
                let mut x = size_rect.right() + 8.0;
                for (action, button_w) in &group_actions[index] {
                    let button_rect =
                        Rect::from_min_size(Pos2::new(x, control.top()), Vec2::new(*button_w, CONTROL_HEIGHT));
                    x += *button_w + 8.0;
                    match action {
                        WorkspaceAction::Open => {
                            if button_at(
                                app,
                                ui,
                                button_rect,
                                open_label,
                                None,
                                ButtonKind::Normal,
                                Id::unique(("settings-workspace-open", item.id.as_str())),
                                palette,
                            ) {
                                open_request = item.open.clone();
                            }
                        }
                        WorkspaceAction::Promote => {
                            if button_at(
                                app,
                                ui,
                                button_rect,
                                promote_label,
                                None,
                                ButtonKind::Normal,
                                Id::unique(("settings-workspace-promote", item.id.as_str())),
                                palette,
                            ) {
                                state.begin_workspace_promote(&item.id);
                            }
                        }
                        WorkspaceAction::Cleanup => {
                            if button_at(
                                app,
                                ui,
                                button_rect,
                                cleanup_label,
                                None,
                                ButtonKind::Danger,
                                Id::unique(("settings-workspace-cleanup", item.id.as_str())),
                                palette,
                            ) {
                                state.begin_workspace_cleanup(&item.id);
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
    if let Some(id) = state.workspace_cleanup.clone()
        && let Some(item) = items.iter().find(|item| item.id == id && item.owners == 0)
    {
        let panel_w = super::form_width(ui.ctx().content_rect().width(), 520.0);
        let (confirmed, close) = confirmation_popup(ui.ctx(), "settings-workspace-cleanup", |popup_ui| {
            draw_workspace_cleanup_confirmation(app, popup_ui, state, item, panel_w, palette)
        });
        if close {
            state.clear_workspace_cleanup();
        }
        if confirmed {
            return;
        }
    }
    if let Some(id) = state.workspace_promote.clone()
        && let Some(item) = items.iter().find(|item| item.id == id && item.can_promote)
    {
        let panel_w = super::form_width(ui.ctx().content_rect().width(), 580.0);
        let (confirmed, close) = confirmation_popup(ui.ctx(), "settings-workspace-promote", |popup_ui| {
            draw_workspace_promote_confirmation(app, popup_ui, state, item, panel_w, palette)
        });
        if close {
            state.clear_workspace_promote();
        }
        let _ = confirmed;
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

fn draw_workspace_cleanup_confirmation(
    app: &mut App,
    ui: &mut Ui,
    state: &mut SettingsState,
    item: &WorkspaceItem,
    width: f32,
    palette: Palette,
) -> bool {
    let language = app.cfg.language;
    let pad = 22.0;
    let panel_w = super::form_width(ui.ctx().content_rect().width(), 560.0);
    let inner_w = panel_w - pad * 2.0;
    let title = layout_text(
        ui.ctx(),
        t(
            language,
            "Permanently remove this workspace?",
            "要永久删除这个工作区吗？",
        ),
        FontId::new(14.0, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
        inner_w,
        Some(19.6),
    );
    let desc = layout_text(
        ui.ctx(),
        t(
            language,
            "The files in this workspace will be deleted. Files the conversations changed elsewhere are not touched. Type the workspace ID below to confirm.",
            "此工作区内的文件将被删除。对话在其他位置改动的文件不会受影响。请在下面输入工作区 ID 以确认。",
        ),
        FontId::new(13.0, fonts::regular()),
        palette.muted,
        inner_w,
        Some(20.15),
    );
    let id_label = layout_text(
        ui.ctx(),
        t(language, "Workspace ID", "工作区 ID"),
        FontId::new(12.0, fonts::regular()),
        palette.muted,
        inner_w,
        Some(18.0),
    );
    let id = layout_text(
        ui.ctx(),
        &item.id,
        FontId::new(13.0, fonts::named(fonts::MONO)),
        palette.ink,
        inner_w,
        Some(18.0),
    );
    let error = state.workspace_id_error.then(|| {
        layout_text(
            ui.ctx(),
            t(
                language,
                "The workspace ID does not match. Type it exactly.",
                "工作区 ID 不匹配，请完全按原样输入。",
            ),
            FontId::new(12.5, fonts::regular()),
            palette.red,
            inner_w,
            Some(18.0),
        )
    });
    let title_h = title.size().y;
    let desc_h = desc.size().y;
    let id_label_h = id_label.size().y;
    let id_h = id.size().y;
    let error_h = error.as_ref().map(|galley| 6.0 + galley.size().y).unwrap_or(0.0);
    let input_h = 36.0;
    let button_h = CONTROL_HEIGHT;
    let cancel_label = t(language, "Cancel", "取消");
    let remove_label = t(language, "Remove workspace", "删除工作区");
    let cancel_w = button_width(ui, cancel_label, None);
    let remove_w = button_width(ui, remove_label, None);
    let card_h = pad
        + title_h
        + 5.0
        + desc_h
        + 14.0
        + id_label_h
        + 4.0
        + id_h
        + 10.0
        + input_h
        + error_h
        + 14.0
        + button_h
        + pad;

    let (card, _) = ui.allocate_exact_size(Vec2::new(width, card_h), Sense::hover());
    let painter = ui.painter().clone();
    super::super::overlays::paint_panel_shadow(&painter, card, 14.0, app.dark, palette.raised);
    painter.rect_stroke(card, 14.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
    let x = card.left() + pad;
    let mut y = card.top() + pad;
    painter.galley(Pos2::new(x, y), title, Color32::PLACEHOLDER);
    y += title_h + 5.0;
    painter.galley(Pos2::new(x, y), desc, Color32::PLACEHOLDER);
    y += desc_h + 14.0;
    painter.galley(Pos2::new(x, y), id_label, Color32::PLACEHOLDER);
    y += id_label_h + 4.0;
    painter.galley(Pos2::new(x, y), id, Color32::PLACEHOLDER);
    y += id_h + 10.0;
    let input_id = Id::unique(("settings-workspace-id", item.id.as_str()));
    let input_rect = Rect::from_min_size(Pos2::new(x, y), Vec2::new(inner_w, input_h));
    if state.workspace_id_focus {
        ui.memory_mut(|memory| memory.request_focus(input_id));
        state.workspace_id_focus = false;
        ui.scroll_to_rect(card, Some(egui::Align::Center));
    }
    text_input_at(
        ui,
        input_rect,
        input_id,
        &mut state.workspace_id_draft,
        t(language, "Workspace ID", "工作区 ID"),
        false,
        palette,
    );
    y += input_h;
    if let Some(error) = error {
        y += 6.0;
        painter.galley(Pos2::new(x, y), error, Color32::PLACEHOLDER);
    }
    // The footer is anchored to the card's inner bottom edge. Reusing the text cursor here let a
    // wrapped description or an ID error push the buttons past the card, over the page note.
    let button_y = card_footer_top(card, pad, button_h);
    if trash_id_matches(&state.workspace_id_draft, &item.id) {
        state.workspace_id_error = false;
    }
    let remove_x = card.right() - pad - remove_w;
    let cancel_x = remove_x - 8.0 - cancel_w;
    let cancel_rect = Rect::from_min_size(Pos2::new(cancel_x, button_y), Vec2::new(cancel_w, button_h));
    let remove_rect = Rect::from_min_size(Pos2::new(remove_x, button_y), Vec2::new(remove_w, button_h));
    let cancel = button_at(
        app,
        ui,
        cancel_rect,
        cancel_label,
        None,
        ButtonKind::Normal,
        Id::unique(("settings-workspace-cancel", item.id.as_str())),
        palette,
    );
    let remove = button_at(
        app,
        ui,
        remove_rect,
        remove_label,
        None,
        ButtonKind::Danger,
        Id::unique(("settings-workspace-confirm", item.id.as_str())),
        palette,
    );
    if cancel {
        state.clear_workspace_cleanup();
    } else if remove {
        if !trash_id_matches(&state.workspace_id_draft, &item.id) {
            state.workspace_id_error = true;
        } else if !barehand_core::paths::is_safe_component(&item.id) {
            app.notify(
                t(language, "That workspace could not be removed", "该工作区无法删除"),
                4.0,
                None,
            );
        } else {
            match storage::remove_unowned_workspace(&app.store, &app.cfg.projects, &item.id) {
                Ok(removed) => {
                    app.notify(
                        t(
                            language,
                            if removed {
                                "Workspace removed"
                            } else {
                                "This workspace is now in use and was kept."
                            },
                            if removed {
                                "工作区已删除"
                            } else {
                                "此工作区正在使用，已保留。"
                            },
                        ),
                        4.0,
                        removed.then_some("check"),
                    );
                    state.clear_workspace_cleanup();
                    app.storage.workspaces.invalidate();
                    return true;
                }
                Err(error) => app.notice_with("That workspace could not be removed", "该工作区无法删除", error),
            }
        }
    }

    false
}

fn draw_workspace_promote_confirmation(
    app: &mut App,
    ui: &mut Ui,
    state: &mut SettingsState,
    item: &WorkspaceItem,
    width: f32,
    palette: Palette,
) -> bool {
    let language = app.cfg.language;
    let pad = 20.0;
    let inner_w = (width - pad * 2.0).max(20.0);
    let title = layout_text(
        ui.ctx(),
        t(language, "Move to project", "移动为项目"),
        FontId::new(14.0, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
        inner_w,
        Some(19.6),
    );
    let desc = layout_text(
        ui.ctx(),
        t(
            language,
            "Choose a new absolute project folder. Files will be copied or moved there. The original conversation and its context stay in place. Moving leaves its working folder empty and old file links may no longer work. Shared workspaces can only be copied.",
            "选择一个全新的绝对项目文件夹，文件会被复制或移动到那里。原对话及其上下文保持不变。移动会让原工作文件夹变空，旧的文件链接可能失效。共享的工作区只能复制。",
        ),
        FontId::new(13.0, fonts::regular()),
        palette.muted,
        inner_w,
        Some(20.15),
    );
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
    let label = layout_text(
        ui.ctx(),
        t(language, "New project folder", "新项目文件夹"),
        FontId::new(12.0, fonts::regular()),
        palette.muted,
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
    let title_h = title.size().y;
    let desc_h = desc.size().y;
    let source_h = source.size().y;
    let label_h = label.size().y;
    let error_h = error.as_ref().map(|galley| 6.0 + galley.size().y).unwrap_or(0.0);
    let input_h = 36.0;
    let button_h = CONTROL_HEIGHT;
    let cancel_label = t(language, "Cancel", "取消");
    let copy_label = t(language, "Copy (keep original)", "复制（保留原文件）");
    let move_label = t(language, "Move files", "移动文件");
    let cancel_w = button_width(ui, cancel_label, None);
    let copy_w = button_width(ui, copy_label, None);
    let move_w = button_width(ui, move_label, None);
    let card_h = pad
        + title_h
        + 5.0
        + desc_h
        + 6.0
        + source_h
        + 14.0
        + label_h
        + 4.0
        + input_h
        + error_h
        + 14.0
        + button_h
        + pad;

    let (card, _) = ui.allocate_exact_size(Vec2::new(width, card_h), Sense::hover());
    let painter = ui.painter().clone();
    super::super::overlays::paint_panel_shadow(&painter, card, 14.0, app.dark, palette.raised);
    painter.rect_stroke(card, 14.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
    let x = card.left() + pad;
    let mut y = card.top() + pad;
    painter.galley(Pos2::new(x, y), title, Color32::PLACEHOLDER);
    y += title_h + 5.0;
    painter.galley(Pos2::new(x, y), desc, Color32::PLACEHOLDER);
    y += desc_h + 6.0;
    painter.galley(Pos2::new(x, y), source, Color32::PLACEHOLDER);
    y += source_h + 14.0;
    painter.galley(Pos2::new(x, y), label, Color32::PLACEHOLDER);
    y += label_h + 4.0;
    let input_id = Id::unique(("settings-workspace-destination", item.id.as_str()));
    let input_rect = Rect::from_min_size(Pos2::new(x, y), Vec2::new(inner_w, input_h));
    if state.workspace_promote_focus {
        ui.memory_mut(|memory| memory.request_focus(input_id));
        state.workspace_promote_focus = false;
        ui.scroll_to_rect(card, Some(egui::Align::Center));
    }
    text_input_at(
        ui,
        input_rect,
        input_id,
        &mut state.workspace_destination,
        "C:\\Projects\\name",
        false,
        palette,
    );
    y += input_h;
    if let Some(galley) = error {
        y += 6.0;
        painter.galley(Pos2::new(x, y), galley, Color32::PLACEHOLDER);
    }
    let button_y = card_footer_top(card, pad, button_h);
    let move_x = card.right() - pad - move_w;
    let copy_x = move_x - 8.0 - copy_w;
    let cancel_x = copy_x - 8.0 - cancel_w;
    let cancel_rect = Rect::from_min_size(Pos2::new(cancel_x, button_y), Vec2::new(cancel_w, button_h));
    let copy_rect = Rect::from_min_size(Pos2::new(copy_x, button_y), Vec2::new(copy_w, button_h));
    let move_rect = Rect::from_min_size(Pos2::new(move_x, button_y), Vec2::new(move_w, button_h));
    let cancel = button_at(
        app,
        ui,
        cancel_rect,
        cancel_label,
        None,
        ButtonKind::Quiet,
        Id::unique(("settings-workspace-promote-cancel", item.id.as_str())),
        palette,
    );
    let copy = button_at(
        app,
        ui,
        copy_rect,
        copy_label,
        None,
        ButtonKind::Normal,
        Id::unique(("settings-workspace-promote-copy", item.id.as_str())),
        palette,
    );
    let move_files = button_at(
        app,
        ui,
        move_rect,
        move_label,
        None,
        ButtonKind::Normal,
        Id::unique(("settings-workspace-promote-move", item.id.as_str())),
        palette,
    );
    if cancel {
        state.clear_workspace_promote();
        return false;
    }
    let mut failure: Option<String> = None;
    if copy || move_files {
        match workspace_destination(&item.path, &state.workspace_destination, language) {
            Err(error) => failure = Some(error),
            Ok(target) => {
                if app.workspace_busy(&item.path) {
                    failure = Some(
                        t(
                            language,
                            "A session is working in this folder.",
                            "有会话正在此文件夹中工作。",
                        )
                        .to_owned(),
                    );
                } else if copy {
                    match copy_workspace_tree(&item.path, &target, true) {
                        Ok(()) => {
                            if app.register_project_path(target.clone()).is_some() {
                                app.notify(
                                    t(
                                        language,
                                        "Project ready. Start a new conversation there; the original conversation history is preserved.",
                                        "项目已就绪。在那里新建对话即可；原对话历史会保留。",
                                    ),
                                    5.0,
                                    Some("check"),
                                );
                                state.clear_workspace_promote();
                                app.storage.workspaces.invalidate();
                                return true;
                            }
                            let _ = std::fs::remove_dir_all(&target);
                            failure = Some(
                                t(
                                    language,
                                    "The new project folder could not be added.",
                                    "无法添加新的项目文件夹。",
                                )
                                .to_owned(),
                            );
                        }
                        Err(error) => {
                            let _ = std::fs::remove_dir_all(&target);
                            failure = Some(match language {
                                Language::Chinese => format!("无法复制工作区：{error}"),
                                Language::English => {
                                    format!("The workspace could not be copied: {error}")
                                }
                            });
                        }
                    }
                } else if item.owners != 1 {
                    failure = Some(
                        t(
                            language,
                            "This workspace is shared with another conversation or Trash entry. Copy it instead, so the other conversation keeps its files.",
                            "此工作区与其他对话或回收站条目共享。请改用复制，让另一个对话保留它的文件。",
                        )
                        .to_owned(),
                    );
                } else if item.path.join(".git").is_file() {
                    failure = Some(
                        t(
                            language,
                            "This is a linked worktree. Manage its location in Git instead.",
                            "这是链接的工作树，请在 Git 中管理它的位置。",
                        )
                        .to_owned(),
                    );
                } else {
                    app.stop_terminals_for_workspace(&item.path);
                    match move_workspace_tree(&item.path, &target) {
                        Ok(()) => {
                            app.refresh_workbench_files();
                            app.storage.workspaces.invalidate();
                            if app.register_project_path(target).is_some() {
                                // The conversation still points at the copied-from folder, so its
                                // own row is wrong the moment the files have gone.
                                app.storage.workspaces.invalidate();
                                app.notify(
                                    t(
                                        language,
                                        "Project ready. Start a new conversation there; the original conversation history is preserved.",
                                        "项目已就绪。在那里新建对话即可；原对话历史会保留。",
                                    ),
                                    5.0,
                                    Some("check"),
                                );
                                state.clear_workspace_promote();
                                return true;
                            }
                            failure = Some(
                                t(
                                    language,
                                    "The new project folder could not be added.",
                                    "无法添加新的项目文件夹。",
                                )
                                .to_owned(),
                            );
                        }
                        Err(error) => {
                            app.storage.workspaces.invalidate();
                            failure = Some(match language {
                                Language::Chinese => format!("无法移动工作区：{error}"),
                                Language::English => {
                                    format!("The workspace could not be moved: {error}")
                                }
                            });
                        }
                    }
                }
            }
        }
    }
    if let Some(error) = failure {
        state.workspace_promote_error = Some(error);
        state.workspace_promote_focus = true;
    }
    false
}

fn workspace_destination(source: &Path, raw: &str, language: Language) -> Result<PathBuf, String> {
    let absolute = t(language, "Choose an absolute destination path.", "请选择绝对目标路径。");
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(absolute.to_owned());
    }
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return Err(absolute.to_owned());
    }
    if std::fs::symlink_metadata(&path).is_ok() {
        return Err(t(
            language,
            "The destination already exists. Choose a new name; nothing was overwritten.",
            "目标已存在。请换一个新名称；没有覆盖任何内容。",
        )
        .to_owned());
    }
    let Some(name) = path.file_name() else {
        return Err(t(
            language,
            "Choose a folder name for the new project.",
            "请为新项目选择一个文件夹名称。",
        )
        .to_owned());
    };
    let Some(parent) = path.parent() else {
        return Err(t(
            language,
            "The destination's parent folder does not exist.",
            "目标的上级文件夹不存在。",
        )
        .to_owned());
    };
    if !parent.is_dir() {
        return Err(t(
            language,
            "The destination's parent folder does not exist.",
            "目标的上级文件夹不存在。",
        )
        .to_owned());
    }
    let parent = parent.canonicalize().map_err(|error| match language {
        Language::Chinese => format!("无法读取目标的上级文件夹：{error}"),
        Language::English => {
            format!("The destination's parent folder could not be read: {error}")
        }
    })?;
    let target = parent.join(name);
    if std::fs::symlink_metadata(&target).is_ok() {
        return Err(t(
            language,
            "The destination already exists. Choose a new name; nothing was overwritten.",
            "目标已存在。请换一个新名称；没有覆盖任何内容。",
        )
        .to_owned());
    }
    let source = source.canonicalize().map_err(|error| match language {
        Language::Chinese => format!("无法读取工作区：{error}"),
        Language::English => format!("The workspace could not be read: {error}"),
    })?;
    if target == source || target.starts_with(&source) {
        return Err(t(
            language,
            "Choose a destination outside the source workspace.",
            "请选择源工作区之外的目标位置。",
        )
        .to_owned());
    }
    Ok(target)
}

fn copy_workspace_tree(source: &Path, target: &Path, skip_git: bool) -> std::io::Result<()> {
    std::fs::create_dir(target)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        if skip_git && name.to_string_lossy() == ".git" {
            continue;
        }
        let file_type = entry.file_type()?;
        let destination = target.join(&name);
        if file_type.is_symlink() {
            let link = std::fs::read_link(entry.path())?;
            let target_meta = std::fs::metadata(entry.path())?;
            if target_meta.is_dir() {
                std::os::windows::fs::symlink_dir(&link, &destination)?;
            } else {
                std::os::windows::fs::symlink_file(&link, &destination)?;
            }
        } else if file_type.is_dir() {
            copy_workspace_tree(&entry.path(), &destination, skip_git)?;
        } else if file_type.is_file() {
            std::fs::copy(entry.path(), destination)?;
        } else {
            return Err(std::io::Error::other(format!(
                "unsupported entry {}",
                entry.path().display()
            )));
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
        Err(_) => {
            if let Err(error) = copy_workspace_tree(source, target, false) {
                let _ = std::fs::remove_dir_all(target);
                return Err(error);
            }
            if let Err(error) = std::fs::remove_dir_all(source) {
                let _ = std::fs::remove_dir_all(target);
                return Err(error);
            }
            std::fs::create_dir_all(source)
        }
    }
}

pub(super) fn draw_trash_page(app: &mut App, ui: &mut Ui, state: &mut SettingsState, width: f32, palette: Palette) {
    let language = app.cfg.language;
    let store = app.store.clone();
    app.storage
        .trash
        .update(ui.ctx(), move |_, cancel| storage::collect_trash(&store, cancel));
    let Some(items) = app.storage.trash.value.clone() else {
        inventory_placeholder(ui, width, palette, language, app.storage.trash.error.as_deref());
        return;
    };
    if state
        .trash_confirm
        .as_ref()
        .is_some_and(|confirmed| !items.iter().any(|item| item.id == *confirmed))
    {
        state.clear_trash_delete();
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
        })
        .collect();
    let heights = row_heights(ui, width, &specs);
    let rows = allocate_run(ui, width, &heights, palette);
    let mut restore: Option<String> = None;
    for (index, item) in items.iter().enumerate() {
        draw_row_text(ui, rows[index], &specs[index], palette);
        let control = control_rect(rows[index], control_w);
        let restore_rect = Rect::from_min_size(control.min, Vec2::new(restore_w, CONTROL_HEIGHT));
        let delete_rect = Rect::from_min_size(
            Pos2::new(control.right() - delete_w, control.top()),
            Vec2::new(delete_w, CONTROL_HEIGHT),
        );
        if button_at(
            app,
            ui,
            restore_rect,
            restore_label,
            None,
            ButtonKind::Normal,
            Id::unique(("settings-trash-restore", item.id.as_str())),
            palette,
        ) {
            restore = Some(item.id.clone());
        } else if button_at(
            app,
            ui,
            delete_rect,
            delete_label,
            None,
            ButtonKind::Danger,
            Id::unique(("settings-trash-delete", item.id.as_str())),
            palette,
        ) {
            state.begin_trash_delete(&item.id);
        }
    }
    if let Some(id) = restore {
        if app.store.restore(&id).is_ok() {
            app.reload_sessions();
            app.notify(t(language, "Conversation restored", "对话已恢复"), 3.0, Some("check"));
            state.clear_trash_delete();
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
    if let Some(id) = state.trash_confirm.clone()
        && let Some(item) = items.iter().find(|item| item.id == id)
    {
        let panel_w = super::form_width(ui.ctx().content_rect().width(), 560.0);
        let (confirmed, close) = confirmation_popup(ui.ctx(), "settings-trash-confirm", |popup_ui| {
            draw_trash_delete_confirmation(app, popup_ui, state, item, panel_w, palette)
        });
        if close {
            state.clear_trash_delete();
        }
        if confirmed {
            return;
        }
    }
    trash_note(ui, width, language, palette);
}

/// Ask for the conversation ID before permanently deleting a trashed conversation.
/// Returns true when the deletion happened.
fn draw_trash_delete_confirmation(
    app: &mut App,
    ui: &mut Ui,
    state: &mut SettingsState,
    item: &TrashItem,
    width: f32,
    palette: Palette,
) -> bool {
    let language = app.cfg.language;
    let pad = 20.0;
    let inner_w = (width - pad * 2.0).max(20.0);
    let title = layout_text(
        ui.ctx(),
        t(language, "Delete this conversation for good?", "要永久删除这个对话吗？"),
        FontId::new(14.0, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
        inner_w,
        Some(19.6),
    );
    let desc_text = match language {
        Language::Chinese => format!("“{}” 将无法再恢复。请在下面输入对话 ID 以确认。", item.title(language)),
        Language::English => format!(
            "“{}” will no longer be restorable. Type the conversation ID below to confirm.",
            item.title(language)
        ),
    };
    let desc = layout_text(
        ui.ctx(),
        &desc_text,
        FontId::new(13.0, fonts::regular()),
        palette.muted,
        inner_w,
        Some(20.15),
    );
    let id_label = layout_text(
        ui.ctx(),
        t(language, "Conversation ID", "对话 ID"),
        FontId::new(12.0, fonts::regular()),
        palette.muted,
        inner_w,
        Some(18.0),
    );
    let id = layout_text(
        ui.ctx(),
        &item.id,
        FontId::new(13.0, fonts::named(fonts::MONO)),
        palette.ink,
        inner_w,
        Some(18.0),
    );
    let error = state.trash_id_error.then(|| {
        layout_text(
            ui.ctx(),
            t(
                language,
                "The conversation ID does not match. Type it exactly.",
                "对话 ID 不匹配，请完全按原样输入。",
            ),
            FontId::new(12.5, fonts::regular()),
            palette.red,
            inner_w,
            Some(18.0),
        )
    });
    let title_h = title.size().y;
    let desc_h = desc.size().y;
    let id_label_h = id_label.size().y;
    let id_h = id.size().y;
    let error_h = error.as_ref().map(|galley| 6.0 + galley.size().y).unwrap_or(0.0);
    let input_h = 36.0;
    let button_h = CONTROL_HEIGHT;
    let cancel_label = t(language, "Cancel", "取消");
    let delete_label = t(language, "Delete for good", "永久删除");
    let cancel_w = button_width(ui, cancel_label, None);
    let delete_w = button_width(ui, delete_label, None);
    let card_h = pad
        + title_h
        + 5.0
        + desc_h
        + 14.0
        + id_label_h
        + 4.0
        + id_h
        + 10.0
        + input_h
        + error_h
        + 14.0
        + button_h
        + pad;

    let (card, _) = ui.allocate_exact_size(Vec2::new(width, card_h), Sense::hover());
    let painter = ui.painter().clone();
    super::super::overlays::paint_panel_shadow(&painter, card, 14.0, app.dark, palette.raised);
    painter.rect_stroke(card, 14.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);

    let x = card.left() + pad;
    let mut y = card.top() + pad;
    painter.galley(Pos2::new(x, y), title, Color32::PLACEHOLDER);
    y += title_h + 5.0;
    painter.galley(Pos2::new(x, y), desc, Color32::PLACEHOLDER);
    y += desc_h + 14.0;
    painter.galley(Pos2::new(x, y), id_label, Color32::PLACEHOLDER);
    y += id_label_h + 4.0;
    painter.galley(Pos2::new(x, y), id, Color32::PLACEHOLDER);
    y += id_h + 10.0;

    let input_id = Id::unique(("settings-trash-id", item.id.as_str()));
    let input_rect = Rect::from_min_size(Pos2::new(x, y), Vec2::new(inner_w, input_h));
    if state.trash_id_focus {
        ui.memory_mut(|memory| memory.request_focus(input_id));
        state.trash_id_focus = false;
        ui.scroll_to_rect(card, Some(egui::Align::Center));
    }
    text_input_at(
        ui,
        input_rect,
        input_id,
        &mut state.trash_id_draft,
        t(language, "Conversation ID", "对话 ID"),
        false,
        palette,
    );
    y += input_h;
    if let Some(error) = error {
        y += 6.0;
        painter.galley(Pos2::new(x, y), error, Color32::PLACEHOLDER);
    }
    let button_y = card_footer_top(card, pad, button_h);
    if trash_id_matches(&state.trash_id_draft, &item.id) {
        state.trash_id_error = false;
    }

    let delete_x = card.right() - pad - delete_w;
    let cancel_x = delete_x - 8.0 - cancel_w;
    let cancel_rect = Rect::from_min_size(Pos2::new(cancel_x, button_y), Vec2::new(cancel_w, button_h));
    let delete_rect = Rect::from_min_size(Pos2::new(delete_x, button_y), Vec2::new(delete_w, button_h));
    let cancel = button_at(
        app,
        ui,
        cancel_rect,
        cancel_label,
        None,
        ButtonKind::Normal,
        Id::unique(("settings-trash-cancel", item.id.as_str())),
        palette,
    );
    let delete = button_at(
        app,
        ui,
        delete_rect,
        delete_label,
        None,
        ButtonKind::Danger,
        Id::unique(("settings-trash-confirm", item.id.as_str())),
        palette,
    );
    if cancel {
        state.clear_trash_delete();
    } else if delete {
        if !trash_id_matches(&state.trash_id_draft, &item.id) {
            state.trash_id_error = true;
        } else {
            if let Err(error) = storage::remove_trashed(&app.store, &item.id) {
                // The row is re-read so the page never keeps offering a deletion that failed.
                app.storage.trash.invalidate();
                app.notice_with("That conversation could not be deleted", "该对话无法删除", error);
                return false;
            }
            match storage::remove_unowned_workspace(&app.store, &app.cfg.projects, &item.id) {
                Ok(_) => app.notify(
                    t(language, "Conversation deleted for good", "对话已永久删除"),
                    3.0,
                    None,
                ),
                Err(error) => app.notice_with(
                    "Conversation deleted; its workspace was kept",
                    "对话已删除，工作区已保留",
                    error,
                ),
            }
            app.storage.invalidate();
            state.clear_trash_delete();
            return true;
        }
    }

    false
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
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64());
    copyright_years_at(now)
}

fn copyright_years_at(now: f64) -> String {
    let (year, _, _) = civil_from_days((now / 86_400.0).round() as i64);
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
    let content_h = title_galley.size().y + tagline.size().y;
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
        Pos2::new(text_x, text_top + title_galley.size().y),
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
    let specs: Vec<RowSpec> = health_rows
        .iter()
        .map(|(title, _, desc)| RowSpec {
            title,
            desc: Some(desc.as_str()),
            control_width: health_value_w,
        })
        .collect();
    let heights = row_heights(ui, width, &specs);
    let rows = allocate_run(ui, width, &heights, palette);
    for (index, spec) in specs.iter().enumerate() {
        draw_row_text(ui, rows[index], spec, palette);
        draw_right_value(
            ui,
            control_rect(rows[index], health_value_w),
            &health_rows[index].1,
            palette,
        );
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
    let settings_path = shorten_path(&app.paths.config_file());
    let conversations_path = shorten_path(&app.paths.sessions_dir());
    let commands_path = shorten_path(&app.paths.root().join("commands"));
    let copy_label = t(language, "Copy path", "复制路径");
    let copy_w = button_width(ui, copy_label, None);
    let rows_data = [
        (t(language, "Settings", "设置"), settings_path),
        (t(language, "Conversations", "对话"), conversations_path),
        (t(language, "Commands", "命令"), commands_path),
    ];
    let specs: Vec<RowSpec> = rows_data
        .iter()
        .map(|(title, path)| RowSpec {
            title,
            desc: Some(path.as_str()),
            control_width: copy_w,
        })
        .collect();
    let heights = row_heights(ui, width, &specs);
    let rows = allocate_run(ui, width, &heights, palette);
    for (index, spec) in specs.iter().enumerate() {
        draw_row_text(ui, rows[index], spec, palette);
        if button_at(
            app,
            ui,
            control_rect(rows[index], copy_w),
            copy_label,
            None,
            ButtonKind::Normal,
            Id::unique(("settings-about-copy", rows_data[index].0)),
            palette,
        ) {
            ui.ctx().copy_text(rows_data[index].1.clone());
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
    let specs: Vec<RowSpec> = build_rows
        .iter()
        .map(|(title, _)| RowSpec {
            title,
            desc: None,
            control_width: value_w,
        })
        .collect();
    let heights = row_heights(ui, width, &specs);
    let rows = allocate_run(ui, width, &heights, palette);
    for (index, spec) in specs.iter().enumerate() {
        draw_row_text(ui, rows[index], spec, palette);
        draw_right_value(ui, control_rect(rows[index], value_w), &build_rows[index].1, palette);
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
    }];
    let heights = row_heights(ui, width, &specs);
    let rows = allocate_run(ui, width, &heights, palette);
    draw_row_text(ui, rows[0], &specs[0], palette);
    if button_at(
        app,
        ui,
        control_rect(rows[0], copy_diag_w),
        diagnostics_label,
        None,
        ButtonKind::Normal,
        Id::unique("settings-about-diagnostics"),
        palette,
    ) {
        let report = diagnostics_report(app);
        ui.ctx().copy_text(report);
        app.notify(t(language, "Diagnostics copied", "诊断信息已复制"), 2.0, Some("check"));
    }
}

/// The Trash count shown on About. It counts the archived conversations the window already
/// loaded at startup, so the page never lists the sessions or trash folders once a frame.
fn about_trash_count(app: &App) -> usize {
    app.archived_sessions.len()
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
            app.store.trashed().len(),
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

    fn workspace_test_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("barehand-workspace-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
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
    fn usage_cache_key_changes_with_labels_and_session_providers() {
        let mut connections = BTreeMap::new();
        connections.insert(
            "custom-2".to_owned(),
            ConnectionConfig {
                service: Some("custom".into()),
                label: Some("Work gateway".into()),
                ..ConnectionConfig::default()
            },
        );
        let sessions = vec![SessionMeta {
            id: "s1".into(),
            provider: Some("custom-2".into()),
            ..SessionMeta::default()
        }];
        let first = usage_cache_fingerprint(&sessions, &connections);

        let mut renamed = connections.clone();
        renamed.get_mut("custom-2").unwrap().label = Some("Work gateway 2".into());
        assert_ne!(
            first,
            usage_cache_fingerprint(&sessions, &renamed),
            "a label change rebuilds the cached filter labels"
        );

        let mut moved = sessions.clone();
        moved[0].provider = Some("custom-3".into());
        assert_ne!(
            first,
            usage_cache_fingerprint(&moved, &connections),
            "a conversation provider change rebuilds the cached filter labels"
        );
        assert_eq!(first, usage_cache_fingerprint(&sessions, &connections));
    }

    #[test]
    fn usage_reads_are_kept_while_the_conversation_is_unchanged() {
        use barehand_core::session::{RunState, SessionMeta};
        let run = |input: u64| RunState {
            input_tokens: input,
            ..RunState::default()
        };
        let session = |id: &str, updated: f64| SessionMeta {
            id: id.into(),
            updated,
            ..SessionMeta::default()
        };
        let mut reads = UsageReads::default();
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
        reads.discard_unlisted(&[session("a", 2.0)]);
        assert_eq!(reads.0.len(), 1);
    }

    #[test]
    fn workspace_inventory_counts_files_and_reports_a_cap() {
        let root = std::env::temp_dir().join(format!("barehand-workspace-inventory-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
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

    #[test]
    fn workspace_destination_errors_speak_both_languages() {
        let root = workspace_test_dir("destination-language");
        let source = root.join("source");
        std::fs::create_dir_all(&source).unwrap();
        let english = workspace_destination(&source, "", Language::English).unwrap_err();
        let chinese = workspace_destination(&source, "", Language::Chinese).unwrap_err();
        assert!(english.contains("absolute"));
        assert!(chinese.contains("绝对"));
        assert_ne!(english, chinese);
    }

    #[test]
    fn workspace_destinations_must_be_new_absolute_folders() {
        let root = workspace_test_dir("destination");
        let source = root.join("source");
        std::fs::create_dir_all(source.join("nested")).unwrap();
        std::fs::create_dir_all(root.join("parent")).unwrap();
        assert!(workspace_destination(&source, "", Language::English).is_err());
        assert!(workspace_destination(&source, "relative\\new", Language::English).is_err());
        let existing = root.join("parent").join("existing");
        std::fs::create_dir_all(&existing).unwrap();
        assert!(workspace_destination(&source, &existing.to_string_lossy(), Language::English).is_err());
        let missing = root.join("missing").join("new");
        assert!(workspace_destination(&source, &missing.to_string_lossy(), Language::English).is_err());
        let inside = source.join("inside");
        assert!(workspace_destination(&source, &inside.to_string_lossy(), Language::English).is_err());
        let good = root.join("parent").join("new");
        let target = workspace_destination(&source, &good.to_string_lossy(), Language::English).unwrap();
        assert_eq!(target.parent().unwrap(), root.join("parent").canonicalize().unwrap());
        assert_eq!(target.file_name().unwrap(), "new");
        let _ = std::fs::remove_dir_all(&root);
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

        let copy = root.join("copy");
        copy_workspace_tree(&source, &copy, true).unwrap();
        assert!(copy.join("a.txt").is_file());
        assert!(copy.join("nested").join("b.txt").is_file());
        assert!(copy.join(".env").is_file());
        assert!(!copy.join(".git").exists());

        let full = root.join("full");
        copy_workspace_tree(&source, &full, false).unwrap();
        assert!(full.join(".git").join("config").is_file());

        let moved = root.join("moved");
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
