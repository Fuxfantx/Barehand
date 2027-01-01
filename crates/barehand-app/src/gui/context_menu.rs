//! The shared context-menu surface.
//!
//! FreeHand's `popMenu` is the reference: one raised panel, 30 px rows, 7 px
//! hover washes and a short shortcut column. Icons follow Apple's menu guidance:
//! a group of rows carries an icon on every row or on none, an icon is used only
//! where one clearly represents the command (the standard editing commands and
//! the app's own actions have one; "Select all" does not), and an unavailable
//! command stays in the menu, dimmed.

use barehand_core::config::Language;
use barehand_ui::fonts;
use barehand_ui::icons::IconCache;
use barehand_ui::theme::{self, Palette};
use barehand_ui::widgets::{self, line, paint_label, truncated_line, wash};
use egui::{Context, CursorIcon, FontId, Id, Key, Modifiers, Order, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, Vec2};

use super::conversation::{BranchRequest, WorkKey};
use super::i18n::t;
use super::markdown::LinkTarget;

pub(super) fn area_id() -> Id {
    Id::unique("context-menu-area")
}

const ROW_HEIGHT: f32 = 32.0;
const PANEL_RADIUS: f32 = theme::MENU_RADIUS as f32;
const ITEM_INSET: f32 = theme::MENU_INSET;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditAction {
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    PasteGo,
    SelectAll,
}

/// An action chosen from a context menu. The shell interprets these because most need
/// conversation state that would otherwise be cloned into every menu.
#[derive(Debug)]
pub enum ContextAction {
    PreviewImage(Box<super::attachments::ImageSource>),
    CopyImage(Box<super::attachments::ImageSource>),
    CopySelectedOr(String),
    Copy(String),
    CopyPath(std::path::PathBuf),
    RenameCurrent,
    Address(Id, EditAction),
    Page(barehand_platform::webview::PageCommand),
    ComposerUndo,
    ComposerRedo,
    ComposerCut,
    ComposerCopy,
    ComposerPaste,
    ComposerSelectAll,
    ToggleWork(WorkKey),
    AttachFiles,
    PickModel,
    MinimizeWindow,
    ToggleMaximizeWindow,
    CloseWindow,
    CiteInComposer(String),
    ClearTextSelection,
    OpenInWorkbench(String),
    AllowPreview(std::path::PathBuf),
    ShowInFiles(std::path::PathBuf),
    OpenLinkExternal(LinkTarget),
    RevealFileLocation { path: std::path::PathBuf, explicit: bool },
    Branch(BranchRequest),
    Retry(f64),
    RewindTo { user_index: u32 },
}

/// One actionable row.
#[derive(Debug)]
pub struct ContextItem {
    pub label: String,
    pub icon: Option<&'static str>,
    pub shortcut: Option<String>,
    pub action: Option<ContextAction>,
    pub danger: bool,
}

/// Rows are either commands or thin separators.
#[derive(Debug)]
pub enum ContextRow {
    Separator,
    Item(ContextItem),
}

/// The menu that is currently open.
#[derive(Debug)]
pub struct ContextMenu {
    pub anchor: Pos2,
    pub heading: Option<String>,
    pub rows: Vec<ContextRow>,
    selected: Option<usize>,
    keyboard_selection: bool,
    pub panel: Rect,
    pub editor: Option<Id>,
    pub page_input: Option<barehand_platform::webview::PageMenuInput>,
    /// The menu describes a text selection rather than the item under the pointer.
    pub selection: bool,
}

impl ContextMenu {
    pub(super) fn image(anchor: Pos2, language: Language, image: super::attachments::ImageSource) -> Self {
        let mut menu = Self::new(anchor);
        menu.heading = Some(t(language, "Image", "图片").into());
        menu.item(
            t(language, "Preview image", "预览图片"),
            Some("image"),
            None,
            ContextAction::PreviewImage(Box::new(image.clone())),
        );
        menu.item(
            t(language, "Copy image", "复制图片"),
            Some("copy"),
            None,
            ContextAction::CopyImage(Box::new(image.clone())),
        );
        let path = match image {
            super::attachments::ImageSource::Reply(reply) => reply.source,
            super::attachments::ImageSource::Path(path) => path,
            super::attachments::ImageSource::Bytes(_) => return menu,
        };
        menu.item(
            t(language, "Copy image source", "复制图片来源"),
            None,
            None,
            ContextAction::Copy(path.to_string_lossy().into_owned()),
        );
        menu
    }

