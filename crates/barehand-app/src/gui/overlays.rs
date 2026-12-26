//! Quick switcher, activity, workspace, session menus and the small management dialogs.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use barehand_core::config::{Language, Project};
use barehand_core::session::SessionMeta;
use barehand_core::time::now_unix;
use barehand_ui::fonts;
use barehand_ui::theme::Palette;
use barehand_ui::widgets::{layout_text, line};
use egui::{
    Align, Color32, Context, CursorIcon, FontId, Id, Layout, Modifiers, Order, Pos2, Rect, Sense, Stroke, StrokeKind,
    Ui, Vec2,
};

use crate::gui::git_panel::{QuickAction, QuickKind};
use crate::gui::i18n::t;

use super::shortcuts::{KeyBindings, ShortcutAction};
use super::{App, with_alpha};
use barehand_ui::widgets::{self, ButtonKind};

pub struct PaletteState {
    query: String,
    last_query: String,
    selected: usize,
    focus: bool,
    last_pointer: Option<Pos2>,
    scroll_selected: bool,
}

impl PaletteState {
    pub fn new() -> Self {
        Self {
            query: String::new(),
            last_query: String::new(),
            selected: 0,
            focus: true,
            last_pointer: None,
            scroll_selected: false,
        }
    }

    pub fn refocus(&mut self) {
        self.focus = true;
    }
}

pub struct RenameState {
    session_id: String,
    title: String,
    focus: bool,
}

impl RenameState {
    pub fn new(session_id: &str, title: &str) -> Self {
        Self {
            session_id: session_id.to_owned(),
            title: title.to_owned(),
            focus: true,
        }
    }

    pub fn refocus(&mut self) {
        self.focus = true;
    }
}

pub struct DeleteState {
    session_id: String,
    title: String,
}

impl DeleteState {
    pub fn new(session_id: &str, title: &str) -> Self {
        Self {
            session_id: session_id.to_owned(),
            title: title.to_owned(),
        }
    }
}

pub struct GitQuickState {
    action: QuickAction,
    message: String,
    focus: bool,
}

impl GitQuickState {
    pub fn new(action: QuickAction, message: String) -> Self {
        Self {
            focus: needs_commit_message(action.kind),
            action,
            message,
        }
    }

    pub fn refocus(&mut self) {
        self.focus = needs_commit_message(self.action.kind);
    }

    fn title(&self, language: Language) -> &'static str {
        match self.action.kind {
            QuickKind::Commit => t(language, "Commit", "提交"),
            QuickKind::CommitPush => t(language, "Commit and push?", "提交并推送？"),
            QuickKind::Pull => t(language, "Pull?", "拉取？"),
            QuickKind::Push => t(language, "Push?", "推送？"),
            QuickKind::CreatePr => t(language, "Open a pull request?", "创建拉取请求？"),
            QuickKind::ViewPr => t(language, "View pull request?", "查看拉取请求？"),
            QuickKind::Hint => "",
        }
    }

    fn body(&self, language: Language) -> String {
        let action = &self.action;
        if language == Language::Chinese {
            let to = if action.to.is_empty() {
                "远程仓库"
            } else {
                &action.to
            };
            let base = if action.base.is_empty() {
                "默认分支"
            } else {
                &action.base
            };
            return match action.kind {
                QuickKind::Commit => format!("将所有 {} 个文件的改动提交到 {}？", action.changes, action.branch),
                QuickKind::CommitPush => format!("提交全部改动并推送到 {to}？"),
                QuickKind::Pull => format!("将 {} 快进到 {to}？", action.branch),
                QuickKind::Push => format!("将 {} 个提交推送到 {to}？", action.ahead),
                QuickKind::CreatePr => format!("推送 {} 并向 {base} 创建拉取请求？", action.branch),
                QuickKind::ViewPr => format!("在浏览器中查看 {} 的拉取请求？", action.branch),
                QuickKind::Hint => String::new(),
            };
        }
        match action.kind {
            QuickKind::Commit => format!(
                "Commit all {} changed file{} on {}?",
                action.changes,
                if action.changes == 1 { "" } else { "s" },
                action.branch
            ),
            QuickKind::CommitPush => format!(
                "Commit all changes and push to {}?",
                if action.to.is_empty() {
                    "the remote"
                } else {
                    action.to.as_str()
                }
            ),
            QuickKind::Pull => format!(
                "Fast-forward {} to {}?",
                action.branch,
                if action.to.is_empty() {
                    "its upstream"
                } else {
                    action.to.as_str()
                }
            ),
            QuickKind::Push => format!(
                "Push {} commit{} to {}?",
                action.ahead,
                if action.ahead == 1 { "" } else { "s" },
                if action.to.is_empty() {
                    "the remote"
                } else {
                    action.to.as_str()
                }
            ),
            QuickKind::CreatePr => format!(
                "Push {} and open a pull request into {}?",
                action.branch,
                if action.base.is_empty() {
                    "the default branch"
                } else {
                    action.base.as_str()
                }
            ),
            QuickKind::ViewPr => format!("Open the pull request for {} in the browser?", action.branch),
            QuickKind::Hint => String::new(),
        }
    }

    fn confirm_label(&self, language: Language) -> &'static str {
        match self.action.kind {
            QuickKind::CreatePr => t(language, "Continue", "继续"),
            QuickKind::ViewPr => t(language, "Open", "打开"),
            QuickKind::Hint => t(language, "Close", "关闭"),
            _ => quick_label(&self.action, language),
        }
    }
}

fn quick_label(action: &QuickAction, language: Language) -> &'static str {
    t(
        language,
        action.label,
        match action.kind {
            QuickKind::Commit => "提交",
            QuickKind::CommitPush => "提交并推送",
            QuickKind::Pull => "拉取",
            QuickKind::Push => "推送",
            QuickKind::CreatePr => "创建拉取请求",
            QuickKind::ViewPr => "查看拉取请求",
            QuickKind::Hint => "Git",
        },
    )
}

fn needs_commit_message(kind: QuickKind) -> bool {
    matches!(kind, QuickKind::Commit | QuickKind::CommitPush)
}

pub struct MenuState {
    anchor: Pos2,
    kind: MenuKind,
}

enum MenuKind {
    Session {
        id: String,
        pinned: bool,
        cwd: String,
        busy: bool,
        unread: bool,
    },
    Project {
        name: String,
        path: String,
    },
}

#[derive(Clone)]
enum MenuAction {
    Rename(String),
    Pin(String, bool),
    MarkUnread(String),
    Archive(String),
    Delete(String),
    Copy(String, &'static str),
    CopyWorkingDirectory(String),
    Context(String),
    UndoChanges,
    Rewind,
    CopyLastReply,
    ExportMarkdown(String),
    ExportHtml(String),
    NewInProject(String),
    RemoveProject(String),
    ArchivedProject(String, String),
}

enum MenuEntry {
    Separator,
    Item {
        label: String,
        action: Option<MenuAction>,
        danger: bool,
        disabled: bool,
    },
}

fn menu_entry_icon(action: Option<&MenuAction>) -> Option<&'static str> {
    Some(match action? {
        MenuAction::Rename(_) => "pencil",
        MenuAction::Pin(_, _) => "pin",
        MenuAction::MarkUnread(_) => "unread",
        MenuAction::Archive(_) => "archive",
        MenuAction::Delete(_) => "trash",
        MenuAction::Copy(_, _) => "copy",
        MenuAction::CopyWorkingDirectory(_) => return None,
        MenuAction::Context(_) => "overview",
        MenuAction::UndoChanges => "refresh",
        MenuAction::Rewind => "rewind",
        MenuAction::CopyLastReply => "copy",
        MenuAction::ExportMarkdown(_) => "external",
        // Apple's Human Interface Guidelines, and FreeHand before it, keep menus quiet: among
        // items doing the same kind of job only the first carries the SVG icon, while every label
        // keeps the same left edge. `Copy the last reply` is the primary copy action and `Export as
        // Markdown` the primary export; their companions (`Copy working directory`, `Export as
        // HTML`) stay text-only even in menus where the primary row is absent.
        MenuAction::ExportHtml(_) => return None,
        MenuAction::NewInProject(_) => "plus",
        MenuAction::RemoveProject(_) => "trash",
        MenuAction::ArchivedProject(_, _) => "inbox",
    })
}

/// Resolve each row's icon under the one-icon-per-kind rule above. Returns an entry for every menu
/// entry, including separators.
fn menu_entry_icons(entries: &[MenuEntry]) -> Vec<Option<&'static str>> {
    let mut painted: Vec<&'static str> = Vec::new();
    entries
        .iter()
        .map(|entry| match entry {
            MenuEntry::Separator => None,
            MenuEntry::Item { action, .. } => {
                let icon = menu_entry_icon(action.as_ref())?;
                if painted.contains(&icon) {
                    None
                } else {
                    painted.push(icon);
                    Some(icon)
                }
            }
        })
        .collect()
}

impl MenuState {
    pub fn session(meta: &SessionMeta, busy: bool, unread: bool, anchor: Pos2) -> Self {
        Self {
            anchor,
            kind: MenuKind::Session {
                id: meta.id.clone(),
                pinned: meta.pinned,
                cwd: meta.cwd.clone(),
                busy,
                unread,
            },
        }
    }

    pub fn project(project: &Project, anchor: Pos2) -> Self {
        Self {
            anchor,
            kind: MenuKind::Project {
                name: project.name.clone(),
                path: project.path.clone(),
            },
        }
    }

    pub fn is_session(&self, id: &str) -> bool {
        matches!(&self.kind, MenuKind::Session { id: other, .. } if other == id)
    }

    pub fn is_project(&self, path: &str) -> bool {
        matches!(&self.kind, MenuKind::Project { path: other, .. } if other.eq_ignore_ascii_case(path))
    }
}

#[derive(Clone)]
enum PaletteAction {
    OpenSession(String),
    OpenArchived(String),
    NewInProject(String),
    NewConversation,
    Settings,
    Activity,
    Workspace,
    ToggleSidebar,
    FilterSessions,
    Archived,
}

struct Choice {
    group: &'static str,
    label: String,
    detail: String,
    line: Option<String>,
    hint: Option<String>,
    action: PaletteAction,
}

pub(super) fn draw(app: &mut App, ctx: &Context, screen: Rect) {
    if !app.archived_open && app.menu.is_none() {
        app.archive_rows.clear();
    }
    if app.command_palette.is_none() {
        app.palette_search.invalidate();
    }
    if app.settings.is_some() {
        app.context_menu = None;
        return;
    }
    if app.context_menu.is_some() {
        draw_context_menu(app, ctx, screen);
    }
    if app.menu.is_some() {
        draw_menu(app, ctx, screen);
    }
    if app.command_palette.is_some() {
        draw_palette(app, ctx, screen);
    }
    if app.rename_dialog.is_some() {
        draw_rename(app, ctx, screen);
    }
    if app.branch_chip.new_branch_open {
        draw_new_branch(app, ctx, screen);
    }
    if app.delete_dialog.is_some() {
        draw_delete(app, ctx, screen);
    }
    if app.activity_open {
        draw_activity(app, ctx, screen);
    }
    if app.workspace_open {
        draw_workspace(app, ctx, screen);
    }
    if app.git_quick.is_some() {
        draw_git_quick(app, ctx, screen);
    }
    if app.archived_open {
        draw_archived(app, ctx, screen);
    }
    app.overlay_suppress = false;
}

fn draw_context_menu(app: &mut App, ctx: &Context, screen: Rect) {
    let suppress = app.overlay_suppress;
    let Some(mut menu) = app.context_menu.take() else {
        return;
    };
    let outcome = crate::gui::context_menu::draw(ctx, screen, &mut menu, app.palette, &mut app.icons, suppress);
    if let Some(action) = outcome.action {
        app.context_menu = None;
        app.handle_context_action(ctx, action);
        app.restore_context_focus(ctx);
    } else if outcome.close {
        app.context_menu = None;
        app.restore_context_focus(ctx);
    } else {
        app.context_menu = Some(menu);
    }
}

fn palette_panel(screen: Rect, fixed: f32, content_height: f32) -> Rect {
    let available = screen.shrink2(Vec2::new(
        12.0_f32.min(screen.width() * 0.5),
        20.0_f32.min(screen.height() * 0.5),
    ));
    let height = (fixed + content_height.clamp(60.0, 473.2)).min(available.height());
    Rect::from_center_size(screen.center(), Vec2::new(available.width().min(660.0), height))
}

