//! Quick switcher, activity, workspace, session menus and the small management dialogs.

use std::borrow::Cow;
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

use crate::gui::git_panel::{QuickAction, QuickKind, menu_separator};
use crate::gui::i18n::t;
use crate::gui::{context_menu, dropdown};

use super::shortcuts::{KeyBindings, ShortcutAction};
use super::{App, with_alpha};
use barehand_ui::widgets::{self, ButtonKind};

pub struct PaletteState {
    query: String,
    choices: Vec<Choice>,
    source: Option<(u64, Language, bool, bool)>,
    selected: usize,
    focus: bool,
    last_pointer: Option<Pos2>,
    scroll_selected: bool,
}

impl PaletteState {
    pub fn new() -> Self {
        Self {
            query: String::new(),
            choices: Vec::new(),
            source: None,
            selected: 0,
            focus: true,
            last_pointer: None,
            scroll_selected: false,
        }
    }

    pub fn refocus(&mut self) {
        self.focus = true;
    }

    pub(super) fn invalidate(&mut self) {
        self.source = None;
    }

    fn refresh(&mut self, app: &mut App, ctx: &Context, width: f32) {
        let sidebar = if width <= 760.0 {
            app.nav_open
        } else {
            app.sidebar_docked(width)
        };
        let published = app
            .palette_search
            .update(ctx, &app.store, &self.query, &app.cfg.projects);
        let key = (
            app.session_revision,
            app.cfg.language,
            sidebar,
            app.palette_search.result.is_some(),
        );
        if published || self.source != Some(key) {
            self.choices = palette_choices(app, &self.query, sidebar);
            self.source = Some(key);
        }
    }
}

pub struct RenameState {
    target: RenameTarget,
    title: String,
    focus: bool,
}

#[derive(Debug, Hash)]
enum RenameTarget {
    Session(String),
    Project(String),
}

impl RenameState {
    pub fn new(session_id: &str, title: &str) -> Self {
        Self {
            target: RenameTarget::Session(session_id.to_owned()),
            title: title.to_owned(),
            focus: true,
        }
    }