    pub fn new(anchor: Pos2) -> Self {
        Self {
            anchor,
            heading: None,
            rows: Vec::new(),
            selected: None,
            keyboard_selection: false,
            panel: Rect::NOTHING,
            editor: None,
            page_input: None,
            selection: false,
        }
    }

    pub fn selection(language: Language, anchor: Pos2) -> Self {
        let mut menu = Self::new(anchor);
        menu.selection = true;
        menu.heading = Some(t(language, "Selection", "选区").to_owned());
        menu
    }

    pub fn item(
        &mut self,
        label: impl Into<String>,
        icon: Option<&'static str>,
        shortcut: impl Into<Option<String>>,
        action: ContextAction,
    ) -> &mut Self {
        self.command(label, icon, shortcut, Some(action))
    }

    pub fn disabled(
        &mut self,
        label: impl Into<String>,
        icon: Option<&'static str>,
        shortcut: impl Into<Option<String>>,
    ) -> &mut Self {
        self.command(label, icon, shortcut, None)
    }

    pub fn command(
        &mut self,
        label: impl Into<String>,
        icon: Option<&'static str>,
        shortcut: impl Into<Option<String>>,
        action: Option<ContextAction>,
    ) -> &mut Self {
        self.rows.push(ContextRow::Item(ContextItem {
            label: label.into(),
            icon,
            shortcut: shortcut.into(),
            action,
            danger: false,
        }));
        self
    }

    pub fn edit(&mut self, language: Language, edit: EditAction, action: Option<ContextAction>) {
        use EditAction::*;
        let (label, icon, key) = match edit {
            Undo => (t(language, "Undo", "撤销"), Some("undo"), Some("Ctrl+Z")),
            Redo => (t(language, "Redo", "重做"), Some("redo"), Some("Ctrl+Y")),
            Cut => (t(language, "Cut", "剪切"), Some("cut"), Some("Ctrl+X")),
            Copy => (t(language, "Copy", "复制"), Some("copy"), Some("Ctrl+C")),
            Paste => (t(language, "Paste", "粘贴"), Some("paste"), Some("Ctrl+V")),
            PasteGo => (t(language, "Paste and go", "粘贴并转到"), None, None),
            SelectAll => (t(language, "Select all", "全选"), None, Some("Ctrl+A")),
        };
        if matches!(edit, Cut | SelectAll) && !self.rows.is_empty() {
            self.separator();
        }
        self.command(label, icon, key.map(str::to_owned), action);
    }

    pub fn cite(&mut self, language: Language, text: String) {
        self.item(
            t(language, "Cite in Composer", "引用到输入框"),
            Some("quote"),
            None,
            ContextAction::CiteInComposer(text),
        );
    }

    pub fn open_in_workbench(&mut self, language: Language, url: String) {
        self.item(
            super::preview::open_label(language),
            Some("globe"),
            None,
            ContextAction::OpenInWorkbench(url),
        );
    }

    pub fn open_in_browser(&mut self, language: Language, url: String) {
        self.item(
            t(language, "Open in browser", "在浏览器中打开"),
            Some("external"),
            None,
            ContextAction::OpenLinkExternal(LinkTarget::Web(url)),
        );
    }

    pub fn danger(
        &mut self,
        label: impl Into<String>,
        icon: Option<&'static str>,
        shortcut: impl Into<Option<String>>,
        action: ContextAction,
    ) -> &mut Self {
        self.rows.push(ContextRow::Item(ContextItem {
            label: label.into(),
            icon,
            shortcut: shortcut.into(),
            action: Some(action),
            danger: true,
        }));
        self
    }

    pub fn separator(&mut self) -> &mut Self {
        self.rows.push(ContextRow::Separator);
        self
    }

    fn first_enabled(&self) -> Option<usize> {
        self.rows
            .iter()
            .position(|row| matches!(row, ContextRow::Item(item) if item.action.is_some()))
    }

    fn next_enabled(&self, from: Option<usize>, direction: i32) -> Option<usize> {
        let len = self.rows.len();
        if len == 0 {
            return None;
        }
        let start = from.unwrap_or(if direction > 0 { len - 1 } else { 0 });
        for step in 1..=len {
            let index = if direction > 0 {
                (start + step) % len
            } else {
                (start + len - step % len) % len
            };
            if let Some(ContextRow::Item(item)) = self.rows.get(index)
                && item.action.is_some()
            {
                return Some(index);
            }
        }
        None
    }
}