fn draw_palette(app: &mut App, ctx: &Context, screen: Rect) {
    let palette: Palette = app.palette;
    let language = app.cfg.language;
    let Some(mut state) = app.command_palette.take() else {
        return;
    };
    let suppress = app.overlay_suppress;
    let input_id = Id::unique("command-palette-input");
    app.palette_search
        .update(ctx, &app.store, &state.query, &app.cfg.projects);
    let mut choices = palette_choices(app, &state);
    let title_line = 12.0 * 1.45;
    let status_line = 12.0 * 1.45;
    let fixed = 14.0 + title_line + 10.0 + 42.0 + 10.0 + 10.0 + status_line + 10.0;
    let panel = palette_panel(screen, fixed, choices_height(&choices));
    let title_top = panel.top() + 14.0 + 2.0;
    let input_rect = Rect::from_min_size(
        Pos2::new(panel.left() + 14.0, title_top + title_line + 10.0),
        Vec2::new(panel.width() - 28.0, 42.0),
    );
    let results_top = input_rect.bottom() + 10.0;
    let status_top = panel.bottom() - 10.0 - status_line;
    let results_rect = Rect::from_min_max(
        Pos2::new(panel.left() + 8.0, results_top),
        Pos2::new(panel.right() - 8.0, status_top - 10.0),
    );

    // Keys are consumed before the field is added, so its caret does not take the arrows.
    let input_active = state.focus || ctx.memory(|memory| memory.has_focus(input_id));
    if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, egui::Key::Escape)) {
        app.command_palette = None;
        return;
    }
    let mut action: Option<PaletteAction> = None;
    if input_active {
        let down = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, egui::Key::ArrowDown));
        let up = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, egui::Key::ArrowUp));
        let enter = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, egui::Key::Enter));
        if (down || up) && !choices.is_empty() {
            if down {
                state.selected = (state.selected + 1).min(choices.len() - 1);
            } else {
                state.selected = state.selected.saturating_sub(1);
            }
            state.scroll_selected = true;
        }
        if enter && let Some(choice) = choices.get(state.selected) {
            action = Some(choice.action.clone());
        }
    }
    if let Some(action) = action.take() {
        apply_palette_action(app, &action, screen.width());
        return;
    }

    let mut close = false;
    egui::Area::new(Id::unique("command-palette-area"))
        .fade_in(false)
        .order(Order::Foreground)
        .fixed_pos(screen.min)
        .default_size(screen.size())
        .constrain(false)
        .interactable(true)
        .show(ctx, |ui| {
            ui.multiply_opacity(barehand_ui::motion::appear(
                ctx,
                Id::unique(("overlay-enter", "command-palette-area")),
            ));
            ui.set_min_size(screen.size());
            ui.set_clip_rect(screen);
            let painter = ui.painter().clone();
            let backdrop = sheet_backdrop(ui, screen, "command-palette");
            let pop = SheetPop::begin(ui, "command-palette-area");
            paint_panel_shadow(&painter, panel, 14.0, app.dark, palette.raised);
            painter.rect_stroke(panel, 14.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
            let _ = ui.interact(panel, Id::unique("command-palette-panel"), Sense::click());
            let title = line(
                ctx,
                t(language, "Go anywhere", "快速跳转"),
                FontId::new(12.0, fonts::named(fonts::SEMIBOLD)),
                palette.muted,
            );
            painter.galley(Pos2::new(panel.left() + 18.0, title_top), title, Color32::PLACEHOLDER);

            if state.focus {
                ctx.memory_mut(|memory| memory.request_focus(input_id));
            }
            let focus_before = state.focus || ctx.memory(|memory| memory.has_focus(input_id));
            painter.rect_filled(input_rect, 10.0, if focus_before { palette.bg } else { palette.fill });
            let edit = egui::TextEdit::singleline(&mut state.query)
                .id(input_id)
                .frame(egui::Frame::NONE.inner_margin(egui::Margin {
                    left: 14,
                    right: 14,
                    top: 12,
                    bottom: 12,
                }))
                .font(FontId::new(15.0, fonts::regular()))
                .text_color(palette.ink)
                .hint_text(
                    egui::RichText::new(t(
                        language,
                        "Search sessions, projects and actions\u{2026}",
                        "搜索对话、项目和操作\u{2026}",
                    ))
                    .color(palette.faint),
                )
                .desired_width(f32::INFINITY);
            let _ = ui.put(input_rect, edit);
            if ctx.memory(|memory| memory.has_focus(input_id)) {
                state.focus = false;
            } else if state.focus {
                ctx.memory_mut(|memory| memory.request_focus(input_id));
            }
            if ctx.memory(|memory| memory.has_focus(input_id)) {
                painter.rect_stroke(input_rect, 10.0, Stroke::new(1.0, palette.muted), StrokeKind::Inside);
                painter.rect_stroke(
                    input_rect.expand(3.0),
                    13.0,
                    Stroke::new(3.0, with_alpha(palette.faint, 0.24)),
                    StrokeKind::Inside,
                );
            }

            if state.query != state.last_query {
                state.last_query = state.query.clone();
                state.selected = 0;
                state.scroll_selected = true;
                app.palette_search
                    .update(ctx, &app.store, &state.query, &app.cfg.projects);
                choices = palette_choices(app, &state);
            }
            if choices.is_empty() {
                state.selected = 0;
            } else if state.selected >= choices.len() {
                state.selected = choices.len() - 1;
            }
            let pointer = ctx.pointer_interact_pos();
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(results_rect)
                    .layout(Layout::top_down(Align::Min)),
                |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("command-palette-results")
                        .max_height(results_rect.height())
                        .auto_shrink([false, false])
                        .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
                        .show(ui, |ui| {
                            let row_painter = ui.painter().clone();
                            let row_width = ui.available_width();
                            let mut current_group = "";
                            for (choice_index, choice) in choices.iter().enumerate() {
                                if choice.group != current_group {
                                    current_group = choice.group;
                                    let (rect, _) = ui.allocate_exact_size(Vec2::new(row_width, 28.0), Sense::hover());
                                    let heading = line(
                                        ctx,
                                        choice.group,
                                        FontId::new(11.5, fonts::named(fonts::SEMIBOLD)),
                                        palette.faint,
                                    );
                                    widgets::paint_galley_midline_centered(
                                        &row_painter,
                                        rect.left() + 4.0,
                                        rect.center().y,
                                        heading,
                                    );
                                }
                                let height = if choice.line.is_some() { 56.0 } else { 40.0 };
                                let (rect, response) =
                                    ui.allocate_exact_size(Vec2::new(row_width, height), Sense::click());
                                if response.hovered() && pointer != state.last_pointer {
                                    state.selected = choice_index;
                                }
                                let selected = state.selected == choice_index;
                                if selected && state.scroll_selected {
                                    ui.scroll_to_rect(rect, Some(Align::Center));
                                }
                                if ui.is_rect_visible(rect) {
                                    widgets::paint_row(ui, rect, &response, selected, palette);
                                    paint_choice(
                                        &row_painter.with_clip_rect(rect.intersect(ui.clip_rect())),
                                        ctx,
                                        palette,
                                        rect,
                                        choice,
                                        selected,
                                    );
                                }
                                if response.clicked() {
                                    action = Some(choice.action.clone());
                                }
                            }
                        });
                },
            );
            state.last_pointer = pointer;
            state.scroll_selected = false;

            let status = if let Some(error) = &app.palette_search.error {
                format!("{}: {error}", t(language, "Search could not start", "无法启动搜索"))
            } else if app.palette_search.pending() {
                t(language, "Searching conversation history…", "正在搜索对话历史…").to_owned()
            } else if choices.is_empty() {
                t(language, "No matches", "没有匹配项").to_owned()
            } else {
                t(
                    language,
                    "\u{2191}\u{2193} to choose \u{b7} Enter to open \u{b7} Esc to close",
                    "\u{2191}\u{2193} 选择 \u{b7} Enter 打开 \u{b7} Esc 关闭",
                )
                .to_owned()
            };
            let status_rect = Rect::from_min_max(
                Pos2::new(panel.left() + 18.0, status_top),
                Pos2::new(panel.right() - 18.0, status_top + status_line),
            );
            let status = widgets::truncated_line(
                ctx,
                &status,
                FontId::new(12.0, fonts::regular()),
                palette.faint,
                status_rect.width(),
            );
            widgets::paint_galley_midline_centered(
                &painter.with_clip_rect(status_rect),
                status_rect.left(),
                status_rect.center().y,
                status,
            );

            if !suppress
                && backdrop.clicked()
                && !ctx
                    .pointer_interact_pos()
                    .is_some_and(|position| panel.contains(position))
            {
                close = true;
            }
            pop.dialog(ui, panel.center());
        });

    if let Some(action) = action {
        apply_palette_action(app, &action, screen.width());
    } else if close {
        app.command_palette = None;
    } else {
        app.command_palette = Some(state);
    }
}

fn paint_choice(painter: &egui::Painter, ctx: &Context, palette: Palette, rect: Rect, choice: &Choice, selected: bool) {
    let left = rect.left() + 10.0;
    let right = rect.right() - 10.0;
    let label_font = FontId::new(13.5, fonts::regular());
    let detail_font = FontId::new(12.0, fonts::regular());
    let kbd_font = FontId::new(10.5, fonts::regular());
    let kbd = choice.hint.as_deref().unwrap_or(if selected { "Enter" } else { "" });
    let kbd_galley = if kbd.is_empty() {
        None
    } else {
        Some(line(ctx, kbd, kbd_font, palette.muted))
    };
    let kbd_width = if choice.hint.is_some() {
        kbd_galley.as_ref().map(|g| g.size().x).unwrap_or(0.0)
    } else {
        34.0
    };
    let kbd_left = right - kbd_width;
    let detail_max = ((kbd_left - 10.0 - left) * 0.48).max(0.0);
    let detail_galley = (!choice.detail.is_empty())
        .then(|| widgets::truncated_line(ctx, &choice.detail, detail_font, palette.muted, detail_max));
    let detail_width = detail_galley.as_ref().map(|g| g.size().x).unwrap_or(0.0);
    let detail_left = kbd_left - 10.0 - detail_width;
    let label_max = (detail_left - 8.0 - left).max(0.0);
    let label_galley = widgets::truncated_line(ctx, &choice.label, label_font, palette.ink, label_max);
    let axis = if choice.line.is_some() {
        rect.top() + 17.0
    } else {
        rect.center().y
    };
    widgets::paint_galley_midline_centered(painter, left, axis, label_galley);
    if let Some(galley) = detail_galley {
        widgets::paint_galley_midline_centered(painter, detail_left, axis, galley);
    }
    if let Some(galley) = kbd_galley {
        widgets::paint_galley_midline_centered(painter, right - galley.size().x, axis, galley);
    }
    if let Some(line_text) = &choice.line {
        let galley = widgets::truncated_line(
            ctx,
            line_text,
            FontId::new(12.0, fonts::regular()),
            palette.muted,
            (right - left).max(0.0),
        );
        widgets::paint_galley_midline_centered(painter, left, rect.top() + 39.0, galley);
    }
}

fn palette_choices(app: &App, state: &PaletteState) -> Vec<Choice> {
    let language = app.cfg.language;
    let query = state.query.trim().to_lowercase();
    let hits: HashMap<&str, &str> = app
        .palette_search
        .result
        .as_ref()
        .into_iter()
        .flat_map(|result| &result.hits)
        .map(|hit| (hit.session_id.as_str(), hit.line.as_str()))
        .collect();
    let mut choices = Vec::new();

    let catalogue = if query.is_empty() {
        &app.sessions[..]
    } else {
        app.palette_search
            .result
            .as_ref()
            .map_or(&app.sessions[..], |result| &result.sessions)
    };
    let mut sessions: Vec<&SessionMeta> = catalogue.iter().collect();
    sessions.sort_by(|a, b| b.updated.total_cmp(&a.updated));
    let mut session_choices = Vec::new();
    for session in &sessions {
        let title = if session.title.trim().is_empty() {
            t(language, "(no title)", "（无标题）")
        } else {
            session.title.as_str()
        };
        let line = hits.get(session.id.as_str()).map(|line| (*line).to_owned());
        if !query.is_empty() && !title.to_lowercase().contains(&query) && line.is_none() {
            continue;
        }
        let mut detail = session
            .project
            .clone()
            .or_else(|| {
                app.cfg
                    .projects
                    .iter()
                    .find(|project| project.path == session.cwd)
                    .map(|project| project.name.clone())
            })
            .unwrap_or_else(|| t(language, "No project", "无项目").to_owned());
        if session.archived {
            detail.push_str(match language {
                barehand_core::config::Language::Chinese => " \u{b7} 已归档",
                barehand_core::config::Language::English => " \u{b7} archived",
            });
        }
        session_choices.push(Choice {
            group: t(language, "Sessions", "对话"),
            label: title.to_owned(),
            detail,
            line,
            hint: None,
            action: if session.archived {
                PaletteAction::OpenArchived(session.id.clone())
            } else {
                PaletteAction::OpenSession(session.id.clone())
            },
        });
        if session_choices.len() >= 40 {
            break;
        }
    }
    choices.extend(session_choices);

    let mut projects = Vec::new();
    for project in app
        .palette_search
        .result
        .as_ref()
        .into_iter()
        .flat_map(|result| &result.projects)
    {
        if !query.is_empty()
            && !project.name.to_lowercase().contains(&query)
            && !project.path.to_lowercase().contains(&query)
        {
            continue;
        }
        projects.push(Choice {
            group: t(language, "Projects", "项目"),
            label: project.name.clone(),
            detail: project.path.clone(),
            line: None,
            hint: None,
            action: PaletteAction::NewInProject(project.name.clone()),
        });
        if projects.len() >= 20 {
            break;
        }
    }
    choices.extend(projects);

    let mut actions = Vec::new();
    let bindings = KeyBindings::from_config(&app.cfg.shortcuts);
    let new_hint = bindings.chord(ShortcutAction::New).label();
    let settings_hint = bindings.chord(ShortcutAction::Settings).label();
    let sidebar_hint = bindings.chord(ShortcutAction::Sidebar).label();
    let mut push_action = |label: &str, detail: &str, hint: Option<&str>, action| {
        if query.is_empty() || label.to_lowercase().contains(&query) || detail.to_lowercase().contains(&query) {
            actions.push(Choice {
                group: t(language, "Actions", "操作"),
                label: label.to_owned(),
                detail: detail.to_owned(),
                line: None,
                hint: hint.map(str::to_owned),
                action,
            });
        }
    };
    push_action(
        t(language, "Filter sessions", "筛选对话"),
        t(language, "Search in the sidebar", "在侧栏中搜索"),
        None,
        PaletteAction::FilterSessions,
    );
    push_action(
        t(language, "New Conversation", "新对话"),
        t(language, "Start without a project", "不选择项目直接开始"),
        Some(new_hint.as_str()),
        PaletteAction::NewConversation,
    );
    push_action(
        t(language, "Settings", "设置"),
        t(language, "Models, appearance and connections", "模型、外观与连接"),
        Some(settings_hint.as_str()),
        PaletteAction::Settings,
    );
    push_action(
        t(language, "Activity", "活动"),
        t(language, "Running and unread conversations", "运行中与未读的对话"),
        None,
        PaletteAction::Activity,
    );
    push_action(
        t(language, "Workspace", "工作区"),
        t(language, "The working folder and editor", "工作文件夹与编辑器"),
        None,
        PaletteAction::Workspace,
    );
    push_action(
        if app.cfg.window.sidebar_visible {
            t(language, "Hide sidebar", "隐藏侧栏")
        } else {
            t(language, "Show sidebar", "显示侧栏")
        },
        t(language, "Toggle the navigation", "切换导航栏"),
        Some(sidebar_hint.as_str()),
        PaletteAction::ToggleSidebar,
    );
    let archived = app
        .palette_search
        .result
        .as_ref()
        .into_iter()
        .flat_map(|result| &result.sessions)
        .filter(|session| session.archived)
        .count();
    if archived > 0 {
        let detail = match language {
            barehand_core::config::Language::Chinese => {
                format!("{archived} 个已隐藏在侧栏外")
            }
            barehand_core::config::Language::English => {
                format!("{archived} hidden from the sidebar")
            }
        };
        push_action(
            t(language, "Archived conversations", "已归档的对话"),
            &detail,
            None,
            PaletteAction::Archived,
        );
    }
    choices.extend(actions);
    choices
}