    pub(super) fn project(path: String, title: &str) -> Self {
        Self {
            target: RenameTarget::Project(path),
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
    RenameProject(String),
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
        MenuAction::Rename(_) | MenuAction::RenameProject(_) => "pencil",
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
    state.refresh(app, ctx, screen.width());
    let title_line = 12.0 * 1.45;
    let status_line = 12.0 * 1.45;
    let fixed = 14.0 + title_line + 10.0 + 42.0 + 10.0 + 10.0 + status_line + 10.0;
    let panel = palette_panel(screen, fixed, choices_height(&state.choices));
    // 14 px above the title matches `fixed`'s leading 14, so the results viewport gets the full
    // height the choices were measured for.
    let title_top = panel.top() + 14.0;
    let input_rect = Rect::from_min_size(
        Pos2::new(panel.left() + 14.0, title_top + title_line + 10.0),
        Vec2::new((panel.width() - 28.0).max(0.0), 42.0),
    );
    let results_top = input_rect.bottom() + 10.0;
    let status_top = panel.bottom() - 10.0 - status_line;
    let results_rect = Rect::from_min_size(
        Pos2::new(panel.left() + 8.0, results_top),
        Vec2::new(
            (panel.width() - 16.0).max(0.0),
            (status_top - 10.0 - results_top).max(0.0),
        ),
    );

    // Keys are consumed before the field is added, so its caret does not take the arrows. The
    // arrow and Enter *intent* is recorded here and resolved after the field has taken this
    // batch's edits and the choices have been rebuilt from the new query.
    let input_active = state.focus || ctx.memory(|memory| memory.has_focus(input_id));
    if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, egui::Key::Escape)) {
        app.command_palette = None;
        return;
    }
    let mut action: Option<PaletteAction> = None;
    let mut enter = false;
    let mut step: i32 = 0;
    if input_active {
        let down = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, egui::Key::ArrowDown));
        let up = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, egui::Key::ArrowUp));
        enter = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, egui::Key::Enter));
        step = i32::from(down) - i32::from(up);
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
            painter.galley(Pos2::new(panel.left() + 14.0, title_top), title, Color32::PLACEHOLDER);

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
                    // A 42 px field holding a 15 px font needs 22 px of line room, so 10 top/bottom.
                    top: 10,
                    bottom: 10,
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
            let edited = ui.put(input_rect, edit).changed();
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

            if edited {
                state.selected = 0;
                state.scroll_selected = true;
                state.invalidate();
                state.refresh(app, ctx, screen.width());
            }
            let choices = &state.choices;
            if choices.is_empty() {
                state.selected = 0;
            } else {
                // Arrows and Enter act on the list the current query just produced, so a paste and
                // Enter in one batch opens the new query's match instead of the old highlight.
                if step != 0 {
                    let next = state.selected as i32 + step;
                    state.selected = next.clamp(0, choices.len() as i32 - 1) as usize;
                    state.scroll_selected = true;
                }
                state.selected = state.selected.min(choices.len() - 1);
                if enter {
                    action = Some(choices[state.selected].action.clone());
                }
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
                                    // Keyboard selection reveals the row immediately; travel is
                                    // only for the log jump, which uses `motion::travel`.
                                    widgets::scroll_to_rect_now(ui, rect, Align::Center);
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
                Pos2::new(panel.left() + 14.0, status_top),
                Pos2::new(panel.right() - 14.0, status_top + status_line),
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

fn palette_choices(app: &App, query: &str, sidebar_visible: bool) -> Vec<Choice> {
    use crate::gui::search::{contains_lower, newest_first};
    let language = app.cfg.language;
    let query = query.trim().to_lowercase();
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
    let names = super::projects::SearchNames::new(&app.cfg.projects, &app.ui_state);
    for session in newest_first(catalogue) {
        let title = if session.title.trim().is_empty() {
            t(language, "(no title)", "（无标题）")
        } else {
            session.title.as_str()
        };
        let line = hits.get(session.id.as_str()).map(|line| (*line).to_owned());
        let (project, project_matches) = names.session(session, &query);
        if line.is_none() && !contains_lower(title, &query) && !project_matches {
            continue;
        }
        let mut detail = project.unwrap_or(t(language, "No project", "无项目")).to_owned();
        if session.archived {
            detail.push_str(match language {
                barehand_core::config::Language::Chinese => " \u{b7} 已归档",
                barehand_core::config::Language::English => " \u{b7} archived",
            });
        }
        choices.push(Choice {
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
        if choices.len() >= 40 {
            break;
        }
    }
    let project_limit = choices.len() + 20;
    for project in app
        .palette_search
        .result
        .as_ref()
        .into_iter()
        .flat_map(|result| &result.projects)
    {
        if !app.ui_state.matches_project(project, &query) && !contains_lower(&project.path, &query) {
            continue;
        }
        choices.push(Choice {
            group: t(language, "Projects", "项目"),
            label: app.ui_state.project_label(project).to_owned(),
            detail: project.path.clone(),
            line: None,
            hint: None,
            action: PaletteAction::NewInProject(project.path.clone()),
        });
        if choices.len() >= project_limit {
            break;
        }
    }
    let bindings = KeyBindings::from_config(&app.cfg.shortcuts);
    let new_hint = bindings.chord(ShortcutAction::New).label();
    let settings_hint = bindings.chord(ShortcutAction::Settings).label();
    let sidebar_hint = bindings.chord(ShortcutAction::Sidebar).label();
    let mut push_action = |label: &str, detail: &str, hint: Option<&str>, action| {
        if contains_lower(label, &query) || contains_lower(detail, &query) {
            choices.push(Choice {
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
        if sidebar_visible {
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
        PaletteAction::NewInProject(path) => app.new_conversation_in_project(path),
        PaletteAction::NewConversation => app.new_conversation_like_current(),
        PaletteAction::Settings => {
            app.pending_service = Some("settings");
        }
        PaletteAction::Activity => app.open_activity(),
        PaletteAction::Workspace => app.open_workspace(),
        PaletteAction::ToggleSidebar => {
            if screen_width <= 760.0 {
                app.nav_open = !app.nav_open;
            } else {
                app.toggle_sidebar(screen_width);
            }
        }
        PaletteAction::Archived => app.open_archived(),
        PaletteAction::FilterSessions => {
            if screen_width <= 760.0 {
                app.nav_open = true;
            } else {
                app.show_sidebar(screen_width);
            }
            app.open_sidebar_filter();
        }
    }
}

pub(super) fn paint_panel_shadow(painter: &egui::Painter, panel: Rect, radius: f32, dark: bool, fill: Color32) {
    widgets::elevated_panel(painter, panel, radius, dark, fill);
}

/// A sheet's entrance: it rises and scales in from `motion::DIALOG_FROM_SCALE` on the same swift
/// clock (`motion::ENTER_SECONDS`) and the same presence id as the whole-sheet fade, so fade,
/// lift and the backdrop dimming all share one clock and one curve. Begin after the backdrop is
/// painted and finish once the sheet is complete.
pub(super) struct SheetPop {
    entrance: barehand_ui::motion::Entrance,
    layer: egui::LayerId,
    mark: usize,
}

impl SheetPop {
    pub(super) fn begin(ui: &egui::Ui, name: &str) -> Self {
        Self {
            entrance: barehand_ui::motion::Entrance::swift(Id::unique(("overlay-enter", name))),
            layer: ui.layer_id(),
            mark: barehand_ui::motion::mark(ui.ctx(), ui.layer_id()),
        }
    }

    /// A sheet comes forward about its own centre.
    pub(super) fn dialog(self, ui: &egui::Ui, center: Pos2) {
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
/// fill and the id suffix live here instead of being repeated in each `draw_*` function. The dim
/// eases in on the sheet's own swift entrance clock (`overlay-enter` + `name`, the id the sheet's
/// whole-layer fade already uses), so the backdrop, the sheet's lift and its fade share one clock
/// and one curve; the window behind a sheet never darkens at full strength on its first frame.
pub(super) fn sheet_backdrop(ui: &Ui, screen: Rect, name: &str) -> egui::Response {
    let dim = barehand_ui::motion::appear(ui.ctx(), Id::unique(("overlay-enter", name)));
    if dim > 0.0 {
        let alpha = (102.0 * dim).round() as u8;
        ui.painter()
            .rect_filled(screen, 0.0, Color32::from_rgba_unmultiplied(10, 10, 14, alpha));
    }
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
        // Archiving drops the conversation out of the live index while its worker is still
        // running; the reply then has nowhere to land and its queued follow-ups go missing.
        // The row refuses until the worker is done.
        disabled: busy,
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
        App::release_text_focus(ctx);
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
        MenuKind::Session {
            id,
            pinned,
            cwd,
            busy,
            unread,
        } => {
            let current = app.view_session.as_deref() == Some(id.as_str());
            session_menu_entries(id, *pinned, cwd, *busy, *unread, current, app.cfg.language)
        }
        MenuKind::Project { name, path } => {
            let exists = app.project_available(path);
            let mut entries = vec![
                MenuEntry::Item {
                    label: t(app.cfg.language, "New Conversation Here", "在此新建对话").into(),
                    action: Some(MenuAction::NewInProject(path.clone())),
                    danger: false,
                    disabled: !exists,
                },
                MenuEntry::Item {
                    label: t(app.cfg.language, "Rename…", "重命名…").into(),
                    action: Some(MenuAction::RenameProject(path.clone())),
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
    let left = menu.anchor.x - width;
    let mut top = menu.anchor.y;
    if top + height > screen.bottom() - 8.0 {
        top = menu.anchor.y - height - 12.0;
    }
    let panel = dropdown::constrain_to_screen(
        Rect::from_min_size(Pos2::new(left, top), Vec2::new(width, height)),
        screen,
    );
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
            context_menu::menu_rows(ui, panel, Id::unique("sidebar-menu-list"), |ui| {
                if suppress {
                    ui.scroll_to_cursor_animation(Some(Align::Min), egui::style::ScrollAnimation::none());
                }
                for (index, (entry, icon)) in entries.iter().zip(menu_entry_icons(&entries)).enumerate() {
                    let MenuEntry::Item {
                        label,
                        action: item_action,
                        danger,
                        disabled,
                    } = entry
                    else {
                        menu_separator(ui, palette);
                        continue;
                    };
                    let (_, rect) = ui.allocate_space(Vec2::new(ui.available_width(), 30.0));
                    let response = ui.interact(rect, Id::unique(("menu-item", index)), Sense::click());
                    context_menu::MenuLabel {
                        text: label,
                        icon,
                        shortcut: None,
                        danger: *danger,
                        disabled: *disabled,
                    }
                    .paint(
                        ui,
                        &response,
                        response.hovered() || response.has_focus(),
                        &mut app.icons,
                        palette,
                    );
                    if response.clicked() && !*disabled {
                        action = item_action.clone();
                    }
                }
            });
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
        MenuAction::RenameProject(path) => app.open_project_rename(&path),
        MenuAction::Pin(id, pinned) => app.pin_session(&id, pinned),
        MenuAction::MarkUnread(id) => app.mark_session_unread(&id),
        MenuAction::Archive(id) => {
            // The menu captured `busy` when it opened; re-check the live worker here so an
            // action scheduled on the same frame as a new turn still cannot archive a running
            // conversation.
            if app.workers.contains_key(&id) {
                app.notice_l(
                    "Wait for the reply to finish before archiving.",
                    "请等回复完成后再归档。",
                );
            } else {
                app.archive_session(&id);
            }
        }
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
        MenuAction::NewInProject(path) => app.new_conversation_in_project(&path),
        MenuAction::RemoveProject(path) => app.remove_project(ctx, &path),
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
        // A sheet without buttons has nothing to separate the body from: its content gets the
        // same 20 px above and below instead of the footer's 16 px gap plus 20 px bottom.
        let body_gap = if labels.is_empty() { 0.0 } else { 16.0 };
        let height = (40.0 + content_height + body_gap + footer_height).min((screen.height() - 32.0).max(0.0));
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
            Pos2::new(panel.right() - 20.0, (footer.top() - body_gap).max(body_top)),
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
    let language = app.cfg.language;
    let project = matches!(state.target, RenameTarget::Project(_));
    let input_id = Id::unique(("rename-input", &state.target));
    let rename = t(language, "Rename", "重命名");
    let cancel = t(language, "Cancel", "取消");
    let width = SheetLayout::text_width(screen, 480.0);
    let title = layout_text(
        ctx,
        if project {
            t(language, "Rename project", "重命名项目")
        } else {
            rename
        },
        FontId::new(15.5, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
        width,
        Some(15.5 * 1.4),
    );
    let body = layout_text(
        ctx,
        if project {
            t(
                language,
                "Only the display name changes. Leave blank to reset it.",
                "仅更改显示名称，不移动文件夹。留空可恢复原名。",
            )
        } else {
            t(language, "A title for this session.", "为这段对话设置标题。")
        },
        FontId::new(13.0, fonts::regular()),
        palette.muted,
        width,
        Some(13.0 * 1.55),
    );
    let content_height = title.size().y + 6.0 + body.size().y + 8.0 + 40.0;
    let layout = SheetLayout::new(ctx, screen, 480.0, content_height, &[cancel, rename]);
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
                    if let Some(mut edit) = egui::TextEdit::load_state(ctx, input_id) {
                        edit.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                            egui::text::CCursor::new(0),
                            egui::text::CCursor::new(state.title.chars().count()),
                        )));
                        edit.store(ctx, input_id);
                    }
                    widgets::scroll_to_me_now(&response, Align::Center);
                    state.focus = false;
                }
            });
            if dialog_button(ui, cancel_rect, cancel, ButtonKind::Secondary, palette) {
                close = true;
            }
            if dialog_button(ui, rename_rect, rename, ButtonKind::Primary, palette) {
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
        let title = state.title.trim();
        match &state.target {
            RenameTarget::Project(path) => app.rename_project(path, title),
            RenameTarget::Session(_) if title.is_empty() => {
                app.notice_l("A title is required.", "标题不能为空。");
                app.rename_dialog = Some(state);
            }
            RenameTarget::Session(id) => app.rename_session(id, title),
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
                    widgets::scroll_to_me_now(&response, Align::Center);
                    focus = false;
                }
            });
            if dialog_button(ui, cancel_rect, cancel_label, ButtonKind::Secondary, palette) {
                close = true;
            }
            if dialog_button(ui, create_rect, create_label, ButtonKind::Primary, palette) {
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
            if dialog_button(ui, cancel_rect, "Cancel", ButtonKind::Secondary, palette) {
                close = true;
            }
            if dialog_button(ui, delete_rect, "Delete", ButtonKind::DangerPrimary, palette) {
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

pub(super) fn dialog_button(ui: &mut Ui, rect: Rect, label: &str, kind: ButtonKind, palette: Palette) -> bool {
    dialog_button_with_id(
        ui,
        rect,
        label,
        kind,
        palette,
        ui.make_persistent_id(("dialog-button", label)),
    )
}

pub(super) fn dialog_button_with_id(
    ui: &mut Ui,
    rect: Rect,
    label: &str,
    kind: ButtonKind,
    palette: Palette,
    id: Id,
) -> bool {
    let response = ui
        .interact(rect, id, Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, response.enabled(), label));
    let family = if matches!(kind, ButtonKind::DangerPrimary | ButtonKind::Primary) {
        fonts::named(fonts::SEMIBOLD)
    } else {
        fonts::regular()
    };
    widgets::paint_button_label(ui, rect, &response, label, FontId::new(13.0, family), kind, palette);
    response.clicked()
}

enum ActivityTarget<'a> {
    Session(&'a str),
    Transcript(&'a str),
    None,
}

struct ActivityEntry<'a> {
    id: Id,
    title: Cow<'a, str>,
    detail: Cow<'a, str>,
    live: bool,
    target: ActivityTarget<'a>,
}

#[derive(Clone, Copy)]
enum ActivitySource {
    Session(usize),
    Delegate(usize),
}

/// Invalidated with the session order, worker set, unread state and delegate list. Only the
/// visible rows need elapsed-time formatting; the order does not change on each timer tick.
#[derive(Default)]
pub(super) struct ActivityIndex {
    rows: Vec<ActivitySource>,
    review: usize,
    sorted: bool,
}

impl ActivityIndex {
    fn for_window(app: &App) -> Self {
        let sessions = if app.workers.is_empty() && app.unread.is_empty() {
            &[][..]
        } else {
            &app.sessions
        };
        Self::build(sessions, |id| app.workers.contains_key(id), &app.unread, &app.delegates)
    }

    fn build(
        sessions: &[SessionMeta],
        working: impl Fn(&str) -> bool,
        unread: &std::collections::HashSet<String>,
        delegates: &[barehand_platform::instance_cap::ActiveDelegate],
    ) -> Self {
        let mut index = Self::default();
        for (i, session) in sessions.iter().enumerate() {
            if !working(&session.id) {
                if !unread.contains(&session.id)
                    || delegates
                        .iter()
                        .any(|d| d.progress.session_id.as_deref() == Some(&session.id))
                {
                    continue;
                }
                index.review += 1;
            }
            index.rows.push(ActivitySource::Session(i));
        }
        index.rows.extend(
            delegates
                .iter()
                .enumerate()
                .filter(|(_, delegate)| !delegate.progress.session_id.as_deref().is_some_and(&working))
                .map(|(i, _)| ActivitySource::Delegate(i)),
        );
        index
    }

    fn counts(&self) -> (usize, usize) {
        (self.rows.len() - self.review, self.review)
    }
}

pub(super) fn activity_counts(app: &mut App) -> (usize, usize) {
    if let Some(index) = &app.activity_badges {
        return index.counts();
    }
    app.activity_badges.insert(ActivityIndex::for_window(app)).counts()
}

fn delegate_detail(delegate: &barehand_platform::instance_cap::ActiveDelegate, now: f64, language: Language) -> String {
    use barehand_platform::instance_cap::DelegatePhase;
    let progress = &delegate.progress;
    let phase: Cow<'_, str> = match progress.phase {
        DelegatePhase::Preparing => t(language, "Preparing", "正在准备").into(),
        DelegatePhase::Connecting => t(language, "Connecting", "正在连接").into(),
        DelegatePhase::Working => t(language, "Working", "正在处理").into(),
        DelegatePhase::Thinking => t(language, "Thinking", "正在思考").into(),
        DelegatePhase::Replying => t(language, "Replying", "正在回复").into(),
        DelegatePhase::Tool => format!(
            "{}{}",
            t(language, "Running: ", "正在运行："),
            progress.tool_description
        )
        .into(),
        DelegatePhase::Retrying => {
            let delay = progress.retry_delay_ms / 1000;
            match language {
                Language::English => format!("Retry {} ({delay}s delay)", progress.retry),
                Language::Chinese => format!("第 {} 次重试（等待 {delay} 秒）", progress.retry),
            }
            .into()
        }
        DelegatePhase::Finishing => t(language, "Finishing", "正在收尾").into(),
    };
    let elapsed = (now - delegate.started).max(0.0) as u64;
    let model = if progress.model.is_empty() {
        t(language, "Resolving model", "正在解析模型")
    } else {
        &progress.model
    };
    format!(
        "{phase} · {model} · {}m {:02}s · PID {}",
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

fn activity_entry(app: &App, source: ActivitySource, now: f64) -> ActivityEntry<'_> {
    use barehand_agent::TurnStatus;
    let language = app.cfg.language;
    match source {
        ActivitySource::Session(index) => {
            let session = &app.sessions[index];
            let live = app.workers.contains_key(&session.id);
            let detail = if live {
                if let Some(retry) = app.live.get(&session.id).and_then(|turn| turn.retry.as_ref()) {
                    format!("GUI · {} {}", t(language, "Retry", "重试"), retry.retry).into()
                } else {
                    Cow::Borrowed(t(language, "GUI · Working", "GUI · 正在处理"))
                }
            } else {
                Cow::Borrowed(match app.activity_details.get(&session.id) {
                    Some(TurnStatus::Interrupted) => t(language, "Stopped", "已停止"),
                    Some(TurnStatus::ContextFull) => t(language, "Ran out of context", "上下文已满"),
                    Some(TurnStatus::Refused) => t(language, "Refused", "已拒绝"),
                    Some(TurnStatus::Error) => t(language, "Failed", "失败"),
                    _ if app.manual_unread.contains(&session.id) => t(language, "Marked as unread", "已标为未读"),
                    _ => t(language, "Finished since you looked", "离开后已完成"),
                })
            };
            ActivityEntry {
                id: Id::unique(("activity-session", session.id.as_str())),
                title: if session.title.trim().is_empty() {
                    t(language, "(no title)", "（无标题）").into()
                } else {
                    Cow::Borrowed(&session.title)
                },
                detail,
                live,
                target: ActivityTarget::Session(&session.id),
            }
        }
        ActivitySource::Delegate(index) => {
            let delegate = &app.delegates[index];
            let parent = delegate.progress.parent_id.as_deref();
            let session = parent
                .or(delegate.progress.session_id.as_deref())
                .and_then(|id| app.sessions.iter().find(|session| session.id == id));
            let (title, target) = if let Some(session) = session {
                (
                    Cow::Borrowed(session.title.as_str()),
                    ActivityTarget::Session(&session.id),
                )
            } else if let Some(parent) = parent {
                (
                    Cow::Borrowed(parent),
                    ActivityTarget::Transcript(&delegate.progress.transcript),
                )
            } else if !delegate.progress.transcript.is_empty() {
                (
                    Cow::Owned(delegate_transcript_label(&delegate.progress.transcript)),
                    ActivityTarget::Transcript(&delegate.progress.transcript),
                )
            } else {
                (Cow::Owned(format!("PID {}", delegate.pid)), ActivityTarget::None)
            };
            ActivityEntry {
                id: Id::unique(("activity-delegate", delegate.pid, delegate.started.to_bits())),
                title: format!("{} · {title}", t(language, "Delegate", "委派")).into(),
                detail: delegate_detail(delegate, now, language).into(),
                live: true,
                target,
            }
        }
    }
}

fn draw_activity(app: &mut App, ctx: &Context, screen: Rect) {
    if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, egui::Key::Escape)) {
        app.activity_open = false;
        return;
    }
    let palette = app.palette;
    let suppress = app.overlay_suppress;
    let language = app.cfg.language;
    let now = now_unix();
    let mut index = app
        .activity_badges
        .take()
        .unwrap_or_else(|| ActivityIndex::for_window(app));
    if !index.sorted {
        let key = |source: &ActivitySource| match *source {
            ActivitySource::Session(i) => (app.workers.contains_key(&app.sessions[i].id), app.sessions[i].updated),
            ActivitySource::Delegate(i) => (true, app.delegates[i].started),
        };
        index.rows.sort_by(|a, b| {
            let (a_live, a_time) = key(a);
            let (b_live, b_time) = key(b);
            b_live.cmp(&a_live).then_with(|| b_time.total_cmp(&a_time))
        });
        index.sorted = true;
    }
    let entries = &index.rows;
    if !app.delegates.is_empty() {
        ctx.request_repaint_after(std::time::Duration::from_secs(1));
    }
    let panel_w = SheetLayout::width(screen, 560.0);
    let title = line(
        ctx,
        t(language, "Activity", "活动"),
        FontId::new(15.5, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
    );
    // The title's own line box height, not a nominal 15.5 * 1.4: the list below and the panel
    // height must start exactly where the painted title ends.
    let title_line = title.size().y;
    let empty_line = 13.0 * 1.55;
    let row_height = 46.0;
    let wanted = if entries.is_empty() {
        20.0 + title_line + 10.0 + empty_line + 20.0
    } else {
        20.0 + title_line + 10.0 + entries.len() as f32 * row_height + 20.0
    };
    let panel_h = wanted.min((screen.height() - 32.0).max(0.0));
    let panel = Rect::from_center_size(screen.center(), Vec2::new(panel_w, panel_h));
    let title_top = panel.top() + 20.0;
    let list_rect = Rect::from_min_max(
        Pos2::new(panel.left() + 8.0, title_top + title_line + 10.0),
        Pos2::new(panel.right() - 8.0, panel.bottom() - 20.0),
    );
    let mut close = false;
    let mut open = None;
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
                    t(language, "Nothing needs your attention.", "暂无待处理的活动。"),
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
                            .show_rows(ui, row_height, entries.len(), |ui, range| {
                                let row_width = ui.available_width();
                                for &source in &entries[range] {
                                    let entry = activity_entry(app, source, now);
                                    let (rect, _) =
                                        ui.allocate_exact_size(Vec2::new(row_width, row_height), Sense::hover());
                                    let response = ui.interact(rect, entry.id, Sense::click());
                                    if !ui.is_rect_visible(rect) {
                                        continue;
                                    }
                                    widgets::paint_row(ui, rect, &response, false, palette);
                                    let clicked = response.clicked();
                                    ui.painter().circle_filled(
                                        Pos2::new(rect.left() + 12.0, rect.center().y),
                                        4.0,
                                        if entry.live { palette.violet } else { palette.ok },
                                    );
                                    let text_x = rect.left() + 28.0;
                                    let text_w = (rect.width() - 40.0).max(20.0);
                                    let title = widgets::truncated_line(
                                        ctx,
                                        &entry.title,
                                        FontId::new(13.5, fonts::regular()),
                                        palette.ink,
                                        text_w,
                                    );
                                    let detail = widgets::truncated_line(
                                        ctx,
                                        &entry.detail,
                                        FontId::new(12.0, fonts::regular()),
                                        palette.muted,
                                        text_w,
                                    );
                                    // The pair is one block centred on the row; the tooltip only
                                    // appears when something in it was actually cut off.
                                    let content_h = title.size().y + 2.0 + detail.size().y;
                                    let top = rect.center().y - content_h * 0.5;
                                    if (title.elided || detail.elided) && response.hovered() {
                                        let tooltip = match &entry.target {
                                            ActivityTarget::Transcript(path) => {
                                                format!("{}\n{}\n{path}", entry.title, entry.detail)
                                            }
                                            _ => format!("{}\n{}", entry.title, entry.detail),
                                        };
                                        let _ = response.on_hover_text(tooltip);
                                    }
                                    if clicked {
                                        open = Some(entry.target);
                                    }
                                    let detail_y = top + title.size().y + 2.0;
                                    ui.painter().galley(Pos2::new(text_x, top), title, Color32::PLACEHOLDER);
                                    ui.painter()
                                        .galley(Pos2::new(text_x, detail_y), detail, Color32::PLACEHOLDER);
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
            ActivityTarget::Session(id) => {
                let id = id.to_owned();
                app.open_session(&id);
            }
            ActivityTarget::Transcript(path) => {
                app.workbench.open_file(path.into());
            }
            ActivityTarget::None => {}
        }
        app.activity_open = false;
    } else {
        app.activity_badges = Some(index);
        if close {
            app.activity_open = false;
        }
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
        let working = |id: &str| id == "gui";
        let unread = std::collections::HashSet::from(["gui".into(), "delegated".into(), "done".into()]);
        let index = ActivityIndex::build(&sessions, working, &unread, &delegates);
        let sources = &index.rows;
        assert_eq!(sources.len(), 4);
        assert_eq!(
            index.counts(),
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
                .any(|source| matches!(source, ActivitySource::Delegate(i) if delegates[*i].id == "external"))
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
        let detail = delegate_detail(&delegate, 225.0, Language::English);
        for expected in ["Retry 3", "5s delay", "provider/model", "2m 05s", "PID 42"] {
            assert!(detail.contains(expected), "{detail}");
        }
        delegate.progress.phase = DelegatePhase::Tool;
        delegate.progress.tool_description = "Run tests".into();
        assert!(delegate_detail(&delegate, 225.0, Language::English).contains("Running: Run tests"));
        assert!(delegate_detail(&delegate, 225.0, Language::Chinese).contains("正在运行：Run tests"));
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
    let quick = app.workspace_git_quick(ctx);
    let folder = app.current_folder();
    let project = app
        .current_meta()
        .and_then(|meta| super::display_project_index(meta, &app.cfg.projects))
        .map(|index| app.ui_state.project_label(&app.cfg.projects[index]))
        .or_else(|| app.pending_label())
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
    let effort = choice
        .as_ref()
        .and_then(|choice| {
            let (offered, effort) = app.effort_options(choice);
            effort.map(|effort| super::effort_label(&effort, &offered))
        })
        .unwrap_or_else(|| t(language, "Set by the model", "由模型决定").to_owned());
    let folder_value = folder.unwrap_or_else(|| t(language, "No working folder yet.", "还没有工作文件夹。"));
    let action_label = quick_label(&quick, language);
    let inner_w = SheetLayout::text_width(screen, 540.0);
    let title = line(
        ctx,
        t(language, "Workspace", "工作区"),
        FontId::new(15.5, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
    );
    let title_line = title.size().y;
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
    let git_label = line(
        ctx,
        "Git",
        FontId::new(11.5, fonts::named(fonts::SEMIBOLD)),
        palette.faint,
    );
    let git_label_h = git_label.size().y;
    // A one-line hint and its eventual action button share one row height; the async Git probe
    // resolve therefore does not resize the sheet when the button replaces "Reading the repository…".
    let git_action_h = git_hint.as_ref().map_or(34.0, |hint| hint.size().y.max(34.0));
    let git_height = git_label_h + 6.0 + git_action_h;
    // The labels below already say what each row means; there is no lede to repeat them.
    let content_height = title_line + 10.0 + rows_height + git_height;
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
                    let rows_top = title_top + title_line + 10.0;
                    let git_top = rows_top + rows_height;
                    ui.painter()
                        .galley(Pos2::new(origin.x, title_top), title, Color32::PLACEHOLDER);
                    let mut y = rows_top;
                    for row in &rows {
                        ui.painter()
                            .galley(Pos2::new(origin.x, y), row.label.clone(), Color32::PLACEHOLDER);
                        y += row.label.size().y + 2.0;
                        ui.painter()
                            .galley(Pos2::new(origin.x, y), row.value.clone(), Color32::PLACEHOLDER);
                        y += row.value.size().y + 10.0;
                    }
                    ui.painter()
                        .galley(Pos2::new(origin.x, git_top), git_label.clone(), Color32::PLACEHOLDER);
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
                        if dialog_button(ui, quick_rect, action_label, ButtonKind::Secondary, palette) {
                            start_quick = Some(quick.clone());
                        }
                    }
                },
            );
            if folder.is_some() {
                if dialog_button(ui, layout.buttons[0], explorer_button, ButtonKind::Secondary, palette) {
                    open_explorer = true;
                }
                if dialog_button(ui, layout.buttons[1], &editor_button, ButtonKind::Primary, palette) {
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
                        widgets::scroll_to_me_now(&response, Align::Center);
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
            if dialog_button(ui, cancel_rect, cancel_label, ButtonKind::Secondary, palette) {
                close = true;
            }
            if dialog_button(ui, confirm_rect, confirm_label, ButtonKind::Primary, palette) {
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
    let body_line = 13.0 * 1.55;
    let row_height = 50.0;
    let inner_w = panel_w - 40.0;
    let heading = t(language, "Archived conversations", "已归档的对话");
    let title_text = match &scope {
        Some((name, path)) => format!("{heading} · {}", app.ui_state.project_names.get(path).unwrap_or(name)),
        None => heading.to_owned(),
    };
    let title = widgets::truncated_line(
        ctx,
        &title_text,
        FontId::new(15.5, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
        inner_w,
    );
    // The title's own line box height: the lede and the panel height follow where it ends.
    let title_line = title.size().y;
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
                                    let restore_clicked = dialog_button_with_id(
                                        ui,
                                        restore_rect,
                                        t(language, "Restore", "恢复"),
                                        ButtonKind::Secondary,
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
                                    let when = super::relative_when(now_unix() - session.updated, language);
                                    let detail = format!("{} · {when}", t(language, "Archived", "已归档"));
                                    let detail = widgets::truncated_line(
                                        ctx,
                                        &detail,
                                        FontId::new(12.0, fonts::regular()),
                                        palette.muted,
                                        text_w,
                                    );
                                    // The title and its "Archived · when" line are one block centred
                                    // on the row, not a fixed 8 px drop inside a 50 px row.
                                    let content_h = title.size().y + 2.0 + detail.size().y;
                                    let top = rect.center().y - content_h * 0.5;
                                    // Only a cut title needs the tooltip, and only the title
                                    // region answers for it: hovering Restore must not pop it.
                                    if title.elided {
                                        let title_rect = Rect::from_min_size(
                                            Pos2::new(rect.left() + 10.0, top),
                                            Vec2::new(text_w, title.size().y),
                                        );
                                        ui.interact(
                                            title_rect,
                                            Id::unique(("archived-title", session.id.as_str())),
                                            Sense::hover(),
                                        )
                                        .on_hover_text(&session.title);
                                    }
                                    let detail_top = top + title.size().y + 2.0;
                                    ui.painter().galley(
                                        Pos2::new(rect.left() + 10.0, top),
                                        title,
                                        Color32::PLACEHOLDER,
                                    );
                                    ui.painter().galley(
                                        Pos2::new(rect.left() + 10.0, detail_top),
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
                matches!(entry, MenuEntry::Item { label, .. } if label == wanted)
                    .then_some(*icon)
                    .flatten()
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
    fn a_sheet_without_buttons_centres_its_body_between_equal_gaps() {
        let ctx = Context::default();
        fonts::install(&ctx);
        let mut output = ctx.run_ui(Default::default(), |_| {
            let screen = Rect::from_min_size(Pos2::new(35.0, 60.0), Vec2::new(720.0, 500.0));
            let content = 120.0;
            let sheet = SheetLayout::new(&ctx, screen, 560.0, content, &[]);
            let above = sheet.body.top() - sheet.panel.top();
            let below = sheet.panel.bottom() - sheet.body.bottom();
            assert!((above - below).abs() < 0.01, "top {above} vs bottom {below}");
            assert!(
                (above - 20.0).abs() < 0.01,
                "a buttonless sheet keeps only its 20 px inset"
            );
            assert!(sheet.buttons.is_empty());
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

    #[test]
    fn a_sheet_backdrop_and_panel_ease_in_on_one_entrance_clock() {
        let ctx = Context::default();
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, true);
        let palette = Palette::light();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 640.0));
        let panel = Rect::from_center_size(screen.center(), Vec2::new(420.0, 240.0));
        let name = "sheet-pop-test";
        let run = |time: f64| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    predicted_dt: 1.0 / 60.0,
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    // The sheet's whole-layer fade uses the same `overlay-enter` id the backdrop
                    // resolves; the interaction id differs.
                    let fade_id = if name == "sheet-pop-test" {
                        Id::unique(("overlay-enter", "sheet-pop-test-area"))
                    } else {
                        Id::unique(("overlay-enter", name))
                    };
                    ui.multiply_opacity(barehand_ui::motion::appear(ui.ctx(), fade_id));
                    let _backdrop = sheet_backdrop(ui, screen, name);
                    let pop = SheetPop::begin(ui, "sheet-pop-test-area");
                    ui.painter().rect_filled(panel, 12.0, palette.raised);
                    pop.dialog(ui, panel.center());
                },
            );
            output.textures_delta.clear();
            output.shapes
        };
        // Collect the alpha of every painted full-window rectangle from the nested shape tree.
        fn dims(shapes: &[egui::epaint::ClippedShape]) -> Vec<u8> {
            fn collect(shape: &egui::Shape, out: &mut Vec<u8>) {
                match shape {
                    egui::Shape::Rect(rect) if rect.rect.width() >= 900.0 && rect.rect.height() >= 640.0 => {
                        out.push(rect.fill.a());
                    }
                    egui::Shape::Vec(items) => {
                        for item in items {
                            collect(item, out);
                        }
                    }
                    _ => {}
                }
            }
            let mut out = Vec::new();
            for clipped in shapes {
                collect(&clipped.shape, &mut out);
            }
            out
        }
        // First painted frame: the backdrop starts from nothing instead of dimming at full
        // strength, and the panel arrives through the same clock.
        let _ = run(0.0);
        let first = run(1.0 / 60.0);
        let alphas = dims(&first);
        assert!(!alphas.is_empty(), "backdrop painted on the first frame");
        assert!(
            alphas.iter().all(|alpha| *alpha < 102),
            "backdrop eases in instead of dimming fully on frame 0: {alphas:?}"
        );
        let settled = run(5.0);
        let alphas = dims(&settled);
        assert!(!alphas.is_empty(), "backdrop stays painted");
        assert!(
            alphas.iter().all(|alpha| *alpha == 102),
            "settled backdrop is the shared 102 alpha: {alphas:?}"
        );
        // The backdrop and the sheet share one entrance: the same `overlay-enter` id resolves to
        // the same opacity for both the fade and the backdrop dim.
        let one = barehand_ui::motion::appear(&ctx, Id::unique(("overlay-enter", "sheet-pop-test-area")));
        assert_eq!(one, 1.0, "settled entrance is at rest");
    }
}