/// The result of one frame of menu drawing.
pub struct Outcome {
    pub action: Option<ContextAction>,
    pub close: bool,
}

/// A menu owns a viewport, not a document-sized foreground hit region. Use the same inner
/// geometry for the context and project menus, including the OS scrollbar preference.
pub(super) fn menu_rows(ui: &mut Ui, panel: Rect, id: Id, draw: impl FnOnce(&mut Ui)) {
    let body = panel.shrink(ITEM_INSET);
    if !body.is_positive() {
        return;
    }
    let mut list = ui.new_child(
        egui::UiBuilder::new()
            .scope_id(id)
            .max_rect(body)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    list.set_clip_rect(body.intersect(ui.clip_rect()));
    list.spacing_mut().item_spacing.y = 0.0;
    egui::ScrollArea::vertical()
        .id_salt(id)
        .min_scrolled_height(0.0)
        .auto_shrink([false, false])
        .scroll_bar_visibility(widgets::scroll_bar_visibility(ui.ctx()))
        .show(&mut list, draw);
}

pub(super) struct MenuLabel<'a> {
    pub text: &'a str,
    pub icon: Option<&'static str>,
    pub shortcut: Option<&'a str>,
    pub danger: bool,
    pub disabled: bool,
}

impl MenuLabel<'_> {
    pub(super) fn paint(
        self,
        ui: &Ui,
        response: &egui::Response,
        selected: bool,
        icons: &mut IconCache,
        palette: Palette,
    ) {
        let rect = response.rect;
        if !ui.is_rect_visible(rect) {
            return;
        }
        let painter = ui.painter();
        let ctx = ui.ctx();
        let emphasis = barehand_ui::motion::row_hover(ctx, response.id.with("highlight"), !self.disabled && selected);
        wash(
            painter,
            rect,
            theme::MENU_ITEM_RADIUS,
            palette.hover.gamma_multiply(emphasis),
        );
        let color = |base: egui::Color32, alpha| {
            if self.disabled {
                base.gamma_multiply(alpha)
            } else if self.danger {
                palette.red
            } else {
                base
            }
        };
        if let Some(icon) = self.icon {
            icons.paint_optical(
                ctx,
                painter,
                icon,
                Rect::from_center_size(Pos2::new(rect.left() + 18.0, rect.center().y), Vec2::splat(15.0)),
                color(palette.muted, 0.45),
            );
        }
        let left = rect.left() + 36.0;
        let mut right = rect.right() - 10.0;
        if let Some(text) = self.shortcut.filter(|s| !s.is_empty() && right - left >= 72.0) {
            let shortcut = truncated_line(
                ctx,
                text,
                FontId::new(11.0, fonts::named(fonts::MONO)),
                palette.faint.gamma_multiply(if self.disabled { 0.4 } else { 1.0 }),
                (rect.width() * 0.45).min(right - left - 48.0),
            );
            right -= shortcut.size().x;
            paint_label(painter, right, rect.center().y, shortcut);
            right -= 12.0;
        }
        widgets::paint_weighted_label(
            painter,
            Rect::from_min_max(Pos2::new(left, rect.top()), Pos2::new(right, rect.bottom())),
            self.text,
            13.0,
            egui::Align::Min,
            color(palette.ink, 0.35),
            0.0,
        );
    }
}