fn choices_height(choices: &[Choice]) -> f32 {
    let mut height = 0.0;
    let mut group = "";
    for choice in choices {
        if choice.group != group {
            group = choice.group;
            height += 28.0;
        }
        height += if choice.line.is_some() { 56.0 } else { 40.0 };
    }
    height
}

fn apply_palette_action(app: &mut App, action: &PaletteAction, screen_width: f32) {
    match action {
        PaletteAction::OpenSession(id) => app.open_session(id),
        PaletteAction::OpenArchived(id) => {
            if app.unarchive_session(id) {
                app.open_session(id);
            }
        }
        PaletteAction::NewInProject(name) => app.new_conversation_in_project(name),
        PaletteAction::NewConversation => app.new_conversation(),
        PaletteAction::Settings => {
            app.pending_service = Some("settings");
        }
        PaletteAction::Activity => app.open_activity(),
        PaletteAction::Workspace => app.open_workspace(),
        PaletteAction::ToggleSidebar => {
            if screen_width <= 760.0 {
                app.nav_open = !app.nav_open;
            } else {
                app.cfg.window.sidebar_visible = !app.cfg.window.sidebar_visible;
                app.save_config();
            }
        }
        PaletteAction::Archived => app.open_archived(),
        PaletteAction::FilterSessions => {
            if screen_width <= 760.0 {
                app.nav_open = true;
            } else {
                app.cfg.window.sidebar_visible = true;
                app.save_config();
            }
            app.open_sidebar_filter();
        }
    }
}

pub(super) fn paint_panel_shadow(painter: &egui::Painter, panel: Rect, radius: f32, dark: bool, fill: Color32) {
    widgets::elevated_panel(painter, panel, radius, dark, fill);
}

/// A sheet's entrance: it scales in from 96% on the same clock and id as its fade, so the two
/// never disagree. Begin after the backdrop is painted and finish once the sheet is complete.
struct SheetPop {
    entrance: barehand_ui::motion::Entrance,
    layer: egui::LayerId,
    mark: usize,
}

impl SheetPop {
    fn begin(ui: &egui::Ui, name: &str) -> Self {
        Self {
            entrance: barehand_ui::motion::Entrance::swift(Id::unique(("overlay-enter", name))),
            layer: ui.layer_id(),
            mark: barehand_ui::motion::mark(ui.ctx(), ui.layer_id()),
        }
    }

    /// A sheet comes forward about its own centre.
    fn dialog(self, ui: &egui::Ui, center: Pos2) {
        self.entrance.dialog(ui.ctx(), self.layer, self.mark, center);
    }

    /// A menu grows out of the control that opened it.
    fn pop(self, ui: &egui::Ui, anchor: Pos2) {
        self.entrance.pop(ui.ctx(), self.layer, self.mark, anchor);
    }
}

/// Dim the page behind one sheet and return the click target that closes it.
///
/// Every sheet dims by the same amount over the same area; only the interaction id differs, so the
/// fill and the id suffix live here instead of being repeated in each `draw_*` function.
fn sheet_backdrop(ui: &Ui, screen: Rect, name: &str) -> egui::Response {
    ui.painter()
        .rect_filled(screen, 0.0, Color32::from_rgba_unmultiplied(10, 10, 14, 102));
    ui.interact(screen, Id::unique(("backdrop", name)), Sense::click())
}

fn session_menu_entries(
    id: &str,
    pinned: bool,
    cwd: &str,
    busy: bool,
    unread: bool,
    current: bool,
    language: Language,
) -> Vec<MenuEntry> {
    let mut entries = vec![
        MenuEntry::Item {
            label: t(language, "Rename", "重命名").into(),
            action: Some(MenuAction::Rename(id.to_owned())),
            danger: false,
            disabled: false,
        },
        MenuEntry::Item {
            label: if pinned {
                t(language, "Unpin", "取消置顶").into()
            } else {
                t(language, "Pin to the top", "置顶").into()
            },
            action: Some(MenuAction::Pin(id.to_owned(), !pinned)),
            danger: false,
            disabled: false,
        },
    ];
    if !busy && !unread {
        entries.push(MenuEntry::Item {
            label: t(language, "Mark as unread", "标为未读").into(),
            action: Some(MenuAction::MarkUnread(id.to_owned())),
            danger: false,
            disabled: false,
        });
    }
    entries.push(MenuEntry::Item {
            label: t(language, "Archive", "归档").into(),
            action: Some(MenuAction::Archive(id.to_owned())),
            danger: false,
            disabled: false,
        });
    if current {
        entries.push(MenuEntry::Item {
            label: t(language, "Undo those changes", "撤销这些改动").into(),
            action: Some(MenuAction::UndoChanges),
            danger: false,
            disabled: busy,
        });
        entries.push(MenuEntry::Item {
            label: t(language, "Go back to an earlier message", "回到较早的消息").into(),
            action: Some(MenuAction::Rewind),
            danger: false,
            disabled: busy,
        });
    }
    entries.push(MenuEntry::Item {
        label: t(language, "Look inside the model's context", "查看模型的上下文").into(),
        action: Some(MenuAction::Context(id.to_owned())),
        danger: false,
        disabled: false,
    });
    if current {
        entries.push(MenuEntry::Item {
            label: t(language, "Copy the last reply", "复制上一条回复").into(),
            action: Some(MenuAction::CopyLastReply),
            danger: false,
            disabled: false,
        });
    }
    entries.push(MenuEntry::Item {
        label: t(language, "Copy working directory", "复制工作目录").into(),
        action: Some(MenuAction::CopyWorkingDirectory(cwd.to_owned())),
        danger: false,
        disabled: false,
    });
    entries.push(MenuEntry::Item {
        label: t(language, "Export as Markdown…", "导出为 Markdown…").into(),
        action: Some(MenuAction::ExportMarkdown(id.to_owned())),
        danger: false,
        disabled: false,
    });
    entries.push(MenuEntry::Item {
        label: t(language, "Export as HTML…", "导出为 HTML…").into(),
        action: Some(MenuAction::ExportHtml(id.to_owned())),
        danger: false,
        disabled: false,
    });
    entries.push(MenuEntry::Separator);
    entries.push(MenuEntry::Item {
        label: t(language, "Delete", "删除").into(),
        action: Some(MenuAction::Delete(id.to_owned())),
        danger: true,
        disabled: busy,
    });
    entries
}

fn draw_menu(app: &mut App, ctx: &Context, screen: Rect) {
    let suppress = app.overlay_suppress;
    if suppress {
        app.release_text_focus(ctx);
    }
    if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, egui::Key::Escape)) {
        app.menu = None;
        return;
    }
    let palette = app.palette;
    let Some(menu) = app.menu.take() else {
        return;
    };
    let entries: Vec<MenuEntry> = match &menu.kind {
        MenuKind::Session { id, pinned, cwd, busy, unread } => {
            let current = app.view_session.as_deref() == Some(id.as_str());
            session_menu_entries(id, *pinned, cwd, *busy, *unread, current, app.cfg.language)
        }
        MenuKind::Project { name, path } => {
            let exists = app.project_available(path);
            let mut entries = vec![
                MenuEntry::Item {
                    label: t(app.cfg.language, "New Conversation Here", "在此新建对话").into(),
                    action: Some(MenuAction::NewInProject(name.clone())),
                    danger: false,
                    disabled: !exists,
                },
                MenuEntry::Item {
                    label: t(app.cfg.language, "Copy its path", "复制项目路径").into(),
                    action: Some(MenuAction::Copy(
                        path.clone(),
                        t(app.cfg.language, "project path copied", "项目路径已复制"),
                    )),
                    danger: false,
                    disabled: false,
                },
            ];
            read_archive(app, ctx, Some((name, path)));
            let archived = app.archive_rows.value.as_deref().map_or(0, Vec::len);
            if archived > 0 {
                entries.push(MenuEntry::Item {
                    label: match app.cfg.language {
                        Language::Chinese => format!("已归档对话（{archived}）…"),
                        Language::English => {
                            format!("Archived sessions ({archived})\u{2026}")
                        }
                    },
                    action: Some(MenuAction::ArchivedProject(name.clone(), path.clone())),
                    danger: false,
                    disabled: false,
                });
            }
            entries.push(MenuEntry::Separator);
            entries.push(MenuEntry::Item {
                label: t(app.cfg.language, "Remove from the sidebar", "从侧栏移除").into(),
                action: Some(MenuAction::RemoveProject(path.clone())),
                danger: false,
                disabled: false,
            });
            entries
        }
    };
    let width = 260.0;
    let height = 10.0
        + entries
            .iter()
            .map(|entry| match entry {
                MenuEntry::Separator => 9.0,
                MenuEntry::Item { .. } => 30.0,
            })
            .sum::<f32>();
    let mut left = (menu.anchor.x - width).clamp(8.0, (screen.right() - width - 8.0).max(8.0));
    let mut top = menu.anchor.y;
    if top + height > screen.bottom() - 8.0 {
        top = (menu.anchor.y - height - 12.0).max(8.0);
    }
    left = left.max(8.0);
    let panel = Rect::from_min_size(Pos2::new(left, top), Vec2::new(width, height));
    let mut close = false;
    let mut action: Option<MenuAction> = None;
    egui::Area::new(Id::unique("menu-area"))
        .fade_in(false)
        .order(Order::Foreground)
        .fixed_pos(screen.min)
        .default_size(screen.size())
        .constrain(false)
        .interactable(true)
        .show(ctx, |ui| {
            ui.multiply_opacity(barehand_ui::motion::appear(
                ctx,
                Id::unique(("overlay-enter", "menu-area")),
            ));
            ui.set_min_size(screen.size());
            ui.set_clip_rect(screen);
            let painter = ui.painter().clone();
            let backdrop = ui.interact(screen, Id::unique("menu-backdrop"), Sense::click());
            let pop = SheetPop::begin(ui, "menu-area");
            painter.add(barehand_ui::theme::popup_shadow(app.dark).as_shape(panel, 10.0));
            painter.rect_filled(panel, 10.0, palette.raised);
            painter.rect_stroke(panel, 10.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
            let _ = ui.interact(panel, Id::unique("menu-panel"), Sense::click());
            let mut y = panel.top() + 5.0;
            let icons = menu_entry_icons(&entries);
            for (index, (entry, icon)) in entries.iter().zip(icons).enumerate() {
                match entry {
                    MenuEntry::Separator => {
                        painter.rect_filled(
                            Rect::from_min_size(Pos2::new(panel.left() + 10.0, y + 4.0), Vec2::new(width - 20.0, 1.0)),
                            0.0,
                            palette.hair,
                        );
                        y += 9.0;
                    }
                    MenuEntry::Item {
                        label,
                        action: item_action,
                        danger,
                        disabled,
                    } => {
                        let rect = Rect::from_min_size(Pos2::new(panel.left() + 5.0, y), Vec2::new(width - 10.0, 30.0));
                        let response = ui.interact(rect, Id::unique(("menu-item", index)), Sense::click());
                        let emphasis = barehand_ui::motion::row_hover(
                            ctx,
                            response.id.with("hover"),
                            response.hovered() && !*disabled,
                        );
                        if emphasis > 0.0 {
                            painter.rect_filled(rect, 7.0, palette.hover.gamma_multiply(emphasis));
                        }
                        let color = if *disabled {
                            with_alpha(palette.ink, 0.35)
                        } else if *danger {
                            palette.red
                        } else {
                            palette.ink
                        };
                        if let Some(icon) = icon {
                            app.icons.paint_optical(
                                ctx,
                                &painter,
                                icon,
                                Rect::from_center_size(
                                    Pos2::new(rect.left() + 18.0, rect.center().y),
                                    Vec2::splat(15.0),
                                ),
                                if *disabled {
                                    with_alpha(palette.muted, 0.45)
                                } else {
                                    palette.muted
                                },
                            );
                        }
                        let galley = line(ctx, label, FontId::new(13.0, fonts::regular()), color);
                        painter.galley(
                            widgets::midline_centered_top(&galley, rect.left() + 36.0, rect.center().y),
                            galley,
                            Color32::PLACEHOLDER,
                        );
                        if response.clicked() && !*disabled {
                            action = item_action.clone();
                        }
                        y += 30.0;
                    }
                }
            }
            if !suppress
                && backdrop.clicked()
                && !ctx
                    .pointer_interact_pos()
                    .is_some_and(|position| panel.contains(position))
            {
                close = true;
            }
            pop.pop(ui, menu.anchor);
        });
    if let Some(action) = action {
        handle_menu_action(app, ctx, action);
        app.menu = None;
    } else if close {
        app.menu = None;
    } else {
        app.menu = Some(menu);
    }
}

fn handle_menu_action(app: &mut App, ctx: &Context, action: MenuAction) {
    match action {
        MenuAction::Rename(id) => app.open_rename_dialog(&id),
        MenuAction::Pin(id, pinned) => app.pin_session(&id, pinned),
        MenuAction::MarkUnread(id) => app.mark_session_unread(&id),
        MenuAction::Archive(id) => app.archive_session(&id),
        MenuAction::Delete(id) => app.open_delete_dialog(&id),
        MenuAction::Copy(text, message) => {
            ctx.copy_text(text);
            app.notify(message, 4.0, None);
        }
        MenuAction::CopyWorkingDirectory(path) => {
            ctx.copy_text(path);
            app.notify(
                t(app.cfg.language, "working directory copied", "工作目录已复制"),
                4.0,
                None,
            );
        }
        MenuAction::ExportMarkdown(id) => app.export_session(ctx, &id, crate::export::Format::Markdown),
        MenuAction::ExportHtml(id) => app.export_session(ctx, &id, crate::export::Format::Html),
        MenuAction::Context(id) => app.show_context_view(&id),
        MenuAction::UndoChanges => {
            if let Some(id) = app.view_session.clone() {
                if app.workers.contains_key(&id) {
                    app.notice_l("This waits until the model is done.", "这会等到模型完成后再发送。");
                } else {
                    app.workbench.show_changes_undo();
                }
            }
        }
        MenuAction::Rewind => app.open_rewind_latest(ctx),
        MenuAction::CopyLastReply => app.copy_last_reply(ctx),
        MenuAction::NewInProject(name) => app.new_conversation_in_project(&name),
        MenuAction::RemoveProject(path) => app.remove_project(&path),
        MenuAction::ArchivedProject(name, path) => app.open_archived_project(&name, &path),
    }
}

// These sheets measure at the same width used by the scroll body. A permanent, slim
// gutter prevents wrapping from changing when a scrollbar first appears.
const SHEET_GUTTER: f32 = 12.0;

pub(super) struct SheetLayout {
    pub panel: Rect,
    pub body: Rect,
    pub buttons: Vec<Rect>,
    pub text_width: f32,
}

impl SheetLayout {
    pub fn width(screen: Rect, preferred: f32) -> f32 {
        (screen.width() - 32.0).max(0.0).min(preferred)
    }

    pub fn text_width(screen: Rect, preferred: f32) -> f32 {
        (Self::width(screen, preferred) - 40.0 - SHEET_GUTTER).max(1.0)
    }

    pub fn new(ctx: &Context, screen: Rect, preferred: f32, content_height: f32, labels: &[&str]) -> Self {
        let width = Self::width(screen, preferred);
        let inner_width = (width - 40.0).max(0.0);
        let widths: Vec<_> = labels
            .iter()
            .map(|label| {
                line(
                    ctx,
                    label,
                    FontId::new(13.0, fonts::named(fonts::SEMIBOLD)),
                    Color32::WHITE,
                )
                .size()
                .x + 24.0
            })
            .collect();
        let wanted_width = widths.iter().sum::<f32>() + 8.0 * labels.len().saturating_sub(1) as f32;
        let stacked = wanted_width > inner_width;
        let footer_height = if labels.is_empty() {
            0.0
        } else if stacked {
            labels.len() as f32 * 42.0 - 8.0
        } else {
            34.0
        }
        .max(0.0);
        let height = (40.0 + content_height + 16.0 + footer_height).min((screen.height() - 32.0).max(0.0));
        let panel = Rect::from_center_size(screen.center(), Vec2::new(width, height));
        let footer = Rect::from_min_max(
            Pos2::new(
                panel.left() + 20.0,
                (panel.bottom() - 20.0 - footer_height).max(panel.top()),
            ),
            Pos2::new(
                (panel.right() - 20.0).max(panel.left() + 20.0),
                (panel.bottom() - 20.0).max(panel.top()),
            ),
        );
        let buttons = if stacked {
            widths
                .iter()
                .enumerate()
                .map(|(index, _)| {
                    Rect::from_min_size(
                        footer.min + Vec2::new(0.0, index as f32 * 42.0),
                        Vec2::new(inner_width, 34.0),
                    )
                })
                .collect()
        } else {
            let row = Rect::from_min_size(
                Pos2::new(footer.right() - wanted_width, footer.top()),
                Vec2::new(wanted_width, 34.0),
            );
            widgets::fitted_columns(row, &widths, 8.0)
        };
        let body_top = panel.top() + 20.0;
        let body = Rect::from_min_max(
            Pos2::new(panel.left() + 20.0, body_top),
            Pos2::new(panel.right() - 20.0, (footer.top() - 16.0).max(body_top)),
        );
        Self {
            panel,
            body,
            buttons,
            text_width: (inner_width - SHEET_GUTTER).max(1.0),
        }
    }
}

pub(super) fn sheet_content<R>(
    ui: &mut Ui,
    rect: Rect,
    id: Id,
    height: f32,
    draw: impl FnOnce(&mut Ui, Pos2) -> R,
) -> R {
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(Layout::top_down(Align::Min)),
        |ui| {
            ui.set_clip_rect(rect.intersect(ui.clip_rect()));
            let scroll = &mut ui.spacing_mut().scroll;
            scroll.floating = true;
            scroll.floating_allocated_width = 0.0;
            scroll.bar_width = 6.0;
            scroll.bar_inner_margin = 3.0;
            scroll.bar_outer_margin = 3.0;
            egui::ScrollArea::vertical()
                .id_salt(id)
                .max_height(rect.height())
                .min_scrolled_height(0.0)
                .auto_shrink([false, false])
                .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
                .show(ui, |ui| {
                    let (content, _) = ui.allocate_exact_size(
                        Vec2::new((rect.width() - SHEET_GUTTER).max(0.0), height),
                        Sense::hover(),
                    );
                    draw(ui, content.min)
                })
                .inner
        },
    )
    .inner
}