/// Draw `menu` over the UI. `suppress` is set on the frame the menu opened, so the same
/// right click that opened it cannot also dismiss it through the backdrop.
pub fn draw(
    ctx: &Context,
    screen: Rect,
    menu: &mut ContextMenu,
    palette: Palette,
    icons: &mut IconCache,
    suppress: bool,
) -> Outcome {
    let label_font = FontId::new(13.0, fonts::regular());
    let shortcut_font = FontId::new(11.0, fonts::named(fonts::MONO));

    let label_width = menu
        .rows
        .iter()
        .filter_map(|row| match row {
            ContextRow::Item(item) => Some(line(ctx, &item.label, label_font.clone(), palette.ink).size().x),
            ContextRow::Separator => None,
        })
        .fold(0.0_f32, f32::max);
    let shortcut_width = menu
        .rows
        .iter()
        .filter_map(|row| match row {
            ContextRow::Item(item) => item
                .shortcut
                .as_ref()
                .map(|shortcut| line(ctx, shortcut, shortcut_font.clone(), palette.muted).size().x),
            ContextRow::Separator => None,
        })
        .fold(0.0_f32, f32::max);
    let heading_width = menu
        .heading
        .as_deref()
        .map(|heading| {
            line(ctx, heading, FontId::new(11.5, fonts::regular()), palette.faint)
                .size()
                .x
        })
        .unwrap_or(0.0);
    let width = (36.0 + label_width + shortcut_width + 32.0)
        .max(heading_width + 24.0)
        .clamp(220.0, 316.0)
        .min((screen.width() - 16.0).max(1.0));

    let mut height = 2.0 * ITEM_INSET + if menu.heading.is_some() { 22.0 } else { 0.0 };
    for row in &menu.rows {
        height += match row {
            ContextRow::Separator => 9.0,
            ContextRow::Item(_) => ROW_HEIGHT,
        };
    }

    let mut left = menu.anchor.x + 2.0;
    if left + width > screen.right() - 8.0 {
        left = menu.anchor.x - width - 2.0;
    }
    let mut top = menu.anchor.y + 6.0;
    if top + height > screen.bottom() - 8.0 {
        top = menu.anchor.y - height - 6.0;
    }
    let panel = super::dropdown::constrain_to_screen(
        Rect::from_min_size(Pos2::new(left, top), Vec2::new(width, height)),
        screen,
    );
    let opening = menu.panel == Rect::NOTHING;
    menu.panel = panel;

    use barehand_platform::webview::PageMenuKey;
    let page_key = menu.page_input.as_ref().and_then(|input| input.poll());
    if page_key.is_some() {
        ctx.request_repaint();
    }
    if page_key == Some(PageMenuKey::Dismiss)
        || ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape))
        || ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Tab))
    {
        return Outcome {
            action: None,
            close: true,
        };
    }

    let down = page_key == Some(PageMenuKey::Down)
        || ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::ArrowDown));
    let up =
        page_key == Some(PageMenuKey::Up) || ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::ArrowUp));
    let home =
        page_key == Some(PageMenuKey::Home) || ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Home));
    let end = page_key == Some(PageMenuKey::End) || ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::End));
    let keyboard_nav = down || up || home || end;
    // Only keyboard navigation owns a persistent selection. In pointer mode a separator,
    // disabled row or the backdrop must leave no item highlighted or actionable by Enter.
    let (pointer, moved) = ctx.input(|input| (input.pointer.hover_pos(), input.pointer.delta() != Vec2::ZERO));
    menu.keyboard_selection = keyboard_nav || (menu.keyboard_selection && !moved);
    let hover_items = !menu.keyboard_selection && pointer.is_some_and(|p| panel.contains(p));
    if !menu.keyboard_selection {
        menu.selected = None;
    }
    if down {
        menu.selected = menu.next_enabled(menu.selected, 1);
    }
    if up {
        menu.selected = menu.next_enabled(menu.selected, -1);
    }
    if home {
        menu.selected = menu.first_enabled();
    }
    if end {
        menu.selected = menu.next_enabled(None, -1);
    }
    let enter =
        page_key == Some(PageMenuKey::Enter) || ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter));

    let mut outcome = Outcome {
        action: None,
        close: false,
    };
    egui::Area::new(area_id())
        .fade_in(false)
        .order(Order::Foreground)
        .fixed_pos(screen.min)
        .default_size(screen.size())
        .constrain(false)
        .interactable(true)
        .show(ctx, |ui| {
            ui.multiply_opacity(barehand_ui::motion::appear(ctx, Id::unique("context-menu-enter")));
            ui.set_min_size(screen.size());
            ui.set_clip_rect(screen);
            let painter = ui.painter().clone();
            let backdrop = ui.interact(screen, Id::unique("context-menu-backdrop"), Sense::click());
            let mark = barehand_ui::motion::mark(ctx, ui.layer_id());

            painter.add(barehand_ui::theme::popup_shadow(palette.dark).as_shape(panel, PANEL_RADIUS));
            painter.rect_filled(panel, PANEL_RADIUS, palette.raised);
            painter.rect_stroke(panel, PANEL_RADIUS, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
            let _ = ui.interact(panel, Id::unique("context-menu-panel"), Sense::click());

            menu_rows(ui, panel, Id::unique("context-menu-list"), |ui| {
                if opening && !keyboard_nav {
                    ui.scroll_to_cursor_animation(Some(egui::Align::Min), egui::style::ScrollAnimation::none());
                }
                if let Some(heading) = &menu.heading {
                    let (_, row) = ui.allocate_space(Vec2::new(ui.available_width(), 22.0));
                    widgets::paint_weighted_label(
                        ui.painter(),
                        row.shrink2(Vec2::new(7.0, 0.0)),
                        heading,
                        11.5,
                        egui::Align::Min,
                        palette.faint,
                        0.0,
                    );
                }
                for (index, row) in menu.rows.iter_mut().enumerate() {
                    let ContextRow::Item(item) = row else {
                        super::dropdown::menu_separator(ui, palette);
                        continue;
                    };
                    let (_, rect) = ui.allocate_space(Vec2::new(ui.available_width(), ROW_HEIGHT));
                    let response = ui.interact(rect, Id::unique(("context-menu-item", index)), Sense::click());
                    if hover_items && item.action.is_some() && response.hovered() {
                        menu.selected = Some(index);
                    }
                    let selected = menu.selected == Some(index);
                    if keyboard_nav && selected {
                        response.scroll_to_me_animation(None, egui::style::ScrollAnimation::none());
                    }
                    MenuLabel {
                        text: &item.label,
                        icon: item.icon,
                        shortcut: item.shortcut.as_deref(),
                        disabled: item.action.is_none(),
                        danger: item.danger,
                    }
                    .paint(ui, &response, selected, icons, palette);
                    if item.action.is_some() {
                        if response.clicked_by(egui::PointerButton::Primary) || (enter && selected) {
                            outcome.action = item.action.take();
                            outcome.close = true;
                        }
                        response.on_hover_cursor(CursorIcon::PointingHand);
                    }
                }
            });

            if !suppress
                && backdrop.clicked_by(egui::PointerButton::Primary)
                && !ctx
                    .pointer_interact_pos()
                    .is_some_and(|position| panel.contains(position))
            {
                outcome.close = true;
            }
            barehand_ui::motion::Entrance::swift(Id::unique("context-menu-enter")).pop(
                ctx,
                ui.layer_id(),
                mark,
                menu.anchor,
            );
        });
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaving_an_item_clears_pointer_selection_but_a_stationary_pointer_respects_the_keyboard() {
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        barehand_ui::motion::set_enabled(&ctx, false);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 480.0));
        let mut menu = ContextMenu::new(Pos2::new(50.0, 50.0));
        menu.item("One", None, None, ContextAction::Copy("one".into()))
            .disabled("Unavailable", None, None)
            .item("Two", None, None, ContextAction::Copy("two".into()));
        let mut icons = IconCache::new();
        let mut frame = |events| {
            let mut action = None;
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |_| {
                    action = draw(&ctx, screen, &mut menu, Palette::light(), &mut icons, false).action;
                },
            )
            .drop_without_applying_deltas();
            (menu.selected, action)
        };
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        let point = |i: usize| {
            egui::Event::PointerMoved(
                ctx.read_response(Id::unique(("context-menu-item", i)))
                    .unwrap()
                    .rect
                    .center(),
            )
        };
        frame(vec![]);
        frame(vec![]);
        assert_eq!(frame(vec![point(0)]).0, Some(0));
        assert_eq!(frame(vec![key(Key::ArrowDown)]).0, Some(2));
        assert_eq!(frame(vec![]).0, Some(2));
        assert_eq!(frame(vec![point(1)]).0, None);
        assert_eq!(frame(vec![point(2)]).0, Some(2));
        assert!(matches!(
            frame(vec![egui::Event::PointerMoved(Pos2::ZERO), key(Key::Enter)]),
            (None, None)
        ));
        assert_eq!(frame(vec![point(0)]).0, Some(0));
        assert_eq!(frame(vec![egui::Event::PointerGone]).0, None);
    }

    #[test]
    fn short_menu_scrolls_to_enabled_commands_and_clips_the_rest() {
        let ctx = Context::default();
        barehand_ui::install(&ctx, true);
        barehand_ui::motion::set_enabled(&ctx, false);
        widgets::set_always_show_scrollbars(&ctx, true);
        let screen = Rect::from_min_size(Pos2::new(105.0, 87.0), Vec2::new(202.0, 152.0));
        let mut menu = ContextMenu::new(screen.right_bottom());
        menu.heading = Some("Context".into());
        for index in 0..15 {
            let label = format!("Command {index}");
            menu.item(label.clone(), None, None, ContextAction::Copy(label));
        }
        menu.separator().disabled("Disabled", None, None);
        let mut icons = IconCache::new();
        let mut frame = |key: Option<Key>| {
            let mut action = None;
            let mut first_and_last = [false; 2];
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events: key
                        .into_iter()
                        .map(|key| egui::Event::Key {
                            key,
                            physical_key: None,
                            pressed: true,
                            repeat: false,
                            modifiers: Modifiers::NONE,
                        })
                        .collect(),
                    ..Default::default()
                },
                |_| {
                    action = draw(&ctx, screen, &mut menu, Palette::dark(), &mut icons, false).action;
                    // Inspect the current pass before egui swaps its widget buffers.
                    first_and_last = [0usize, 14].map(|index| {
                        ctx.read_response(Id::unique(("context-menu-item", index)))
                            .is_some_and(|row| row.interact_rect.contains(row.rect.center()))
                    });
                },
            );
            output.textures_delta.clear();
            assert!(screen.shrink(7.5).contains_rect(menu.panel));
            for shape in output.shapes {
                if matches!(shape.shape, egui::Shape::Text(_)) {
                    assert!(menu.panel.contains_rect(shape.clip_rect));
                }
            }
            (action, menu.selected, first_and_last)
        };
        frame(None);
        assert_eq!(frame(None).2, [true, false]);
        assert_eq!(frame(Some(Key::End)).1, Some(14));
        assert_eq!(frame(None).2, [false, true]);
        assert!(matches!(frame(Some(Key::Enter)).0, Some(ContextAction::Copy(s)) if s == "Command 14"));
    }

    #[test]
    fn painted_menu_columns_keep_a_gap_and_share_one_midline() {
        for palette in [Palette::light(), Palette::dark()] {
            for width in [240.0, 420.0, 1120.0] {
                let ctx = Context::default();
                barehand_ui::install(&ctx, palette.dark);
                barehand_ui::motion::set_enabled(&ctx, false);
                let screen = Rect::from_min_size(Pos2::new(80.0, 60.0), Vec2::new(width, 600.0));
                let mut menu = ContextMenu::new(screen.center());
                menu.heading = Some("Context".into());
                menu.item(
                    "Copy a very long mixed 中文 label that must not touch its shortcut",
                    None,
                    Some("Ctrl+Shift+C".into()),
                    ContextAction::Copy("fixture".into()),
                );
                let mut icons = IconCache::new();
                let mut checked = false;
                for frame in 0..3 {
                    let mut output = ctx.run_ui(
                        egui::RawInput {
                            time: Some(frame as f64 * 0.02),
                            screen_rect: Some(screen),
                            ..Default::default()
                        },
                        |_| {
                            draw(&ctx, screen, &mut menu, palette, &mut icons, true);
                        },
                    );
                    let mut words = Vec::new();
                    let mut centers = Vec::new();
                    let atlas = ctx.fonts(|fonts| fonts.image());
                    for shape in &output.shapes {
                        if let egui::Shape::Text(text) = &shape.shape
                            && text.galley.job.text != "Context"
                        {
                            words.push(barehand_ui::widgets::ink_bounds(&text.galley).translate(text.pos.to_vec2()));
                            centers.push(crate::test_support::text_body(text, &atlas, 1.0).center().y);
                        }
                    }
                    output.textures_delta.clear();
                    if words.len() == 2 {
                        words.sort_by(|a, b| a.left().total_cmp(&b.left()));
                        assert!(words[0].right() + 8.0 <= words[1].left(), "{words:?}");
                        assert!((centers[0] - centers[1]).abs() <= 1.0, "{centers:?}");
                        assert!(screen.contains_rect(menu.panel));
                        checked = true;
                    }
                }
                assert!(checked, "menu text was not painted");
            }
        }
    }

    #[test]
    fn selection_menu_carries_the_standard_context_menu_heading() {
        use barehand_core::config::Language;
        for (language, expected) in [(Language::English, "Selection"), (Language::Chinese, "选区")] {
            let menu = ContextMenu::selection(language, Pos2::new(100.0, 100.0));
            assert!(menu.selection);
            assert_eq!(menu.heading.as_deref(), Some(expected));

            let mut reply = ContextMenu::new(Pos2::new(100.0, 100.0));
            reply.heading = Some("Reply".into());
            // Both go through the identical `menu.heading` field and draw path.

            let ctx = Context::default();
            barehand_ui::install(&ctx, false);
            barehand_ui::motion::set_enabled(&ctx, false);
            let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0));
            let mut icons = IconCache::new();
            let mut m = menu;
            let mut heading_texts = Vec::new();
            for frame in 0..2 {
                let mut out = ctx.run_ui(
                    egui::RawInput {
                        time: Some(frame as f64 * 0.02),
                        screen_rect: Some(screen),
                        ..Default::default()
                    },
                    |_| {
                        draw(&ctx, screen, &mut m, Palette::light(), &mut icons, true);
                    },
                );
                if frame == 1 {
                    for shape in &out.shapes {
                        if let egui::Shape::Text(t) = &shape.shape
                            && t.galley.job.text == expected
                        {
                            heading_texts.push((t.galley.job.text.clone(), t.galley.size().y));
                        }
                    }
                }
                out.textures_delta.clear();
            }
            assert_eq!(
                heading_texts.len(),
                1,
                "selection heading should paint once: {heading_texts:?}"
            );
            assert!((heading_texts[0].1 - 15.4).abs() < 2.0, "11.5pt regular caption height");
        }
    }

    #[test]
    fn painted_item_icons_use_optical_bounds_on_the_label_midline() {
        for palette in [Palette::light(), Palette::dark()] {
            let ctx = Context::default();
            barehand_ui::install(&ctx, palette.dark);
            barehand_ui::motion::set_enabled(&ctx, false);
            let screen = Rect::from_min_size(Pos2::new(80.0, 60.0), Vec2::new(320.0, 400.0));
            let mut menu = ContextMenu::new(screen.center());
            menu.item(
                "Unread",
                Some("unread"),
                Some("Ctrl+U".into()),
                ContextAction::Copy("fixture".into()),
            );
            let mut icons = IconCache::new();
            let mut checked = false;
            for frame in 0..3 {
                let probe = frame == 2;
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        time: Some(frame as f64 * 0.02),
                        screen_rect: Some(screen),
                        ..Default::default()
                    },
                    |_| {
                        draw(&ctx, screen, &mut menu, palette, &mut icons, true);
                        if probe {
                            let row = Rect::from_min_size(
                                Pos2::new(menu.panel.left() + 5.0, menu.panel.top() + 5.0),
                                Vec2::new(menu.panel.width() - 10.0, ROW_HEIGHT),
                            );
                            let nominal =
                                Rect::from_center_size(Pos2::new(row.left() + 18.0, row.center().y), Vec2::splat(15.0));
                            let painter =
                                ctx.layer_painter(egui::LayerId::new(Order::Foreground, Id::unique("icon-probe")));
                            icons.paint_optical(&ctx, &painter, "unread", nominal, palette.muted);
                        }
                    },
                );
                if probe {
                    let row = Rect::from_min_size(
                        Pos2::new(menu.panel.left() + 5.0, menu.panel.top() + 5.0),
                        Vec2::new(menu.panel.width() - 10.0, ROW_HEIGHT),
                    );
                    let mut images = Vec::new();
                    let atlas = ctx.fonts(|fonts| fonts.image());
                    let mut text_centers = Vec::new();
                    for shape in &output.shapes {
                        let bounds = shape.shape.visual_bounding_rect();
                        if matches!(&shape.shape, egui::Shape::Mesh(_))
                            && (bounds.width() - 15.0).abs() < 0.01
                            && (bounds.height() - 15.0).abs() < 0.01
                        {
                            images.push(bounds);
                        } else if let egui::Shape::Text(text) = &shape.shape {
                            text_centers.push(crate::test_support::text_body(text, &atlas, 1.0).center().y);
                        }
                    }
                    assert_eq!(images.len(), 2, "{images:?}");
                    assert!(
                        images[0].min.distance(images[1].min) < 0.01,
                        "the row icon must be drawn with paint_optical: {images:?}"
                    );
                    assert!(!text_centers.is_empty());
                    for center in text_centers {
                        assert!(
                            (center - row.center().y).abs() <= 0.51,
                            "label midline {center} does not match the icon row axis {}",
                            row.center().y
                        );
                    }
                    checked = true;
                }
                output.textures_delta.clear();
            }
            assert!(checked, "the icon row was not painted");
        }
    }
}