fn draw_rename(app: &mut App, ctx: &Context, screen: Rect) {
    if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, egui::Key::Escape)) {
        app.rename_dialog = None;
        return;
    }
    let palette = app.palette;
    let Some(mut state) = app.rename_dialog.take() else {
        return;
    };
    let suppress = app.overlay_suppress;
    let input_id = Id::unique(("rename-input", state.session_id.as_str()));
    let width = SheetLayout::text_width(screen, 480.0);
    let title = layout_text(
        ctx,
        "Rename",
        FontId::new(15.5, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
        width,
        Some(15.5 * 1.4),
    );
    let body = layout_text(
        ctx,
        "A title for this session.",
        FontId::new(13.0, fonts::regular()),
        palette.muted,
        width,
        Some(13.0 * 1.55),
    );
    let content_height = title.size().y + 6.0 + body.size().y + 8.0 + 40.0;
    let layout = SheetLayout::new(ctx, screen, 480.0, content_height, &["Cancel", "Rename"]);
    let panel = layout.panel;
    let cancel_rect = layout.buttons[0];
    let rename_rect = layout.buttons[1];
    let input_active = state.focus || ctx.memory(|memory| memory.has_focus(input_id));
    let enter = input_active && ctx.input_mut(|input| input.consume_key(Modifiers::NONE, egui::Key::Enter));
    let mut confirm = enter;
    let mut close = false;
    egui::Area::new(Id::unique("rename-area"))
        .fade_in(false)
        .order(Order::Foreground)
        .fixed_pos(screen.min)
        .default_size(screen.size())
        .constrain(false)
        .interactable(true)
        .show(ctx, |ui| {
            ui.multiply_opacity(barehand_ui::motion::appear(
                ctx,
                Id::unique(("overlay-enter", "rename-area")),
            ));
            ui.set_min_size(screen.size());
            ui.set_clip_rect(screen);
            let painter = ui.painter().clone();
            let backdrop = sheet_backdrop(ui, screen, "rename");
            let pop = SheetPop::begin(ui, "rename-area");
            paint_panel_shadow(&painter, panel, 14.0, app.dark, palette.raised);
            painter.rect_stroke(panel, 14.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
            let _ = ui.interact(panel, Id::unique("rename-panel"), Sense::click());
            sheet_content(ui, layout.body, input_id.with("body"), content_height, |ui, origin| {
                ui.painter().galley(origin, title.clone(), Color32::PLACEHOLDER);
                let body_top = origin.y + title.size().y + 6.0;
                ui.painter()
                    .galley(Pos2::new(origin.x, body_top), body.clone(), Color32::PLACEHOLDER);
                let input_rect = Rect::from_min_size(
                    Pos2::new(origin.x, body_top + body.size().y + 8.0),
                    Vec2::new(layout.text_width, 40.0),
                );
                if state.focus {
                    ctx.memory_mut(|memory| memory.request_focus(input_id));
                }
                let response = ui.put(
                    input_rect,
                    egui::TextEdit::singleline(&mut state.title)
                        .id(input_id)
                        .font(FontId::new(13.5, fonts::regular()))
                        .text_color(palette.ink)
                        .desired_width(f32::INFINITY),
                );
                if state.focus && response.has_focus() {
                    response.scroll_to_me(Some(Align::Center));
                    state.focus = false;
                }
            });
            if dialog_button(ui, &painter, ctx, cancel_rect, "Cancel", false, false, palette) {
                close = true;
            }
            if dialog_button(ui, &painter, ctx, rename_rect, "Rename", true, false, palette) {
                confirm = true;
            }
            if !suppress
                && backdrop.clicked()
                && !ctx
                    .pointer_interact_pos()
                    .is_some_and(|position| panel.contains(position))
            {
                close = true;
            }
            pop.dialog(ui, panel.center());
        });
    if confirm {
        let title = state.title.trim().to_owned();
        if title.is_empty() {
            app.notice_l("A title is required.", "标题不能为空。");
            app.rename_dialog = Some(state);
        } else {
            app.rename_session(&state.session_id, &title);
            app.rename_dialog = None;
        }
    } else if close {
        app.rename_dialog = None;
    } else {
        app.rename_dialog = Some(state);
    }
}

/// The branch chip's standalone create-branch sheet. It deliberately shares Rename's sheet
/// geometry, title/body/input rhythm and footer buttons so the two small text prompts read as one
/// component, just with a different verb and destination.
fn draw_new_branch(app: &mut App, ctx: &Context, screen: Rect) {
    if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, egui::Key::Escape)) {
        app.branch_chip.new_branch_open = false;
        app.branch_chip.new_branch_focus = false;
        return;
    }
    if !app.branch_chip.new_branch_open {
        return;
    }
    let language = app.cfg.language;
    let busy = app.file_operation_busy();
    let cancel_label = if busy {
        t(language, "Hide", "隐藏")
    } else {
        t(language, "Cancel", "取消")
    };
    let create_label = if busy {
        t(language, "Creating…", "正在创建…")
    } else {
        t(language, "Create branch", "创建分支")
    };
    let palette = app.palette;
    let suppress = app.overlay_suppress;
    let input_id = Id::unique("new-branch-input");
    let width = SheetLayout::text_width(screen, 480.0);
    let title = layout_text(
        ctx,
        t(language, "New branch", "新建分支"),
        FontId::new(15.5, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
        width,
        Some(15.5 * 1.4),
    );
    let body = layout_text(
        ctx,
        t(language, "Give a name to the new branch.", "请输入新分支的名称。"),
        FontId::new(13.0, fonts::regular()),
        palette.muted,
        width,
        Some(13.0 * 1.55),
    );
    let content_height = title.size().y + 6.0 + body.size().y + 8.0 + 40.0;
    let layout = SheetLayout::new(ctx, screen, 480.0, content_height, &[cancel_label, create_label]);
    let panel = layout.panel;
    let cancel_rect = layout.buttons[0];
    let create_rect = layout.buttons[1];
    let mut name = std::mem::take(&mut app.branch_chip.new_branch);
    let mut focus = app.branch_chip.new_branch_focus;
    let input_active = focus || ctx.memory(|memory| memory.has_focus(input_id));
    let enter = input_active && ctx.input_mut(|input| input.consume_key(Modifiers::NONE, egui::Key::Enter));
    let mut confirm = enter;
    let mut close = false;
    egui::Area::new(Id::unique("new-branch-area"))
        .fade_in(false)
        .order(Order::Foreground)
        .fixed_pos(screen.min)
        .default_size(screen.size())
        .constrain(false)
        .interactable(true)
        .show(ctx, |ui| {
            ui.multiply_opacity(barehand_ui::motion::appear(
                ctx,
                Id::unique(("overlay-enter", "new-branch-area")),
            ));
            ui.set_min_size(screen.size());
            ui.set_clip_rect(screen);
            let painter = ui.painter().clone();
            let backdrop = sheet_backdrop(ui, screen, "new-branch");
            let pop = SheetPop::begin(ui, "new-branch-area");
            paint_panel_shadow(&painter, panel, 14.0, app.dark, palette.raised);
            painter.rect_stroke(panel, 14.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
            let _ = ui.interact(panel, Id::unique("new-branch-panel"), Sense::click());
            sheet_content(ui, layout.body, input_id.with("body"), content_height, |ui, origin| {
                ui.painter().galley(origin, title.clone(), Color32::PLACEHOLDER);
                let body_top = origin.y + title.size().y + 6.0;
                ui.painter()
                    .galley(Pos2::new(origin.x, body_top), body.clone(), Color32::PLACEHOLDER);
                let input_rect = Rect::from_min_size(
                    Pos2::new(origin.x, body_top + body.size().y + 8.0),
                    Vec2::new(layout.text_width, 40.0),
                );
                if focus {
                    ctx.memory_mut(|memory| memory.request_focus(input_id));
                }
                let response = ui.put(
                    input_rect,
                    egui::TextEdit::singleline(&mut name)
                        .id(input_id)
                        .interactive(!busy)
                        .hint_text(t(language, "branch-name", "分支名称"))
                        .font(FontId::new(13.5, fonts::regular()))
                        .text_color(palette.ink)
                        .desired_width(f32::INFINITY),
                );
                if focus && response.has_focus() {
                    response.scroll_to_me(Some(Align::Center));
                    focus = false;
                }
            });
            if dialog_button(ui, &painter, ctx, cancel_rect, cancel_label, false, false, palette) {
                close = true;
            }
            if dialog_button(ui, &painter, ctx, create_rect, create_label, true, false, palette) {
                confirm = true;
            }
            if !suppress
                && backdrop.clicked()
                && !ctx
                    .pointer_interact_pos()
                    .is_some_and(|position| panel.contains(position))
            {
                close = true;
            }
            pop.dialog(ui, panel.center());
        });
    app.branch_chip.new_branch = name;
    app.branch_chip.new_branch_focus = focus;
    if confirm && !busy {
        if let Err(error) = app.branch_chip.create_branch(ctx, language) {
            app.notify(error, 5.0, None);
        }
    } else if close {
        app.branch_chip.new_branch_open = false;
        app.branch_chip.new_branch_focus = false;
    }
}

fn draw_delete(app: &mut App, ctx: &Context, screen: Rect) {
    if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, egui::Key::Escape)) {
        app.delete_dialog = None;
        return;
    }
    let palette = app.palette;
    let Some(state) = app.delete_dialog.take() else {
        return;
    };
    let suppress = app.overlay_suppress;
    let panel_w = SheetLayout::width(screen, 480.0);
    let heading = layout_text(
        ctx,
        "Delete this session?",
        FontId::new(15.5, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
        SheetLayout::text_width(screen, 480.0),
        Some(15.5 * 1.4),
    );
    let title_line = heading.size().y;
    let title = if state.title.trim().is_empty() {
        "(no title)".to_owned()
    } else {
        state.title.clone()
    };
    let body_text = format!(
        "\u{201c}{title}\u{201d}\nIt is moved to the trash folder in Barehand's home, not erased. The files it changed stay as they are."
    );
    let body_galley = layout_text(
        ctx,
        &body_text,
        FontId::new(13.0, fonts::regular()),
        palette.muted,
        (panel_w - 40.0 - SHEET_GUTTER).max(1.0),
        Some(13.0 * 1.55),
    );
    let content_height = title_line + 6.0 + body_galley.size().y;
    let layout = SheetLayout::new(ctx, screen, 480.0, content_height, &["Cancel", "Delete"]);
    let panel = layout.panel;
    let cancel_rect = layout.buttons[0];
    let delete_rect = layout.buttons[1];
    let mut confirm = false;
    let mut close = false;
    egui::Area::new(Id::unique("delete-area"))
        .fade_in(false)
        .order(Order::Foreground)
        .fixed_pos(screen.min)
        .default_size(screen.size())
        .constrain(false)
        .interactable(true)
        .show(ctx, |ui| {
            ui.multiply_opacity(barehand_ui::motion::appear(
                ctx,
                Id::unique(("overlay-enter", "delete-area")),
            ));
            ui.set_min_size(screen.size());
            ui.set_clip_rect(screen);
            let painter = ui.painter().clone();
            let backdrop = sheet_backdrop(ui, screen, "delete");
            let pop = SheetPop::begin(ui, "delete-area");
            paint_panel_shadow(&painter, panel, 14.0, app.dark, palette.raised);
            painter.rect_stroke(panel, 14.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
            let _ = ui.interact(panel, Id::unique("delete-panel"), Sense::click());
            sheet_content(
                ui,
                layout.body,
                Id::unique(("delete-body", state.session_id.as_str())),
                content_height,
                |ui, origin| {
                    ui.painter().galley(origin, heading.clone(), Color32::PLACEHOLDER);
                    ui.painter().galley(
                        origin + Vec2::new(0.0, title_line + 6.0),
                        body_galley.clone(),
                        Color32::PLACEHOLDER,
                    );
                },
            );
            if dialog_button(ui, &painter, ctx, cancel_rect, "Cancel", false, false, palette) {
                close = true;
            }
            if dialog_button(ui, &painter, ctx, delete_rect, "Delete", false, true, palette) {
                confirm = true;
            }
            if !suppress
                && backdrop.clicked()
                && !ctx
                    .pointer_interact_pos()
                    .is_some_and(|position| panel.contains(position))
            {
                close = true;
            }
            pop.dialog(ui, panel.center());
        });
    if confirm {
        if app.delete_session(&state.session_id) {
            app.delete_dialog = None;
        } else {
            app.delete_dialog = Some(state);
        }
    } else if close {
        app.delete_dialog = None;
    } else {
        app.delete_dialog = Some(state);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn dialog_button(
    ui: &mut Ui,
    painter: &egui::Painter,
    ctx: &Context,
    rect: Rect,
    label: &str,
    primary: bool,
    danger: bool,
    palette: Palette,
) -> bool {
    dialog_button_with_id(
        ui,
        painter,
        ctx,
        rect,
        label,
        primary,
        danger,
        palette,
        ui.make_persistent_id(("dialog-button", label)),
    )
}

#[allow(clippy::too_many_arguments)]
fn dialog_button_with_id(
    ui: &mut Ui,
    painter: &egui::Painter,
    ctx: &Context,
    rect: Rect,
    label: &str,
    primary: bool,
    danger: bool,
    palette: Palette,
    id: Id,
) -> bool {
    let response = ui
        .interact(rect, id, Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, response.enabled(), label));
    let kind = if danger {
        ButtonKind::DangerPrimary
    } else if primary {
        ButtonKind::Primary
    } else {
        ButtonKind::Secondary
    };
    let family = if primary || danger {
        fonts::named(fonts::SEMIBOLD)
    } else {
        fonts::regular()
    };
    widgets::paint_button_label(ui, rect, &response, label, FontId::new(13.0, family), kind, palette);
    let _ = (painter, ctx);
    response.clicked()
}

#[derive(Debug, PartialEq, Eq)]
enum ActivityTarget {
    Session(String),
    Transcript(std::path::PathBuf),
    None,
}

struct ActivityEntry {
    id: Id,
    title: String,
    detail: String,
    live: bool,
    updated: f64,
    target: ActivityTarget,
}

enum ActivitySource<'a> {
    Session(&'a SessionMeta),
    Delegate(&'a barehand_platform::instance_cap::ActiveDelegate),
}

fn activity_sources<'a>(
    sessions: &'a [SessionMeta],
    workers: &std::collections::HashSet<&str>,
    unread: &std::collections::HashSet<String>,
    delegates: &'a [barehand_platform::instance_cap::ActiveDelegate],
) -> Vec<ActivitySource<'a>> {
    let mut sources = Vec::new();
    for session in sessions {
        let id = session.id.as_str();
        if workers.contains(id)
            || (unread.contains(id)
                && !delegates
                    .iter()
                    .any(|delegate| delegate.progress.session_id.as_deref() == Some(id)))
        {
            sources.push(ActivitySource::Session(session));
        }
    }
    for delegate in delegates {
        if !delegate
            .progress
            .session_id
            .as_deref()
            .is_some_and(|id| workers.contains(id))
        {
            sources.push(ActivitySource::Delegate(delegate));
        }
    }
    sources
}

/// Badge and panel share precisely the same source selection, including unread deduplication.
/// One session is either running or waiting for review, never both.
fn split_activity_counts(
    sources: &[ActivitySource<'_>],
    workers: &std::collections::HashSet<&str>,
) -> (usize, usize) {
    let mut running = 0usize;
    let mut review = 0usize;
    for source in sources {
        match source {
            ActivitySource::Session(session) if workers.contains(session.id.as_str()) => running += 1,
            ActivitySource::Session(_) => review += 1,
            ActivitySource::Delegate(_) => running += 1,
        }
    }
    (running, review)
}

pub(super) fn activity_counts(app: &App) -> (usize, usize) {
    let workers = app.workers.keys().map(String::as_str).collect();
    let sources = activity_sources(&app.sessions, &workers, &app.unread, &app.delegates);
    split_activity_counts(&sources, &workers)
}

fn delegate_detail(delegate: &barehand_platform::instance_cap::ActiveDelegate, now: f64) -> String {
    use barehand_platform::instance_cap::DelegatePhase;
    let progress = &delegate.progress;
    let phase = match progress.phase {
        DelegatePhase::Preparing => "Preparing".to_owned(),
        DelegatePhase::Connecting => "Connecting".to_owned(),
        DelegatePhase::Working => "Working".to_owned(),
        DelegatePhase::Thinking => "Thinking".to_owned(),
        DelegatePhase::Replying => "Replying".to_owned(),
        DelegatePhase::Tool => format!("Running: {}", progress.tool_description),
        DelegatePhase::Retrying => format!("Retry {} ({}s delay)", progress.retry, progress.retry_delay_ms / 1000),
        DelegatePhase::Finishing => "Finishing".to_owned(),
    };
    let elapsed = (now - delegate.started).max(0.0) as u64;
    let model = if progress.model.is_empty() {
        "Resolving model"
    } else {
        &progress.model
    };
    format!(
        "{phase} \u{b7} {model} \u{b7} {}m {:02}s \u{b7} PID {}",
        elapsed / 60,
        elapsed % 60,
        delegate.pid
    )
}

fn delegate_transcript_label(path: &str) -> String {
    let mut parts = path.rsplit(['/', '\\']).filter(|part| !part.is_empty());
    match (parts.next(), parts.next()) {
        (Some(file), Some(parent)) => format!("{parent} / {file}"),
        (Some(file), None) => file.to_owned(),
        _ => path.to_owned(),
    }
}

fn activity_entries(app: &App) -> Vec<ActivityEntry> {
    let workers = app.workers.keys().map(String::as_str).collect();
    let sources = activity_sources(&app.sessions, &workers, &app.unread, &app.delegates);
    let now = barehand_core::time::now_unix();
    let mut entries = Vec::with_capacity(sources.len());
    for source in sources {
        match source {
            ActivitySource::Session(session) => {
                let live = app.workers.contains_key(&session.id);
                let detail = if live {
                    let detail = app
                        .live
                        .get(&session.id)
                        .map(|live| {
                            if let Some(retry) = &live.retry {
                                format!("Retry {}", retry.retry)
                            } else {
                                "Working".to_owned()
                            }
                        })
                        .unwrap_or_else(|| "Working".to_owned());
                    format!("GUI \u{b7} {detail}")
                } else {
                    app.activity_details
                        .get(&session.id)
                        .cloned()
                        .unwrap_or_else(|| "Finished since you looked".to_owned())
                };
                entries.push(ActivityEntry {
                    id: Id::unique(("activity-session", session.id.as_str())),
                    title: if session.title.trim().is_empty() {
                        "(no title)".into()
                    } else {
                        session.title.clone()
                    },
                    detail,
                    live,
                    updated: session.updated,
                    target: ActivityTarget::Session(session.id.clone()),
                });
            }
            ActivitySource::Delegate(delegate) => {
                let session = delegate
                    .progress
                    .session_id
                    .as_deref()
                    .and_then(|id| app.sessions.iter().find(|session| session.id == id));
                let title = session.map(|session| session.title.clone()).unwrap_or_else(|| {
                    if delegate.progress.transcript.is_empty() {
                        format!("PID {}", delegate.pid)
                    } else {
                        delegate_transcript_label(&delegate.progress.transcript)
                    }
                });
                let target = if let Some(session) = session {
                    ActivityTarget::Session(session.id.clone())
                } else if !delegate.progress.transcript.is_empty() {
                    ActivityTarget::Transcript(std::path::PathBuf::from(&delegate.progress.transcript))
                } else {
                    ActivityTarget::None
                };
                entries.push(ActivityEntry {
                    id: Id::unique(("activity-delegate", delegate.pid, delegate.started.to_bits())),
                    title: format!("Delegate \u{b7} {title}"),
                    detail: delegate_detail(delegate, now),
                    live: true,
                    updated: delegate.started,
                    target,
                });
            }
        }
    }
    entries.sort_by(|a, b| b.live.cmp(&a.live).then_with(|| b.updated.total_cmp(&a.updated)));
    entries
}

fn draw_activity(app: &mut App, ctx: &Context, screen: Rect) {
    if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, egui::Key::Escape)) {
        app.activity_open = false;
        return;
    }
    let palette = app.palette;
    let suppress = app.overlay_suppress;
    let entries = activity_entries(app);
    if entries.iter().any(|entry| entry.live) {
        ctx.request_repaint_after(std::time::Duration::from_secs(1));
    }
    let panel_w = SheetLayout::width(screen, 560.0);
    let title_line = 15.5 * 1.4;
    let empty_line = 13.0 * 1.55;
    let row_height = 46.0;
    let wanted = if entries.is_empty() {
        20.0 + title_line + 10.0 + empty_line + 20.0
    } else {
        20.0 + title_line + 10.0 + entries.len() as f32 * row_height + 20.0
    };
    let panel_h = wanted.min((screen.height() - 32.0).max(0.0));
    let panel = Rect::from_center_size(screen.center(), Vec2::new(panel_w, panel_h));
    let title = line(
        ctx,
        "Activity",
        FontId::new(15.5, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
    );
    let title_top = panel.top() + 20.0;
    let list_rect = Rect::from_min_max(
        Pos2::new(panel.left() + 8.0, title_top + title_line + 10.0),
        Pos2::new(panel.right() - 8.0, panel.bottom() - 20.0),
    );
    let mut close = false;
    let mut open: Option<&ActivityTarget> = None;
    egui::Area::new(Id::unique("activity-area"))
        .fade_in(false)
        .order(Order::Foreground)
        .fixed_pos(screen.min)
        .default_size(screen.size())
        .constrain(false)
        .interactable(true)
        .show(ctx, |ui| {
            ui.multiply_opacity(barehand_ui::motion::appear(
                ctx,
                Id::unique(("overlay-enter", "activity-area")),
            ));
            ui.set_min_size(screen.size());
            ui.set_clip_rect(screen);
            let painter = ui.painter().clone();
            let backdrop = sheet_backdrop(ui, screen, "activity");
            let pop = SheetPop::begin(ui, "activity-area");
            paint_panel_shadow(&painter, panel, 14.0, app.dark, palette.raised);
            painter.rect_stroke(panel, 14.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
            let _ = ui.interact(panel, Id::unique("activity-panel"), Sense::click());
            painter.galley(Pos2::new(panel.left() + 20.0, title_top), title, Color32::PLACEHOLDER);
            if entries.is_empty() {
                let empty = line(
                    ctx,
                    "Nothing needs your attention.",
                    FontId::new(13.0, fonts::regular()),
                    palette.muted,
                );
                painter.galley(
                    Pos2::new(panel.left() + 20.0, title_top + title_line + 10.0),
                    empty,
                    Color32::PLACEHOLDER,
                );
            } else {
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(list_rect)
                        .layout(Layout::top_down(Align::Min)),
                    |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("activity-list")
                            .max_height(list_rect.height())
                            .auto_shrink([false, false])
                            .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
                            .show(ui, |ui| {
                                let row_width = ui.available_width();
                                for entry in &entries {
                                    let (rect, _) =
                                        ui.allocate_exact_size(Vec2::new(row_width, row_height), Sense::hover());
                                    let response = ui.interact(rect, entry.id, Sense::click());
                                    if !ui.is_rect_visible(rect) {
                                        continue;
                                    }
                                    widgets::paint_row(ui, rect, &response, false, palette);
                                    if response.clicked() {
                                        open = Some(&entry.target);
                                    }
                                    ui.painter().circle_filled(
                                        Pos2::new(rect.left() + 12.0, rect.center().y),
                                        4.0,
                                        if entry.live { palette.violet } else { palette.ok },
                                    );
                                    let text_x = rect.left() + 28.0;
                                    let text_w = (rect.width() - 40.0).max(20.0);
                                    let tooltip = match &entry.target {
                                        ActivityTarget::Transcript(path) => {
                                            format!("{}\n{}\n{}", entry.title, entry.detail, path.display())
                                        }
                                        _ => format!("{}\n{}", entry.title, entry.detail),
                                    };
                                    let _ = response.on_hover_text(tooltip);
                                    let title = widgets::truncated_line(
                                        ctx,
                                        &entry.title,
                                        FontId::new(13.5, fonts::regular()),
                                        palette.ink,
                                        text_w,
                                    );
                                    ui.painter().galley(
                                        Pos2::new(text_x, rect.top() + 7.0),
                                        title.clone(),
                                        Color32::PLACEHOLDER,
                                    );
                                    let detail = widgets::truncated_line(
                                        ctx,
                                        &entry.detail,
                                        FontId::new(12.0, fonts::regular()),
                                        palette.muted,
                                        text_w,
                                    );
                                    ui.painter().galley(
                                        Pos2::new(text_x, rect.top() + 7.0 + title.size().y + 2.0),
                                        detail,
                                        Color32::PLACEHOLDER,
                                    );
                                }
                            });
                    },
                );
            }
            if !suppress
                && backdrop.clicked()
                && !ctx
                    .pointer_interact_pos()
                    .is_some_and(|position| panel.contains(position))
            {
                close = true;
            }
            pop.dialog(ui, panel.center());
        });
    if let Some(target) = open {
        match target {
            ActivityTarget::Session(id) => app.open_session(id),
            ActivityTarget::Transcript(path) => {
                app.workbench.open_file(path.clone());
            }
            ActivityTarget::None => {}
        }
        app.activity_open = false;
    } else if close {
        app.activity_open = false;
    }
}

#[cfg(test)]
mod activity_tests {
    use super::*;
    use barehand_platform::instance_cap::{ActiveDelegate, DelegatePhase, DelegateProgress};

    #[test]
    fn sources_include_external_delegates_and_deduplicate_gui_and_unread_rows() {
        let sessions = vec![
            SessionMeta {
                id: "gui".into(),
                ..SessionMeta::default()
            },
            SessionMeta {
                id: "delegated".into(),
                ..SessionMeta::default()
            },
            SessionMeta {
                id: "done".into(),
                ..SessionMeta::default()
            },
            SessionMeta {
                id: "idle".into(),
                ..SessionMeta::default()
            },
        ];
        let make = |id: &str, session: Option<&str>| ActiveDelegate {
            id: id.into(),
            pid: 123,
            started: 1.0,
            progress: DelegateProgress {
                session_id: session.map(str::to_owned),
                ..DelegateProgress::default()
            },
        };
        let delegates = vec![
            make("same-gui", Some("gui")),
            make("managed", Some("delegated")),
            make("external", None),
        ];
        let workers = std::collections::HashSet::from(["gui"]);
        let unread = std::collections::HashSet::from(["gui".into(), "delegated".into(), "done".into()]);
        let sources = activity_sources(&sessions, &workers, &unread, &delegates);
        assert_eq!(sources.len(), 4);
        assert_eq!(
            split_activity_counts(&sources, &workers),
            (3, 1),
            "one live session and both delegations run; only the finished session needs review"
        );
        assert_eq!(
            sources
                .iter()
                .filter(|source| matches!(source, ActivitySource::Session(_)))
                .count(),
            2
        );
        assert_eq!(
            sources
                .iter()
                .filter(|source| matches!(source, ActivitySource::Delegate(_)))
                .count(),
            2
        );
        assert!(
            sources
                .iter()
                .any(|source| matches!(source, ActivitySource::Delegate(entry) if entry.id == "external"))
        );
    }

    #[test]
    fn detail_shows_retry_model_elapsed_and_tool_description() {
        let mut delegate = ActiveDelegate {
            id: "run".into(),
            pid: 42,
            started: 100.0,
            progress: DelegateProgress {
                model: "provider/model".into(),
                phase: DelegatePhase::Retrying,
                retry: 3,
                retry_delay_ms: 5000,
                ..DelegateProgress::default()
            },
        };
        let detail = delegate_detail(&delegate, 225.0);
        for expected in ["Retry 3", "5s delay", "provider/model", "2m 05s", "PID 42"] {
            assert!(detail.contains(expected), "{detail}");
        }
        delegate.progress.phase = DelegatePhase::Tool;
        delegate.progress.tool_description = "Run tests".into();
        assert!(delegate_detail(&delegate, 225.0).contains("Running: Run tests"));
    }
}

struct WorkspaceRow {
    label: Arc<egui::Galley>,
    value: Arc<egui::Galley>,
}

fn draw_workspace(app: &mut App, ctx: &Context, screen: Rect) {
    if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, egui::Key::Escape)) {
        app.workspace_open = false;
        return;
    }
    let palette = app.palette;
    let language = app.cfg.language;
    let suppress = app.overlay_suppress;
    let quick = app.workspace_git_quick();
    let folder = app.current_folder();
    let project = app
        .current_meta()
        .and_then(|meta| {
            meta.project.as_deref().or_else(|| {
                app.cfg
                    .projects
                    .iter()
                    .find(|project| project.path == meta.cwd)
                    .map(|project| project.name.as_str())
            })
        })
        .or(if app.view_new {
            app.pending_project.as_deref()
        } else {
            None
        })
        .unwrap_or_else(|| t(language, "No project", "无项目"));
    let choice = app.current_model();
    let model = choice
        .as_ref()
        .map(|choice| {
            let label = if choice.model.label.trim().is_empty() {
                choice.reference.model.as_str()
            } else {
                choice.model.label.as_str()
            };
            let provider = app
                .connections
                .get(choice.connection_index)
                .map(|connection| connection.service.name)
                .unwrap_or(choice.reference.provider.as_str());
            format!("{provider} \u{b7} {label}")
        })
        .unwrap_or_else(|| t(language, "No model connected", "未连接模型").to_owned());
    let effort = app
        .effort_for_choice(choice.as_ref())
        .map(|effort| {
            if let Some(choice) = &choice {
                super::effort_label(&effort, &choice.model.efforts)
            } else {
                effort
            }
        })
        .unwrap_or_else(|| t(language, "Set by the model", "由模型决定").to_owned());
    let folder_value = folder.unwrap_or_else(|| t(language, "No working folder yet.", "还没有工作文件夹。"));
    let action_label = quick_label(&quick, language);
    let title_line = 15.5 * 1.4;
    let inner_w = SheetLayout::text_width(screen, 540.0);
    let title = line(
        ctx,
        t(language, "Workspace", "工作区"),
        FontId::new(15.5, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
    );
    let lede = layout_text(
        ctx,
        t(
            language,
            "The folder Barehand works in, and how it opens.",
            "查看工作文件夹、当前模型和仓库状态。",
        ),
        FontId::new(13.0, fonts::regular()),
        palette.muted,
        inner_w,
        Some(13.0 * 1.55),
    );
    let rows = [
        (t(language, "Working folder", "工作文件夹"), folder_value),
        (t(language, "Project", "项目"), project),
        (t(language, "Model", "模型"), model.as_str()),
        (t(language, "Effort", "推理强度"), effort.as_str()),
    ]
    .map(|(label, value)| {
        let label = line(
            ctx,
            label,
            FontId::new(11.5, fonts::named(fonts::SEMIBOLD)),
            palette.faint,
        );
        let value = layout_text(
            ctx,
            value,
            FontId::new(13.5, fonts::regular()),
            palette.ink,
            inner_w,
            Some(13.5 * 1.45),
        );
        WorkspaceRow { label, value }
    });
    let rows_height: f32 = rows
        .iter()
        .map(|row| row.label.size().y + 2.0 + row.value.size().y + 10.0)
        .sum();
    let git_hint = quick.hint.as_ref().map(|hint| {
        layout_text(
            ctx,
            hint,
            FontId::new(12.5, fonts::regular()),
            palette.muted,
            inner_w,
            Some(12.5 * 1.45),
        )
    });
    let git_label_h = 11.5 * 1.4;
    // A one-line hint and its eventual action button share one row height; the async Git probe
    // resolve therefore does not resize the sheet when the button replaces "Reading the repository…".
    let git_action_h = git_hint
        .as_ref()
        .map_or(34.0, |hint| hint.size().y.max(34.0));
    let git_height = git_label_h + 6.0 + git_action_h;
    // Every field row ends with the same 10 pt gap. The Git section's label starts after that gap,
    // not after an extra one; the old double gap made Worked→Git spacing visibly different from
    // the other field pairs.
    let content_height = title_line + 6.0 + lede.size().y + 10.0 + rows_height + git_height;
    let editor_label = editor_label(&app.cfg.editor);
    let editor_button = match language {
        Language::Chinese => format!("用 {editor_label} 打开"),
        Language::English => format!("Open in {editor_label}"),
    };
    let explorer_button = t(language, "Open in Explorer", "在资源管理器中打开");
    let labels: &[&str] = if folder.is_some() {
        &[explorer_button, &editor_button]
    } else {
        &[]
    };
    let layout = SheetLayout::new(ctx, screen, 540.0, content_height, labels);
    let panel = layout.panel;
    let mut close = false;
    let mut start_quick: Option<QuickAction> = None;
    let mut open_explorer = false;
    let mut open_editor = false;
    egui::Area::new(Id::unique("workspace-area"))
        .fade_in(false)
        .order(Order::Foreground)
        .fixed_pos(screen.min)
        .default_size(screen.size())
        .constrain(false)
        .interactable(true)
        .show(ctx, |ui| {
            ui.multiply_opacity(barehand_ui::motion::appear(
                ctx,
                Id::unique(("overlay-enter", "workspace-area")),
            ));
            ui.set_min_size(screen.size());
            ui.set_clip_rect(screen);
            let painter = ui.painter().clone();
            let backdrop = sheet_backdrop(ui, screen, "workspace");
            let pop = SheetPop::begin(ui, "workspace-area");
            paint_panel_shadow(&painter, panel, 14.0, app.dark, palette.raised);
            painter.rect_stroke(panel, 14.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
            let _ = ui.interact(panel, Id::unique("workspace-panel"), Sense::click());
            sheet_content(
                ui,
                layout.body,
                Id::unique("workspace-body"),
                content_height,
                |ui, origin| {
                    let title_top = origin.y;
                    let lede_top = title_top + title_line + 6.0;
                    let rows_top = lede_top + lede.size().y + 10.0;
                    let git_top = rows_top + rows_height;
                    ui.painter()
                        .galley(Pos2::new(origin.x, title_top), title, Color32::PLACEHOLDER);
                    ui.painter()
                        .galley(Pos2::new(origin.x, lede_top), lede, Color32::PLACEHOLDER);
                    let mut y = rows_top;
                    for row in &rows {
                        ui.painter()
                            .galley(Pos2::new(origin.x, y), row.label.clone(), Color32::PLACEHOLDER);
                        y += row.label.size().y + 2.0;
                        ui.painter()
                            .galley(Pos2::new(origin.x, y), row.value.clone(), Color32::PLACEHOLDER);
                        y += row.value.size().y + 10.0;
                    }
                    let git_label = line(
                        ctx,
                        "Git",
                        FontId::new(11.5, fonts::named(fonts::SEMIBOLD)),
                        palette.faint,
                    );
                    ui.painter()
                        .galley(Pos2::new(origin.x, git_top), git_label, Color32::PLACEHOLDER);
                    let git_action_top = git_top + git_label_h + 6.0;
                    if let Some(hint) = &git_hint {
                        ui.painter()
                            .galley(Pos2::new(origin.x, git_action_top), hint.clone(), Color32::PLACEHOLDER);
                    } else {
                        let label_width = line(ctx, action_label, FontId::new(13.0, fonts::regular()), palette.ink)
                            .size()
                            .x;
                        let quick_rect = Rect::from_min_size(
                            Pos2::new(origin.x, git_action_top),
                            Vec2::new((label_width + 28.0).min(layout.text_width), 34.0),
                        );
                        if dialog_button(
                            ui,
                            &ui.painter().clone(),
                            ctx,
                            quick_rect,
                            action_label,
                            false,
                            false,
                            palette,
                        ) {
                            start_quick = Some(quick.clone());
                        }
                    }
                },
            );
            if folder.is_some() {
                if dialog_button(
                    ui,
                    &painter,
                    ctx,
                    layout.buttons[0],
                    explorer_button,
                    false,
                    false,
                    palette,
                ) {
                    open_explorer = true;
                }
                if dialog_button(
                    ui,
                    &painter,
                    ctx,
                    layout.buttons[1],
                    &editor_button,
                    true,
                    false,
                    palette,
                ) {
                    open_editor = true;
                }
            }
            if !suppress
                && backdrop.clicked()
                && !ctx
                    .pointer_interact_pos()
                    .is_some_and(|position| panel.contains(position))
            {
                close = true;
            }
            pop.dialog(ui, panel.center());
        });
    if let Some(action) = start_quick {
        let quick_suggestion = app
            .workbench
            .quick_git_suggestion(app.current_meta().map(|meta| meta.title.as_str()));
        app.git_quick = Some(GitQuickState::new(action, quick_suggestion));
        app.workspace_open = false;
    } else if (open_explorer || open_editor)
        && let Some(folder) = folder.map(str::to_owned)
    {
        open_workspace_path(app, &folder, open_editor);
        app.workspace_open = false;
    } else if close {
        app.workspace_open = false;
    }
}

fn draw_git_quick(app: &mut App, ctx: &Context, screen: Rect) {
    if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, egui::Key::Escape)) {
        app.git_quick = None;
        return;
    }
    let palette = app.palette;
    let Some(mut state) = app.git_quick.take() else {
        return;
    };
    let suppress = app.overlay_suppress;
    let language = app.cfg.language;
    let cancel_label = t(language, "Cancel", "取消");
    let confirm_label = state.confirm_label(language);
    let needs_message = needs_commit_message(state.action.kind);
    let input_id = Id::unique("git-quick-input");
    let width = SheetLayout::text_width(screen, 500.0);
    let title = layout_text(
        ctx,
        state.title(language),
        FontId::new(15.5, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
        width,
        Some(15.5 * 1.4),
    );
    let body = layout_text(
        ctx,
        &state.body(language),
        FontId::new(13.0, fonts::regular()),
        palette.muted,
        width,
        Some(13.0 * 1.55),
    );
    let content_height = title.size().y + 6.0 + body.size().y + if needs_message { 10.0 + 40.0 } else { 0.0 };
    let layout = SheetLayout::new(ctx, screen, 500.0, content_height, &[cancel_label, confirm_label]);
    let panel = layout.panel;
    let cancel_rect = layout.buttons[0];
    let confirm_rect = layout.buttons[1];
    let input_active = needs_message && (state.focus || ctx.memory(|memory| memory.has_focus(input_id)));
    let enter = if needs_message {
        input_active && ctx.input_mut(|input| input.consume_key(Modifiers::NONE, egui::Key::Enter))
    } else {
        ctx.memory(|memory| memory.focused().is_none())
            && ctx.input_mut(|input| input.consume_key(Modifiers::NONE, egui::Key::Enter))
    };
    let mut confirm = enter;
    let mut close = false;
    if state.focus && needs_message {
        ctx.memory_mut(|memory| memory.request_focus(input_id));
    }
    egui::Area::new(Id::unique("git-quick-area"))
        .fade_in(false)
        .order(Order::Foreground)
        .fixed_pos(screen.min)
        .default_size(screen.size())
        .constrain(false)
        .interactable(true)
        .show(ctx, |ui| {
            ui.multiply_opacity(barehand_ui::motion::appear(
                ctx,
                Id::unique(("overlay-enter", "git-quick-area")),
            ));
            ui.set_min_size(screen.size());
            ui.set_clip_rect(screen);
            let painter = ui.painter().clone();
            let backdrop = sheet_backdrop(ui, screen, "git-quick");
            let pop = SheetPop::begin(ui, "git-quick-area");
            paint_panel_shadow(&painter, panel, 14.0, app.dark, palette.raised);
            painter.rect_stroke(panel, 14.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
            let _ = ui.interact(panel, Id::unique("git-quick-panel"), Sense::click());
            sheet_content(ui, layout.body, input_id.with("body"), content_height, |ui, origin| {
                ui.painter().galley(origin, title.clone(), Color32::PLACEHOLDER);
                let body_top = origin.y + title.size().y + 6.0;
                ui.painter()
                    .galley(Pos2::new(origin.x, body_top), body.clone(), Color32::PLACEHOLDER);
                if needs_message {
                    let input_rect = Rect::from_min_size(
                        Pos2::new(origin.x, body_top + body.size().y + 10.0),
                        Vec2::new(layout.text_width, 40.0),
                    );
                    let response = ui.put(
                        input_rect,
                        egui::TextEdit::singleline(&mut state.message)
                            .id(input_id)
                            .hint_text(t(language, "Write a commit message.", "填写提交信息。"))
                            .frame(egui::Frame::NONE.inner_margin(egui::Margin {
                                left: 10,
                                right: 10,
                                top: 9,
                                bottom: 9,
                            }))
                            .font(FontId::new(13.5, fonts::regular()))
                            .text_color(palette.ink)
                            .desired_width(f32::INFINITY),
                    );
                    if state.focus && response.has_focus() {
                        response.scroll_to_me(Some(Align::Center));
                        state.focus = false;
                    }
                    ui.painter().rect_stroke(
                        input_rect,
                        8.0,
                        Stroke::new(
                            1.0,
                            if response.has_focus() {
                                palette.muted
                            } else {
                                palette.hair
                            },
                        ),
                        StrokeKind::Inside,
                    );
                }
            });
            if dialog_button(ui, &painter, ctx, cancel_rect, cancel_label, false, false, palette) {
                close = true;
            }
            if dialog_button(ui, &painter, ctx, confirm_rect, confirm_label, true, false, palette) {
                confirm = true;
            }
            if !suppress
                && backdrop.clicked()
                && !ctx
                    .pointer_interact_pos()
                    .is_some_and(|position| panel.contains(position))
            {
                close = true;
            }
            pop.dialog(ui, panel.center());
        });
    if confirm {
        let message = state.message.trim().to_owned();
        if app.file_operation_busy() {
            app.notice_l(
                "Wait for the current file operation to finish.",
                "请等待当前文件操作完成。",
            );
            app.git_quick = Some(state);
        } else if needs_message && message.is_empty() {
            app.notice_l("Write a commit message.", "请填写提交信息。");
            app.git_quick = Some(state);
        } else {
            app.workbench.run_quick_git(ctx, state.action, message);
            app.git_quick = None;
        }
    } else if close {
        app.git_quick = None;
    } else {
        app.git_quick = Some(state);
    }
}

fn editor_label(editor: &str) -> &'static str {
    match editor {
        "code" => "VS Code",
        "cursor" => "Cursor",
        "windsurf" => "Windsurf",
        "zed" => "Zed",
        _ => "editor",
    }
}

fn open_workspace_path(app: &mut App, folder: &str, editor: bool) {
    let result = if editor {
        let program = app.cfg.editor.as_str();
        barehand_platform::system::open_with(program, Path::new(folder))
    } else {
        barehand_platform::system::open_path(Path::new(folder))
    };
    match result {
        Ok(()) => app.notify(
            if editor {
                format!("Opening in {}", editor_label(&app.cfg.editor))
            } else {
                "Opening the folder".to_owned()
            },
            4.0,
            None,
        ),
        Err(error) => app.notify(
            match app.cfg.language {
                barehand_core::config::Language::Chinese => {
                    format!("无法打开该文件夹：{error}")
                }
                barehand_core::config::Language::English => {
                    format!("The folder could not be opened: {error}")
                }
            },
            5.0,
            None,
        ),
    }
}

pub(super) struct ArchiveRow {
    id: String,
    title: String,
    updated: f64,
}

/// The project menu and its archive share one worker result. In particular neither surface
/// reopens every session.json or resolves network paths on mouse movement.
fn read_archive(app: &mut App, ctx: &Context, project: Option<(&str, &str)>) {
    if !app.archive_rows.needs_load() {
        return;
    }
    let store = app.store.clone();
    let scope = project.map(|(name, path)| (name.to_owned(), path.to_owned()));
    app.archive_rows.update(ctx, move |_, cancel| {
        let mut rows: Vec<_> = store
            .list_cancellable(cancel)
            .into_iter()
            .take_while(|_| !cancel.is_cancelled())
            .filter(|session| {
                session.archived
                    && scope
                        .as_ref()
                        .is_none_or(|(name, path)| super::session_belongs_to_project(session, name, path))
            })
            .map(|session| ArchiveRow {
                id: session.id,
                title: session.title,
                updated: session.updated,
            })
            .collect();
        rows.sort_unstable_by(|a, b| b.updated.total_cmp(&a.updated).then_with(|| a.id.cmp(&b.id)));
        Ok(rows)
    });
}

fn draw_archived(app: &mut App, ctx: &Context, screen: Rect) {
    if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, egui::Key::Escape)) {
        app.archived_open = false;
        app.archived_project = None;
        return;
    }
    let palette = app.palette;
    let suppress = app.overlay_suppress;
    let language = app.cfg.language;
    let scope = app.archived_project.clone();
    read_archive(
        app,
        ctx,
        scope.as_ref().map(|(name, path)| (name.as_str(), path.as_str())),
    );
    let archived = app.archive_rows.value.as_deref().map_or(&[][..], Vec::as_slice);
    let panel_w = SheetLayout::width(screen, 560.0);
    let title_line = 15.5 * 1.4;
    let body_line = 13.0 * 1.55;
    let row_height = 50.0;
    let inner_w = panel_w - 40.0;
    let heading = t(language, "Archived conversations", "已归档的对话");
    let title_text = match &scope {
        Some((name, _)) => format!("{heading} · {name}"),
        None => heading.to_owned(),
    };
    let title = widgets::truncated_line(
        ctx,
        &title_text,
        FontId::new(15.5, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
        inner_w,
    );
    let lede = layout_text(
        ctx,
        t(
            language,
            "Restore one to put it back in the sidebar.",
            "恢复后，对话会重新显示在侧栏中。",
        ),
        FontId::new(13.0, fonts::regular()),
        palette.muted,
        inner_w,
        Some(body_line),
    );
    let wanted = if archived.is_empty() {
        20.0 + title_line + 6.0 + lede.size().y + 10.0 + body_line + 20.0
    } else {
        20.0 + title_line + 6.0 + lede.size().y + 10.0 + archived.len() as f32 * row_height + 20.0
    };
    let panel_h = wanted.min((screen.height() - 32.0).max(0.0));
    let panel = Rect::from_center_size(screen.center(), Vec2::new(panel_w, panel_h));
    let title_top = panel.top() + 20.0;
    let lede_top = title_top + title_line + 6.0;
    let list_rect = Rect::from_min_max(
        Pos2::new(panel.left() + 8.0, lede_top + lede.size().y + 10.0),
        Pos2::new(panel.right() - 8.0, panel.bottom() - 20.0),
    );
    let mut close = false;
    let mut restore_only: Option<String> = None;
    let mut restore_open: Option<String> = None;
    egui::Area::new(Id::unique("archived-area"))
        .fade_in(false)
        .order(Order::Foreground)
        .fixed_pos(screen.min)
        .default_size(screen.size())
        .constrain(false)
        .interactable(true)
        .show(ctx, |ui| {
            ui.multiply_opacity(barehand_ui::motion::appear(
                ctx,
                Id::unique(("overlay-enter", "archived-area")),
            ));
            ui.set_min_size(screen.size());
            ui.set_clip_rect(screen);
            let painter = ui.painter().clone();
            let backdrop = sheet_backdrop(ui, screen, "archived");
            let pop = SheetPop::begin(ui, "archived-area");
            paint_panel_shadow(&painter, panel, 14.0, app.dark, palette.raised);
            painter.rect_stroke(panel, 14.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
            let _ = ui.interact(panel, Id::unique("archived-panel"), Sense::click());
            painter.galley(Pos2::new(panel.left() + 20.0, title_top), title, Color32::PLACEHOLDER);
            painter.galley(Pos2::new(panel.left() + 20.0, lede_top), lede, Color32::PLACEHOLDER);
            if archived.is_empty() {
                let empty_text = if app.archive_rows.pending() {
                    t(language, "Reading conversations…", "正在读取对话…")
                } else if let Some(error) = app.archive_rows.error.as_deref() {
                    error
                } else if scope.is_some() {
                    t(
                        language,
                        "No archived conversations for this project.",
                        "此项目没有已归档的对话。",
                    )
                } else {
                    t(language, "No archived conversations.", "还没有已归档的对话。")
                };
                let empty = line(ctx, empty_text, FontId::new(13.0, fonts::regular()), palette.muted);
                painter.galley(
                    Pos2::new(panel.left() + 20.0, list_rect.top()),
                    empty,
                    Color32::PLACEHOLDER,
                );
            } else {
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(list_rect)
                        .layout(Layout::top_down(Align::Min)),
                    |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        egui::ScrollArea::vertical()
                            .id_salt(("archived-list", &scope))
                            .max_height(list_rect.height())
                            .auto_shrink([false, false])
                            .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
                            .show_rows(ui, row_height, archived.len(), |ui, visible| {
                                let row_width = ui.available_width();
                                for session in &archived[visible] {
                                    let (rect, _) =
                                        ui.allocate_exact_size(Vec2::new(row_width, row_height), Sense::hover());
                                    let response = ui.interact(
                                        rect,
                                        Id::unique(("archived-row", session.id.as_str())),
                                        Sense::click(),
                                    );
                                    if !ui.is_rect_visible(rect) {
                                        continue;
                                    }
                                    widgets::paint_row(ui, rect, &response, false, palette);
                                    let restore_rect = Rect::from_min_size(
                                        Pos2::new(rect.right() - 8.0 - 84.0, rect.center().y - 14.0),
                                        Vec2::new(84.0, 28.0),
                                    );
                                    let row_painter = ui.painter().clone();
                                    let restore_clicked = dialog_button_with_id(
                                        ui,
                                        &row_painter,
                                        ctx,
                                        restore_rect,
                                        t(language, "Restore", "恢复"),
                                        false,
                                        false,
                                        palette,
                                        Id::unique(("archive-restore", session.id.as_str())),
                                    );
                                    let text_w = (rect.width() - 8.0 - 84.0 - 12.0 - 8.0).max(20.0);
                                    let title_text = if session.title.trim().is_empty() {
                                        t(language, "(no title)", "（无标题）")
                                    } else {
                                        &session.title
                                    };
                                    let title = widgets::truncated_line(
                                        ctx,
                                        title_text,
                                        FontId::new(13.5, fonts::regular()),
                                        palette.ink,
                                        text_w,
                                    );
                                    let _ = response.clone().on_hover_text(&session.title);
                                    ui.painter().galley(
                                        Pos2::new(rect.left() + 10.0, rect.top() + 8.0),
                                        title.clone(),
                                        Color32::PLACEHOLDER,
                                    );
                                    let when = super::relative_when(now_unix() - session.updated);
                                    let detail = format!("{} · {when}", t(language, "Archived", "已归档"));
                                    let detail = widgets::truncated_line(
                                        ctx,
                                        &detail,
                                        FontId::new(12.0, fonts::regular()),
                                        palette.muted,
                                        text_w,
                                    );
                                    ui.painter().galley(
                                        Pos2::new(rect.left() + 10.0, rect.top() + 8.0 + title.size().y + 2.0),
                                        detail,
                                        Color32::PLACEHOLDER,
                                    );
                                    if restore_clicked {
                                        restore_only = Some(session.id.clone());
                                    } else if response.clicked()
                                        && !ctx
                                            .pointer_interact_pos()
                                            .is_some_and(|position| restore_rect.contains(position))
                                    {
                                        restore_open = Some(session.id.clone());
                                    }
                                }
                            });
                    },
                );
            }
            if !suppress
                && backdrop.clicked()
                && !ctx
                    .pointer_interact_pos()
                    .is_some_and(|position| panel.contains(position))
            {
                close = true;
            }
            pop.dialog(ui, panel.center());
        });
    if let Some(id) = restore_open {
        if app.unarchive_session(&id) {
            app.open_session(&id);
        }
        app.archived_open = false;
        app.archived_project = None;
    } else if let Some(id) = restore_only {
        app.unarchive_session(&id);
    } else if close {
        app.archived_open = false;
        app.archived_project = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_fits_short_offset_viewports_without_a_hidden_footer() {
        for width in [280.0, 420.0, 720.0, 1120.0] {
            for height in [220.0, 280.0, 360.0, 800.0] {
                let screen = Rect::from_min_size(Pos2::new(35.0, 60.0), Vec2::new(width, height));
                for content in [0.0, 100.0, 900.0] {
                    let panel = palette_panel(screen, 140.8, content);
                    assert!(screen.contains_rect(panel));
                    assert!(panel.height() <= height - 40.0 + 0.001);
                    assert_eq!(panel.center(), screen.center());
                }
            }
        }
    }

    #[test]
    fn choice_labels_details_and_shortcut_share_one_midline() {
        let ctx = Context::default();
        barehand_ui::fonts::install(&ctx);
        for snippet in [None, Some("Public fixture snippet".to_owned())] {
            let choice = Choice {
                group: "Fixture",
                label: "Label".into(),
                detail: "Project".into(),
                hint: Some("Ctrl+N".into()),
                line: snippet.clone(),
                action: PaletteAction::NewConversation,
            };
            let rect = Rect::from_min_size(
                Pos2::new(20.0, 30.0),
                Vec2::new(400.0, if snippet.is_some() { 56.0 } else { 40.0 }),
            );
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                paint_choice(ui.painter(), &ctx, Palette::dark(), rect, &choice, false)
            });
            let centers: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|shape| {
                    if let egui::Shape::Text(text) = &shape.shape {
                        Some(text.pos.y + widgets::midline_center(&text.galley))
                    } else {
                        None
                    }
                })
                .collect();
            assert_eq!(centers.len(), if snippet.is_some() { 4 } else { 3 });
            for center in &centers[..3] {
                assert!((center - centers[0]).abs() < 0.01);
            }
            if snippet.is_some() {
                assert!(centers[3] > centers[0] + 15.0);
            }
            output.textures_delta.clear();
        }
    }

    #[test]
    fn the_session_menu_adds_current_conversation_actions() {
        let current = session_menu_entries("s_1", false, r"C:\work", false, false, true, Language::English);
        let other = session_menu_entries("s_1", false, r"C:\work", false, false, false, Language::English);
        let busy = session_menu_entries("s_1", false, r"C:\work", true, false, true, Language::English);
        let unread = session_menu_entries("s_1", false, r"C:\work", false, true, false, Language::English);
        let has = |entries: &[MenuEntry], wanted: &str| {
            entries
                .iter()
                .any(|entry| matches!(entry, MenuEntry::Item { label, .. } if label == wanted))
        };
        let disabled = |entries: &[MenuEntry], wanted: &str| {
            entries.iter().any(|entry| {
                matches!(
                    entry,
                    MenuEntry::Item {
                        label,
                        disabled: true,
                        ..
                    } if label == wanted
                )
            })
        };
        for label in [
            "Undo those changes",
            "Go back to an earlier message",
            "Copy the last reply",
        ] {
            assert!(has(&current, label), "{label}");
            assert!(!has(&other, label), "{label}");
        }
        assert!(has(&current, "Look inside the model's context"));
        assert!(has(&current, "Export as Markdown…"));
        assert!(has(&current, "Mark as unread"));
        assert!(has(&other, "Mark as unread"));
        assert!(!has(&busy, "Mark as unread"));
        assert!(!has(&unread, "Mark as unread"));
        assert!(disabled(&busy, "Undo those changes"));
        assert!(disabled(&busy, "Go back to an earlier message"));
        assert!(!disabled(&busy, "Copy the last reply"));

        // A run of same-purpose rows shows one icon on its first item only, and the label column
        // never moves because the menu keeps the same left inset for text-only rows.
        let icons = menu_entry_icons(&current);
        let icon_for = |wanted: &str| {
            current.iter().zip(icons.iter()).find_map(|(entry, icon)| {
                matches!(entry, MenuEntry::Item { label, .. } if label == wanted).then_some(*icon).flatten()
            })
        };
        assert_eq!(icon_for("Copy the last reply"), Some("copy"));
        assert_eq!(icon_for("Copy working directory"), None);
        assert_eq!(icon_for("Export as Markdown…"), Some("external"));
        assert_eq!(icon_for("Export as HTML…"), None);
        assert_eq!(icon_for("Mark as unread"), Some("unread"));
        assert_eq!(icon_for("Archive"), Some("archive"));
    }
    #[test]
    fn delegate_titles_show_the_distinguishing_path_tail() {
        assert_eq!(
            delegate_transcript_label(r"C:\work\review\transcript.json"),
            "review / transcript.json"
        );
        assert_eq!(
            delegate_transcript_label("C:/work/review/transcript.json"),
            "review / transcript.json"
        );
        assert_eq!(delegate_transcript_label("transcript.json"), "transcript.json");
    }

    #[test]
    fn custom_frame_reserves_input_padding_in_the_actual_text_rect() {
        let ctx = Context::default();
        barehand_ui::fonts::install(&ctx);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let mut text = "search".to_owned();
            let edit = egui::TextEdit::singleline(&mut text)
                .frame(egui::Frame::NONE.inner_margin(egui::Margin {
                    left: 14,
                    right: 14,
                    top: 12,
                    bottom: 12,
                }))
                .show(ui);
            assert!(edit.text_clip_rect.left() >= edit.response.rect.left() + 13.0);
            assert!(edit.response.rect.width() >= edit.galley.size().x + 28.0);
        });
        output.textures_delta.clear();
    }
    #[test]
    fn sheet_geometry_matches_its_constraints() {
        let ctx = Context::default();
        fonts::install(&ctx);
        let mut output = ctx.run_ui(Default::default(), |_| {
            for width in [240.0, 280.0, 420.0, 720.0] {
                let screen = Rect::from_min_size(Pos2::new(35.0, 60.0), Vec2::new(width, 180.0));
                let sheet = SheetLayout::new(&ctx, screen, 540.0, 2000.0, &["Open in Explorer", "Open in Windsurf"]);
                assert!(screen.contains_rect(sheet.panel));
                assert!(sheet.panel.contains_rect(sheet.body));
                for button in &sheet.buttons {
                    assert!(sheet.panel.contains_rect(*button));
                }
                assert!(!sheet.buttons[0].intersects(sheet.buttons[1]));
            }
        });
        output.textures_delta.clear();
    }

    #[test]
    fn sheet_scroll_reserves_the_same_gutter_when_content_grows() {
        let ctx = Context::default();
        fonts::install(&ctx);
        let body = Rect::from_min_size(Pos2::new(20.0, 30.0), Vec2::new(200.0, 90.0));
        for height in [20.0, 1000.0, 20.0] {
            let mut output = ctx.run_ui(Default::default(), |ui| {
                sheet_content(ui, body, Id::unique("fixture-sheet"), height, |ui, origin| {
                    let width = body.width() - SHEET_GUTTER;
                    assert!(ui.available_width() >= width);
                    assert_eq!(Rect::from_min_size(origin, Vec2::new(width, height)).width(), 188.0);
                    assert!(ui.clip_rect().right() <= body.right());
                    assert!(ui.clip_rect().bottom() <= body.bottom());
                });
            });
            output.textures_delta.clear();
        }
    }
}
