//! Local files and temporary browsing in the workbench; only the two most recently used pages stay live.
//! Tab metadata is bounded and session-local. WebView2 remains the system browser engine.

use std::collections::VecDeque;
use std::io::Cursor;
use std::net::{IpAddr, Ipv6Addr};
use std::path::Path;
use std::sync::Arc;

use barehand_core::config::Language;
use barehand_platform::webview::{
    MAX_BROWSER_TABS, MAX_FAVICON_BYTES, MAX_URL_BYTES as MAX_ADDRESS_BYTES, PreviewAction, PreviewShortcut,
    PreviewSnapshot, browser_uri,
};
use barehand_ui::icons::IconCache;
use barehand_ui::theme::Palette;
use barehand_ui::widgets::ButtonKind;
use barehand_ui::{fonts, motion, theme, widgets};
use egui::{Color32, Context, FontId, Id, Pos2, Rect, Sense, Stroke, StrokeKind, TextureHandle, Ui, Vec2};

use super::{PreviewSurface, background, i18n::t};

const MAX_SAVED_SESSIONS: usize = 8;
const MAX_FAVICON_EDGE: u32 = 1024;
const MAX_FAVICON_ALLOC: u64 = 8 * 1024 * 1024;

/// Shared compact treatment for Workbench-owned single-line fields: the Files filter and this
/// address field, mirrored by the Git fields. The height includes the hairline on both sides.
pub(super) const WORKBENCH_FIELD_HEIGHT: f32 = 30.0;
pub(super) const WORKBENCH_FIELD_RADIUS: u8 = 10;
pub(super) const WORKBENCH_FIELD_INSET_X: f32 = 12.0;

#[derive(Default)]
struct BrowserTab {
    id: u64,
    address: String,
    url: Option<String>,
    title: String,
    generation: u64,
    action: PreviewAction,
    back: bool,
    forward: bool,
    dirty_address: bool,
    error: Option<String>,
    /// The last favicon input considered, including bytes that failed to decode, so a bad
    /// favicon is not decoded again on every snapshot update.
    favicon_bytes: Option<Arc<[u8]>>,
    decoding: background::Slot<Option<egui::ColorImage>>,
    favicon: Option<TextureHandle>,
}

impl BrowserTab {
    fn clear_favicon(&mut self) {
        self.decoding = background::Slot::empty();
        self.favicon_bytes = None;
        self.favicon = None;
    }

    fn navigate(&mut self, language: Language) {
        let input = if self.address.trim().is_empty() {
            "localhost:3000"
        } else {
            &self.address
        };
        self.apply_address(preview_url(input, language));
    }

    /// Navigate to an explicit address, replacing any unsubmitted address draft. The local-server
    /// shortcut must not pick up whatever the person half-typed in the address field.
    fn navigate_to(&mut self, input: &str, language: Language) {
        self.apply_address(preview_url(input, language));
    }

    fn apply_address(&mut self, address: Result<String, String>) {
        match address {
            Ok(url) => {
                self.address.clone_from(&url);
                self.url = Some(url);
                self.dirty_address = false;
                self.command(PreviewAction::Navigate);
            }
            Err(error) => self.error = Some(error),
        }
    }

    fn command(&mut self, action: PreviewAction) {
        if self.url.is_none() {
            return;
        }
        self.clear_favicon();
        self.action = action;
        self.generation = self.generation.wrapping_add(1);
        self.error = None;
    }

    fn label(&self, language: Language) -> &str {
        if !self.title.is_empty() {
            &self.title
        } else if let Some(url) = &self.url {
            url
        } else {
            t(language, "New tab", "新标签页")
        }
    }
}

struct SavedTabs {
    context: Option<String>,
    tabs: Vec<BrowserTab>,
    selected: usize,
}

/// One browser tab as the Workbench's single selector renders it.
pub(super) struct BrowserTabView<'a> {
    pub id: u64,
    pub index: usize,
    pub label: &'a str,
    pub favicon: Option<&'a TextureHandle>,
    pub selected: bool,
}

pub(super) struct PreviewState {
    context: Option<String>,
    tabs: Vec<BrowserTab>,
    selected: usize,
    next_id: u64,
    phone: bool,
    focus_address: bool,
    address_focused: bool,
    saved: VecDeque<SavedTabs>,
}

impl Default for PreviewState {
    fn default() -> Self {
        Self {
            context: None,
            tabs: Vec::new(),
            selected: 0,
            next_id: 1,
            phone: false,
            focus_address: false,
            address_focused: false,
            saved: VecDeque::new(),
        }
    }
}

impl PreviewState {
    pub(super) fn ensure_context(&mut self, session: Option<&str>) {
        if self.context.as_deref() == session {
            return;
        }
        let restored = self
            .saved
            .iter()
            .position(|s| s.context.as_deref() == session)
            .and_then(|at| self.saved.remove(at));
        // Park only metadata; the next live snapshot restores navigation and favicon state.
        let mut parked = std::mem::take(&mut self.tabs);
        for tab in &mut parked {
            tab.back = false;
            tab.forward = false;
            tab.clear_favicon();
        }
        // Switching through an empty unsessioned context repeatedly must not enqueue duplicate
        // `None` entries that push real conversations' parked tabs out of the bounded cache.
        if !(self.context.is_none() && parked.is_empty()) {
            self.saved.retain(|entry| entry.context != self.context);
            self.saved.push_back(SavedTabs {
                context: self.context.take(),
                tabs: parked,
                selected: self.selected,
            });
        }
        if self.saved.len() > MAX_SAVED_SESSIONS {
            self.saved.pop_front();
        }
        self.context = session.map(str::to_owned);
        self.selected = 0;
        if let Some(saved) = restored {
            self.tabs = saved.tabs;
            self.selected = saved.selected.min(self.tabs.len().saturating_sub(1));
        }
        self.address_focused = false;
        self.focus_address = false;
    }

    pub(super) fn retained(&self) -> impl ExactSizeIterator<Item = u64> + '_ {
        self.tabs.iter().map(|tab| tab.id)
    }

    pub(super) fn url_for(&self, surface: PreviewSurface) -> Option<&str> {
        let tab = self.tabs.get(self.selected)?;
        (tab.id == surface.id && tab.generation == surface.generation).then_some(tab.url.as_deref())?
    }

    pub(super) fn edit_address(
        &mut self,
        ctx: &Context,
        id: Id,
        action: super::context_menu::EditAction,
        language: Language,
    ) -> Result<(), String> {
        use super::app::{Insertion, editor_insert};
        use super::context_menu::EditAction;
        let Some(tab) = self
            .tabs
            .get_mut(self.selected)
            .filter(|tab| Id::unique(("preview-address", tab.id)) == id)
        else {
            return Ok(());
        };
        let go = action == EditAction::PasteGo;
        let changed = match action {
            EditAction::Undo | EditAction::Redo => {
                super::app::editor_history_step(ctx, id, &mut tab.address, action == EditAction::Redo)
            }
            EditAction::Copy | EditAction::Cut => {
                if let Some(text) = super::app::editor_selection(ctx, id, &tab.address) {
                    ctx.copy_text(text.to_owned());
                    if action == EditAction::Cut {
                        editor_insert(ctx, id, &mut tab.address, "", Insertion::Selection);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
            EditAction::SelectAll => {
                egui::text_edit::TextEditState::select_all(ctx, id, &tab.address);
                false
            }
            EditAction::Paste | EditAction::PasteGo => {
                let text = barehand_platform::clipboard::read_text()?;
                let text = text.trim();
                if text.is_empty() {
                    return Err(t(language, "The clipboard has no address.", "剪贴板中没有地址。").to_owned());
                }
                if text.len() > MAX_ADDRESS_BYTES || text.chars().any(char::is_control) {
                    return Err(t(language, "Paste a single address.", "请粘贴单行地址。").to_owned());
                }
                editor_insert(
                    ctx,
                    id,
                    &mut tab.address,
                    text,
                    if go { Insertion::All } else { Insertion::Selection },
                );
                true
            }
        };
        tab.dirty_address |= changed;
        if go {
            tab.navigate(language);
        }
        self.address_focused = !go || tab.error.is_some();
        ctx.memory_mut(|m| {
            if self.address_focused {
                m.request_focus(id)
            } else {
                m.surrender_focus(id)
            }
        });
        ctx.request_repaint();
        Ok(())
    }

    pub(super) fn add_tab(&mut self, url: Option<String>) -> bool {
        if self.tabs.len() >= MAX_BROWSER_TABS {
            return false;
        }
        let mut tab = BrowserTab {
            id: self.next_id,
            ..Default::default()
        };
        self.next_id = self.next_id.wrapping_add(1).max(1);
        if let Some(url) = url {
            tab.address.clone_from(&url);
            tab.url = Some(url);
            tab.command(PreviewAction::Navigate);
        }
        self.tabs.push(tab);
        self.selected = self.tabs.len() - 1;
        self.address_focused = false;
        self.focus_address = self.tabs[self.selected].url.is_none();
        true
    }

    pub(super) fn close_tab(&mut self, at: usize) {
        if at >= self.tabs.len() {
            return;
        }
        self.tabs.remove(at);
        if at == self.selected {
            self.address_focused = false;
            self.focus_address = false;
        }
        if at < self.selected {
            self.selected -= 1;
        }
        self.selected = self.selected.min(self.tabs.len().saturating_sub(1));
    }

    pub(super) fn has_tabs(&self) -> bool {
        !self.tabs.is_empty()
    }

    /// Whether the bounded browser tab set is full, so opening another tab would do nothing.
    pub(super) fn at_tab_limit(&self) -> bool {
        self.tabs.len() >= MAX_BROWSER_TABS
    }

    pub(super) fn select(&mut self, index: usize) {
        if index < self.tabs.len() && index != self.selected {
            self.selected = index;
            self.address_focused = false;
            self.focus_address = false;
        }
    }

    pub(super) fn selected_label(&self, language: Language) -> Option<&str> {
        self.tabs.get(self.selected).map(|tab| tab.label(language))
    }

    pub(super) fn selected_favicon(&self) -> Option<&TextureHandle> {
        self.tabs.get(self.selected).and_then(|tab| tab.favicon.as_ref())
    }

    /// The browser tabs as the Workbench selector needs them: one lightweight descriptor per tab.
    pub(super) fn selector_tabs(&self, language: Language) -> impl ExactSizeIterator<Item = BrowserTabView<'_>> {
        self.tabs.iter().enumerate().map(move |(index, tab)| BrowserTabView {
            id: tab.id,
            index,
            label: tab.label(language),
            favicon: tab.favicon.as_ref(),
            selected: index == self.selected,
        })
    }

    pub(super) fn collect_favicons(&mut self, ctx: &Context) {
        for tab in &mut self.tabs {
            if let Some(Some(pixels)) = tab.decoding.take() {
                tab.favicon = Some(ctx.load_texture(
                    format!("preview-favicon-{}", tab.id),
                    pixels,
                    egui::TextureOptions::LINEAR,
                ));
            }
        }
    }

    pub(super) fn update(&mut self, queue: Option<&background::Queue>, mut state: PreviewSnapshot, language: Language) {
        let selected_id = self.selected_id();
        for tab in &mut self.tabs {
            let Some(snapshot) = state.tabs.iter_mut().find(|s| s.id == tab.id) else {
                tab.back = false;
                tab.forward = false;
                continue;
            };
            if snapshot.generation != tab.generation {
                continue;
            }
            tab.back = snapshot.can_go_back;
            tab.forward = snapshot.can_go_forward;
            tab.title = std::mem::take(&mut snapshot.title);
            let favicon = snapshot.favicon.take().filter(|bytes| bytes.len() <= MAX_FAVICON_BYTES);
            if tab.favicon_bytes != favicon {
                tab.clear_favicon();
                if let (Some(queue), Some(bytes)) = (queue, &favicon) {
                    let bytes = bytes.clone();
                    tab.decoding.request(queue, move |_| favicon_pixels(&bytes));
                }
                tab.favicon_bytes = favicon;
            }
            if let Some(problem) = snapshot.error.take() {
                tab.error = Some(problem);
            }
            if !snapshot.url.is_empty() {
                if !tab.dirty_address && !(selected_id == Some(tab.id) && self.address_focused) {
                    tab.address.clone_from(&snapshot.url);
                }
                tab.url = Some(std::mem::take(&mut snapshot.url));
            }
        }
        if let Some((source, shortcut)) = state.shortcut
            && selected_id == Some(source)
        {
            self.apply_shortcut(shortcut, language);
        }
        if let Some((source, url)) = state.popup
            && self.tabs.iter().any(|tab| tab.id == source)
            && let Ok(url) = preview_url(&url, language)
            && !self.add_tab(Some(url))
        {
            self.report_tab_limit(language);
        }
    }

    /// Explain the tab cap on the selected tab, the way a refused popup does.
    pub(super) fn take_notice(&mut self) -> Option<String> {
        self.tabs.iter_mut().find_map(|tab| tab.error.take())
    }

    fn report_tab_limit(&mut self, language: Language) {
        if let Some(tab) = self.tabs.get_mut(self.selected) {
            tab.error = Some(
                t(
                    language,
                    "Eight tabs are already open. Close a tab before opening another page.",
                    "已打开八个标签页。请先关闭一个标签页，再打开新页面。",
                )
                .to_owned(),
            );
        }
    }

    pub(super) fn selected_id(&self) -> Option<u64> {
        self.tabs.get(self.selected).map(|tab| tab.id)
    }

    pub(super) fn shortcuts(&mut self, ctx: &Context, language: Language) {
        use PreviewShortcut::*;
        use egui::{Key, Modifiers};
        ctx.input_mut(|i| {
            for (modifiers, key, action) in [
                (Modifiers::CTRL, Key::T, NewTab),
                (Modifiers::CTRL, Key::W, CloseTab),
                (Modifiers::CTRL, Key::L, Address),
                (Modifiers::CTRL | Modifiers::SHIFT, Key::Tab, PreviousTab),
                (Modifiers::CTRL, Key::Tab, NextTab),
                (Modifiers::CTRL, Key::R, Reload),
                (Modifiers::NONE, Key::F5, Reload),
                (Modifiers::ALT, Key::ArrowLeft, Back),
                (Modifiers::ALT, Key::ArrowRight, Forward),
            ] {
                if i.consume_key(modifiers, key) {
                    self.apply_shortcut(action, language);
                }
            }
        });
    }

    fn apply_shortcut(&mut self, shortcut: PreviewShortcut, language: Language) {
        use PreviewShortcut::*;
        if self.tabs.is_empty() && shortcut != NewTab {
            return;
        }
        match shortcut {
            NewTab => {
                if !self.add_tab(None) {
                    self.report_tab_limit(language);
                }
            }
            CloseTab => self.close_tab(self.selected),
            Address => self.focus_address = true,
            NextTab | PreviousTab => {
                let count = self.tabs.len();
                let step = if shortcut == PreviousTab { count - 1 } else { 1 };
                self.select((self.selected + step) % count);
            }
            Reload => self.tabs[self.selected].command(PreviewAction::Reload),
            Back if self.tabs[self.selected].back => self.tabs[self.selected].command(PreviewAction::Back),
            Forward if self.tabs[self.selected].forward => self.tabs[self.selected].command(PreviewAction::Forward),
            Back | Forward => {}
        }
    }
}

/// Use invariant WebView2 command names, never localized runtime labels or numeric IDs
/// from a previous request. An absent command is different from a disabled one.
pub(super) fn page_menu(
    mut request: barehand_platform::webview::PageMenu,
    anchor: Pos2,
    url: &str,
    language: Language,
    can_cite: bool,
) -> super::context_menu::ContextMenu {
    use super::context_menu::{ContextAction as Action, ContextMenu, EditAction as Edit};

    let mut command = |name: &str| {
        request
            .commands
            .iter_mut()
            .find(|(key, _)| key == name)
            .map(|(_, command)| command.take().map(Action::Page))
    };
    let mut menu = if request.selection.is_some() {
        ContextMenu::selection(language, anchor)
    } else {
        ContextMenu::new(anchor)
    };
    menu.page_input = request.input;
    if request.editable {
        for (name, edit) in [
            ("undo", Edit::Undo),
            ("redo", Edit::Redo),
            ("cut", Edit::Cut),
            ("copy", Edit::Copy),
            ("paste", Edit::Paste),
            ("selectAll", Edit::SelectAll),
        ] {
            if let Some(action) = command(name) {
                menu.edit(language, edit, action);
            }
        }
        if !menu.rows.is_empty() {
            return menu;
        }
    }
    if let Some(text) = request.selection {
        menu.edit(language, Edit::Copy, command("copy").flatten());
        if can_cite && !text.trim().is_empty() {
            menu.cite(language, text);
        }
    }
    if let Some(copy) = command("copyLinkLocation") {
        if menu.rows.is_empty() {
            menu.heading = Some(t(language, "Link", "链接").into());
        } else {
            menu.separator();
        }
        menu.command(t(language, "Copy link", "复制链接"), Some("copy"), None, copy);
        if let Some(link) = request.link {
            menu.item(
                t(language, "Open in new tab", "在新标签页中打开"),
                Some("panel"),
                None,
                Action::OpenInWorkbench(link.clone()),
            );
            menu.open_in_browser(language, link);
        }
        if let Some(save) = command("saveLinkAs") {
            menu.command(
                t(language, "Save link as…", "链接另存为…"),
                Some("download"),
                None,
                save,
            );
        }
    }
    if let Some(copy) = command("copyImage") {
        if menu.rows.is_empty() {
            menu.heading = Some(t(language, "Image", "图片").into());
        } else {
            menu.separator();
        }
        menu.command(t(language, "Copy image", "复制图片"), Some("copy"), None, copy);
        if let Some(link) = command("copyImageLocation") {
            menu.command(
                t(language, "Copy image link", "复制图片链接"),
                Some("globe"),
                None,
                link,
            );
        }
        if let Some(save) = command("saveImageAs") {
            menu.command(
                t(language, "Save image as…", "图片另存为…"),
                Some("download"),
                None,
                save,
            );
        }
    }
    if menu.rows.is_empty() {
        menu.heading = Some(t(language, "Page", "页面").into());
        for (name, label, icon, key) in [
            ("back", t(language, "Back", "后退"), "back", "Alt+←"),
            ("forward", t(language, "Forward", "前进"), "forward", "Alt+→"),
            ("reload", t(language, "Reload", "重新加载"), "refresh", "Ctrl+R"),
        ] {
            if let Some(action) = command(name) {
                menu.command(label, Some(icon), Some(key.to_owned()), action);
            }
        }
        if !menu.rows.is_empty() {
            menu.separator();
        }
        menu.item(
            t(language, "Copy address", "复制地址"),
            Some("copy"),
            None,
            Action::Copy(url.into()),
        );
        if barehand_platform::system::is_web_address(url) {
            menu.open_in_browser(language, url.into());
        }
    }
    let (save, print) = (command("saveAs"), command("print"));
    if save.is_some() || print.is_some() {
        menu.separator();
        if let Some(save) = save {
            menu.command(t(language, "Save as…", "另存为…"), None, Some("Ctrl+S".into()), save);
        }
        if let Some(print) = print {
            menu.command(t(language, "Print…", "打印…"), None, Some("Ctrl+P".into()), print);
        }
    }
    menu
}

fn favicon_pixels(bytes: &[u8]) -> Option<egui::ColorImage> {
    if bytes.is_empty() || bytes.len() > MAX_FAVICON_BYTES {
        return None;
    }
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_FAVICON_EDGE);
    limits.max_image_height = Some(MAX_FAVICON_EDGE);
    limits.max_alloc = Some(MAX_FAVICON_ALLOC);
    reader.limits(limits);
    let image = reader.decode().ok()?;
    if image.width() == 0 || image.height() == 0 {
        return None;
    }
    let image = image.thumbnail(32, 32).into_rgba8();
    let (width, height) = image.dimensions();
    Some(egui::ColorImage::from_rgba_unmultiplied(
        [width as usize, height as usize],
        image.as_raw(),
    ))
}

pub(super) fn menu_interrupted(ctx: &Context) -> bool {
    ctx.input(|i| i.pointer.any_pressed() || i.key_pressed(egui::Key::Escape) || i.has_vertical_wheel_motion())
}

pub(super) fn open_label(language: Language) -> &'static str {
    t(language, "Open in workbench", "在工作台中打开")
}

/// Resolve paths before URI schemes (C: is a drive, not a protocol). Keep opaque
/// URIs intact, including percent-encoded data, file fragments and custom schemes.
fn preview_url(input: &str, language: Language) -> Result<String, String> {
    let invalid = || {
        t(
            language,
            "Enter a valid address or an absolute file path.",
            "请输入有效地址或绝对文件路径。",
        )
        .to_owned()
    };
    let typed = input.trim();
    let typed = typed
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(typed);
    if typed.is_empty() || typed.len() > MAX_ADDRESS_BYTES || typed.chars().any(char::is_control) {
        return Err(invalid());
    }
    let path = Path::new(typed);
    if path.is_absolute() && !typed.starts_with("//") {
        return barehand_platform::system::path_url(path);
    }
    if let Some((scheme, body)) = typed.split_once(':')
        && !scheme.eq_ignore_ascii_case("http")
        && !scheme.eq_ignore_ascii_case("https")
        && !scheme.eq_ignore_ascii_case("localhost")
        && !(scheme.contains('.')
            && body
                .split(['/', '?', '#'])
                .next()
                .is_some_and(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit())))
        && browser_uri(typed)
    {
        return Ok(typed.to_owned());
    }
    if typed.contains('\\') {
        return Err(invalid());
    }
    let (explicit, rest) = if typed.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("http://")) {
        (Some("http"), &typed[7..])
    } else if typed.get(..8).is_some_and(|s| s.eq_ignore_ascii_case("https://")) {
        (Some("https"), &typed[8..])
    } else if typed.contains("://") {
        return Err(invalid());
    } else {
        (None, typed)
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    let suffix = &rest[end..];
    if authority.is_empty() || authority.contains(['@', '%']) {
        return Err(invalid());
    }
    let (host, port, ipv6) = if authority.starts_with('[') {
        let close = authority.find(']').ok_or_else(&invalid)?;
        let host = &authority[1..close];
        host.parse::<Ipv6Addr>().map_err(|_| invalid())?;
        let tail = &authority[close + 1..];
        let port = if tail.is_empty() {
            None
        } else {
            Some(tail.strip_prefix(':').ok_or_else(&invalid)?)
        };
        (host, port, true)
    } else {
        let (host, port) = authority
            .rsplit_once(':')
            .map_or((authority, None), |(h, p)| (h, Some(p)));
        if host.is_empty() || host.contains([':', '[', ']']) {
            return Err(invalid());
        }
        if !host.trim_end_matches('.').split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '_')
        }) {
            return Err(invalid());
        }
        (host, port, false)
    };
    if let Some(port) = port
        && (port.is_empty()
            || !port.bytes().all(|b| b.is_ascii_digit())
            || port.parse::<u16>().ok().is_none_or(|p| p == 0))
    {
        return Err(invalid());
    }
    let local = host.eq_ignore_ascii_case("localhost")
        || host.to_ascii_lowercase().ends_with(".localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| match ip {
            IpAddr::V4(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
            IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
        });
    let scheme = explicit.unwrap_or(if local { "http" } else { "https" });
    let host = host.to_ascii_lowercase();
    let host = if ipv6 { format!("[{host}]") } else { host };
    let port = port.map(|port| format!(":{port}")).unwrap_or_default();
    let url = format!("{scheme}://{host}{port}{suffix}");
    if url.len() > MAX_ADDRESS_BYTES {
        return Err(invalid());
    }
    Ok(url)
}

pub(super) struct PreviewOutput {
    pub surface: Option<PreviewSurface>,
    pub terminal: bool,
    pub external: Option<String>,
    pub menu: Option<super::context_menu::ContextMenu>,
}

/// The browser toolbar's control rectangles, so the one-gap rule can be measured without a frame.
struct ToolbarRects {
    back: Rect,
    forward: Rect,
    refresh: Rect,
    field: Rect,
    devices: Rect,
    external: Rect,
}

fn toolbar_rects(bar: Rect, narrow: bool, width: f32) -> ToolbarRects {
    let y = if narrow { bar.bottom() - 21.0 } else { bar.center().y };
    let button = |x| Rect::from_center_size(Pos2::new(x, y), Vec2::splat(28.0));
    // One 8 px gap between every toolbar control and the field.
    let back = button(bar.left() + 22.0);
    let forward = button(back.right() + 8.0 + 14.0);
    let refresh = button(forward.right() + 8.0 + 14.0);
    let external = button(bar.right() - 22.0);
    let devices = Rect::from_center_size(Pos2::new(external.left() - 8.0 - 29.0, y), Vec2::new(58.0, 28.0));
    let field = if narrow {
        Rect::from_min_size(
            bar.min + Vec2::splat(8.0),
            Vec2::new((width - 16.0).max(1.0), WORKBENCH_FIELD_HEIGHT),
        )
    } else {
        Rect::from_min_max(
            Pos2::new(refresh.right() + 8.0, y - WORKBENCH_FIELD_HEIGHT * 0.5),
            Pos2::new(devices.left() - 8.0, y + WORKBENCH_FIELD_HEIGHT * 0.5),
        )
    };
    ToolbarRects {
        back,
        forward,
        refresh,
        field,
        devices,
        external,
    }
}

pub(super) fn draw(
    ui: &mut Ui,
    state: &mut PreviewState,
    icons: &mut IconCache,
    palette: Palette,
    language: Language,
    interactive: bool,
) -> PreviewOutput {
    ui.spacing_mut().item_spacing.y = 0.0;
    let mut output = PreviewOutput {
        surface: None,
        terminal: false,
        external: None,
        menu: None,
    };
    let Some(tab) = state.tabs.get_mut(state.selected) else {
        return output;
    };
    let width = ui.available_width();
    let narrow = width < 460.0;
    let (bar, _) = ui.allocate_exact_size(Vec2::new(width, if narrow { 84.0 } else { 46.0 }), Sense::hover());
    let painter = ui.painter().clone();
    let ToolbarRects {
        back,
        forward,
        refresh,
        field,
        devices,
        external,
    } = toolbar_rects(bar, narrow, width);
    if icon_button(
        ui,
        icons,
        back,
        Id::unique("preview-back"),
        "back",
        t(language, "Back · Alt+Left", "后退 · Alt+←"),
        ButtonStyle::action(palette, tab.back),
    ) {
        tab.command(PreviewAction::Back);
    }
    if icon_button(
        ui,
        icons,
        forward,
        Id::unique("preview-forward"),
        "forward",
        t(language, "Forward · Alt+Right", "前进 · Alt+→"),
        ButtonStyle::action(palette, tab.forward),
    ) {
        tab.command(PreviewAction::Forward);
    }
    if icon_button(
        ui,
        icons,
        refresh,
        Id::unique("preview-reload"),
        "refresh",
        t(language, "Reload · Ctrl+R", "重新加载 · Ctrl+R"),
        ButtonStyle::action(palette, tab.url.is_some()),
    ) {
        tab.command(PreviewAction::Reload);
    }
    let address_id = Id::unique(("preview-address", tab.id));
    // Focus is the accent stroke alone, like the Files filter and the Git fields: the compact
    // field keeps its fill so the three Workbench fields focus the same way.
    painter.rect_filled(field, f32::from(WORKBENCH_FIELD_RADIUS), palette.fill);
    let edit = egui::TextEdit::singleline(&mut tab.address)
        .id(address_id)
        .hint_text("example.com / localhost:3000")
        .font(FontId::new(13.0, fonts::regular()))
        .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(WORKBENCH_FIELD_INSET_X as i8, 0)))
        .align(egui::Align2::LEFT_CENTER)
        .min_size(field.size())
        .desired_width(field.width())
        .char_limit(MAX_ADDRESS_BYTES);
    // Own Escape so `Memory::begin_pass` does not strip focus before the restore branch below;
    // the caret keys stay with the field.
    let event_filter = barehand_ui::widgets::escape_owning_filter();
    let response = ui
        .scope_builder(egui::UiBuilder::new().max_rect(field), |ui| {
            // The theme floors a TextEdit at the 34 px control height; this scope lets the address
            // field take the shared compact height without changing the rest of the toolbar.
            ui.spacing_mut().interact_size.y = WORKBENCH_FIELD_HEIGHT;
            ui.put(field, edit.event_filter(event_filter))
        })
        .inner;
    if interactive && state.focus_address {
        response.request_focus();
        if let Some(mut edit) = egui::TextEdit::load_state(ui.ctx(), address_id) {
            edit.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                egui::text::CCursor::new(0),
                egui::text::CCursor::new(tab.address.chars().count()),
            )));
            edit.store(ui.ctx(), address_id);
        }
        state.focus_address = false;
    }
    tab.dirty_address |= response.changed();
    if interactive
        && (response.secondary_clicked()
            || response.has_focus() && ui.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::F10)))
    {
        response.request_focus();
        let anchor = response.interact_pointer_pos().unwrap_or_else(|| field.left_bottom());
        output.menu = Some(super::app::editor_menu(
            ui.ctx(),
            anchor,
            language,
            address_id,
            &tab.address,
            true,
        ));
    }
    if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
        tab.navigate(language);
    }
    if response.has_focus() && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        tab.address = tab.url.clone().unwrap_or_default();
        tab.dirty_address = false;
        tab.error = None;
        response.surrender_focus();
    }
    state.address_focused = response.has_focus();
    // The accent ring fades on the control clock through the shared helper; called every frame
    // so losing focus eases it out too.
    widgets::focus_ring(
        ui,
        address_id,
        field,
        f32::from(WORKBENCH_FIELD_RADIUS),
        response.has_focus(),
        palette,
    );
    painter.rect_filled(devices, theme::control_radius(devices.height()), palette.fill);
    for (index, icon, label) in [
        (0, "monitor", t(language, "Panel width", "面板宽度")),
        (1, "phone", t(language, "Phone width", "手机宽度")),
    ] {
        let rect = Rect::from_min_size(
            devices.min + Vec2::new(2.0 + index as f32 * 27.0, 2.0),
            Vec2::new(27.0, 24.0),
        );
        if icon_button(
            ui,
            icons,
            rect,
            Id::unique(("preview-device", icon)),
            icon,
            label,
            ButtonStyle::device(palette, state.phone == (index == 1)),
        ) {
            state.phone = index == 1;
        }
    }
    let url = tab.url.as_deref().unwrap_or_default();
    let file = url.get(..5).is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:"));
    if icon_button(
        ui,
        icons,
        external,
        Id::unique("preview-external"),
        "external",
        if file {
            t(language, "Open with the system app", "用系统应用打开")
        } else {
            t(language, "Open in your browser", "在浏览器中打开")
        },
        ButtonStyle::action(palette, file || barehand_platform::system::is_web_address(url)),
    ) {
        output.external.clone_from(&tab.url);
    }
    painter.line_segment(
        [
            Pos2::new(bar.left(), bar.bottom() - 0.5),
            Pos2::new(bar.right(), bar.bottom() - 0.5),
        ],
        Stroke::new(1.0, palette.hair),
    );
    // Absolute-positioned TextEdit scopes can leave the cursor at the address row on a narrow
    // toolbar. Reserve the entire toolbar before giving the native child its rectangle.
    ui.advance_cursor_after_rect(bar);
    let (stage, _) = ui.allocate_exact_size(ui.available_size().max(Vec2::ZERO), Sense::hover());
    // The backdrop and the native child share the same eased stage.
    let phone_target = state.phone && tab.url.is_some();
    let phone = motion::fraction_with(
        ui.ctx(),
        Id::unique("preview-phone-width"),
        if phone_target { 1.0 } else { 0.0 },
        motion::CALM_SECONDS,
    );
    painter.rect_filled(stage, 0.0, palette.bg.lerp_to_gamma(palette.side, phone));
    let phone_stage = Rect::from_center_size(
        stage.center(),
        Vec2::new(
            (stage.width() - 24.0).clamp(0.0, 390.0),
            (stage.height() - 32.0).max(0.0),
        ),
    );
    let stage = if phone >= 1.0 {
        phone_stage
    } else if phone <= 0.0 {
        stage
    } else {
        Rect::from_center_size(
            stage.center(),
            Vec2::new(
                stage.width() + (phone_stage.width() - stage.width()) * phone,
                stage.height() + (phone_stage.height() - stage.height()) * phone,
            ),
        )
    };
    if tab.url.is_some() {
        output.surface = Some(PreviewSurface {
            rect: stage,
            menu: None,
            id: tab.id,
            generation: tab.generation,
            action: tab.action,
        });
    } else {
        ui.scope_builder(egui::UiBuilder::new().max_rect(stage.shrink2(Vec2::new(24.0, 0.0))), |ui| {
            ui.set_clip_rect(stage.intersect(ui.clip_rect()));
            // Measure the stack before centring it: the body wraps to the workbench width, so a fixed
            // height puts the block off the stage's centre.
            let content_w = (stage.width() - 48.0).max(120.0);
            let title = widgets::layout_text(
                ui.ctx(),
                t(language, "Preview a site", "预览网页"),
                FontId::new(15.0, fonts::named(fonts::SEMIBOLD)),
                palette.ink,
                content_w,
                None,
            );
            let body = widgets::layout_text(
                ui.ctx(),
                t(
                    language,
                    "Enter an address or a local file path above. Tabs are temporary; inactive pages may reload to save memory.",
                    "在上方输入网址或本地文件路径。标签页临时保留；非活动页面可能重新加载以节省内存。",
                ),
                FontId::new(13.0, fonts::regular()),
                palette.muted,
                content_w,
                Some(18.0),
            );
            const PLATE: f32 = 44.0;
            const BUTTON_H: f32 = 30.0;
            const BUTTON_GAP: f32 = 8.0;
            let stack =
                PLATE + 12.0 + title.size().y + 6.0 + body.size().y + 12.0 + BUTTON_H + BUTTON_GAP + BUTTON_H;
            ui.vertical_centered(|ui| {
                ui.add_space(((stage.height() - stack) * 0.5).max(16.0));
                let (plate, _) = ui.allocate_exact_size(Vec2::splat(PLATE), Sense::hover());
                ui.painter()
                    .rect_filled(plate, theme::control_radius(PLATE), palette.fill_strong);
                icons.paint_optical(
                    ui.ctx(),
                    ui.painter(),
                    "globe",
                    Rect::from_center_size(plate.center(), Vec2::splat(22.0)),
                    palette.muted,
                );
                ui.add_space(12.0);
                let (title_rect, _) = ui.allocate_exact_size(title.size(), Sense::hover());
                widgets::paint_galley(ui.painter(), title_rect.min, title);
                ui.add_space(6.0);
                let (body_rect, _) = ui.allocate_exact_size(body.size(), Sense::hover());
                widgets::paint_galley(ui.painter(), body_rect.min, body);
                ui.add_space(12.0);
                if empty_button(ui, t(language, "Open localhost:3000", "打开 localhost:3000"), true, palette) {
                    // The button names its own destination; a half-typed address draft must not
                    // redirect it to another site.
                    tab.navigate_to("localhost:3000", language);
                }
                ui.add_space(BUTTON_GAP);
                if empty_button(ui, t(language, "Open Shell", "打开 Shell"), false, palette) {
                    output.terminal = true;
                }
            });
        });
    }
    output
}

fn empty_button(ui: &mut Ui, label: &str, primary: bool, palette: Palette) -> bool {
    let font = FontId::new(13.0, fonts::regular());
    let width = widgets::line(ui.ctx(), label, font.clone(), palette.ink).size().x + 20.0;
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width.min(ui.available_width()), 30.0), Sense::click());
    widgets::paint_button_label(
        ui,
        rect,
        &response,
        label,
        font,
        if primary {
            ButtonKind::Primary
        } else {
            ButtonKind::Secondary
        },
        palette,
    );
    response.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

struct ButtonStyle {
    palette: Palette,
    active: bool,
    enabled: bool,
}

impl ButtonStyle {
    fn action(palette: Palette, enabled: bool) -> Self {
        Self {
            palette,
            active: false,
            enabled,
        }
    }

    fn device(palette: Palette, active: bool) -> Self {
        Self {
            palette,
            active,
            enabled: true,
        }
    }
}

fn icon_button(
    ui: &mut Ui,
    icons: &mut IconCache,
    rect: Rect,
    id: Id,
    icon: &str,
    label: &str,
    style: ButtonStyle,
) -> bool {
    let ButtonStyle {
        palette,
        active,
        enabled,
    } = style;
    let response = ui.interact(rect, id, if enabled { Sense::click() } else { Sense::hover() });
    let radius = theme::nested_radius(theme::control_radius(rect.height() + 4.0), 2.0);
    let color = if enabled {
        // The device segment sits 2 px inside its 28 px track, so its corners follow the track's
        // nested radius. Blend one plate from the active, hover and press weights (composited in
        // paint, not stacked rects) so a selected segment still shows hover and press feedback.
        let hovered = response.hovered() || response.has_focus();
        let hover_t = motion::hover(ui.ctx(), response.id.with("hover"), hovered);
        let press_t = motion::hover(
            ui.ctx(),
            response.id.with("press"),
            response.is_pointer_button_down_on(),
        );
        // A segment that becomes active eases in like every other control: `row_selected` would
        // light the plate at once and only ease the release.
        let active_t = motion::toggle(ui.ctx(), id.with("active"), active);
        let emphasis = hover_t.max(press_t);
        let hover_fill = Color32::TRANSPARENT.lerp_to_gamma(palette.hover, emphasis);
        let active_fill = palette.press.gamma_multiply(active_t);
        let scale = 1.0 - 0.04 * press_t;
        let visual = Rect::from_center_size(rect.center(), rect.size() * scale);
        let visual_radius = radius * scale;
        ui.painter()
            .rect_filled(visual, visual_radius, hover_fill.blend(active_fill));
        let focus = motion::row_hover(ui.ctx(), response.id.with("focus-ring"), response.has_focus());
        if focus > 0.0 {
            ui.painter().rect_stroke(
                rect.expand(2.0),
                radius + 2.0,
                Stroke::new(1.5, palette.accent.gamma_multiply(focus)),
                StrokeKind::Inside,
            );
        }
        palette.muted.lerp_to_gamma(palette.ink, active_t.max(emphasis))
    } else {
        palette.faint
    };
    icons.paint_optical(
        ui.ctx(),
        ui.painter(),
        icon,
        Rect::from_center_size(rect.center(), Vec2::splat(16.0)),
        color,
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    let clicked = enabled && response.clicked();
    let response = response.on_hover_text(label);
    if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand);
    }
    clicked
}
#[cfg(test)]
mod tests {
    use super::*;
    use barehand_platform::webview::PreviewTabSnapshot;
    use egui::Color32;

    #[test]
    fn page_commands_are_grouped_by_target_not_runtime_label_or_position() {
        use super::super::context_menu::{ContextAction, ContextRow};
        use barehand_platform::webview::PageMenu;
        let build = |names: &[&str], editable: bool, link: Option<String>| {
            let request = PageMenu {
                commands: names.iter().map(|name| (name.to_string(), None)).collect(),
                editable,
                link,
                ..Default::default()
            };
            page_menu(request, Pos2::ZERO, "https://example.test", Language::English, true)
                .rows
                .into_iter()
                .filter_map(|row| match row {
                    ContextRow::Item(item) => Some(item),
                    ContextRow::Separator => None,
                })
                .collect::<Vec<_>>()
        };
        let page = build(&["other", "reload", "forward", "back", "print"], false, None);
        assert_eq!(
            page.iter().map(|item| item.label.as_str()).collect::<Vec<_>>(),
            ["Back", "Forward", "Reload", "Copy address", "Open in browser", "Print…"]
        );
        assert!(page[0].action.is_none());
        assert_eq!(page[2].icon, Some("refresh"));
        let edit = build(&["selectAll", "copy", "cut", "paste"], true, None);
        assert_eq!(
            edit.iter().map(|item| item.icon).collect::<Vec<_>>(),
            [Some("cut"), Some("copy"), Some("paste"), None]
        );
        let link = build(
            &["copyLinkLocation", "copyImage", "saveImageAs"],
            false,
            Some("https://example.test/next".to_owned()),
        );
        assert!(matches!(link[1].action, Some(ContextAction::OpenInWorkbench(_))));
        assert_eq!(link.last().unwrap().icon, Some("download"));
    }

    #[test]
    fn accepts_public_lan_and_loopback_addresses_without_a_port_requirement() {
        for (input, expected) in [
            ("example.com", "https://example.com"),
            ("HTTP://EXAMPLE.COM/path?q=One#two", "http://example.com/path?q=One#two"),
            ("https://example.com:8443/a%20b", "https://example.com:8443/a%20b"),
            ("localhost", "http://localhost"),
            ("localhost:3000", "http://localhost:3000"),
            ("127.0.0.1:4000/x", "http://127.0.0.1:4000/x"),
            ("192.168.1.10:8080", "http://192.168.1.10:8080"),
            ("[::1]:3000", "http://[::1]:3000"),
            ("https://[2001:db8::1]/", "https://[2001:db8::1]/"),
            ("例子.测试/路径", "https://例子.测试/路径"),
        ] {
            assert_eq!(preview_url(input, Language::English).unwrap(), expected);
        }
    }

    #[test]
    fn address_menu_targets_the_exact_tab_and_shares_selection_and_history() {
        use super::super::context_menu::EditAction;
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, false);
        let mut state = PreviewState::default();
        let mut icons = IconCache::new();
        let palette = Palette::light();
        assert!(state.add_tab(Some("https://example.com/中文".into())));
        let index = state.selected;
        let id = Id::unique(("preview-address", state.tabs[index].id));
        let _ = preview_frame(&ctx, &mut state, &mut icons, palette, 0.0, Vec::new(), 820.0);
        let point = ctx.read_response(id).expect("address").rect.center();
        let press = |pressed| egui::Event::PointerButton {
            pos: point,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        preview_frame(
            &ctx,
            &mut state,
            &mut icons,
            palette,
            0.01,
            vec![egui::Event::PointerMoved(point), press(true)],
            820.0,
        );
        let (output, _) = preview_frame(&ctx, &mut state, &mut icons, palette, 0.02, vec![press(false)], 820.0);
        let menu = output
            .menu
            .expect("a genuine secondary click must open the address menu");
        assert_eq!(menu.anchor, point);
        let edit = |state: &mut PreviewState, action| state.edit_address(&ctx, id, action, Language::English).unwrap();
        edit(&mut state, EditAction::SelectAll);
        assert_eq!(
            super::super::app::editor_selection(&ctx, id, &state.tabs[index].address),
            Some("https://example.com/中文")
        );
        edit(&mut state, EditAction::Cut);
        assert_eq!(state.tabs[index].address, "");
        edit(&mut state, EditAction::Undo);
        assert_eq!(state.tabs[index].address, "https://example.com/中文");
        edit(&mut state, EditAction::Redo);
        assert_eq!(state.tabs[index].address, "");
        assert!(state.add_tab(Some("https://other.invalid".into())));
        edit(&mut state, EditAction::Undo);
        assert_eq!(state.tabs[index].address, "");
        assert_eq!(state.tabs[state.selected].address, "https://other.invalid");
    }

    #[test]
    fn browser_errors_are_consumed_once_and_do_not_reduce_page_height() {
        let ctx = egui::Context::default();
        barehand_ui::install(&ctx, false);
        let mut state = PreviewState::default();
        let mut icons = IconCache::new();
        assert!(state.add_tab(Some("https://example.com".into())));
        let mut frame = |state: &mut PreviewState, time| {
            preview_frame(&ctx, state, &mut icons, Palette::light(), time, Vec::new(), 812.0)
                .0
                .surface
                .unwrap()
                .rect
        };
        let rect = frame(&mut state, 0.0);
        state.tabs[state.selected].error = Some("one error".into());
        assert_eq!(frame(&mut state, 0.2), rect);
        assert_eq!(state.take_notice().as_deref(), Some("one error"));
        assert!(state.take_notice().is_none());
    }

    #[test]
    fn local_paths_and_system_uris_are_not_rewritten_as_web_hosts() {
        for uri in [
            "file:///C:/A%20B.docx#page=1",
            "about:blank",
            "mailto:a@b.com",
            "ms-settings:",
            "ftp://example.com",
            "tel:123456",
            "data:text/plain,Hello",
            "edge://version",
            "custom+scheme:abc",
        ] {
            assert_eq!(preview_url(uri, Language::English).unwrap(), uri);
        }
        for (path, suffix) in [
            (r"C:\Docs\One #20%.docx", "One%20%2320%25.docx"),
            (r#""C:\Docs\demo.xlsx""#, "demo.xlsx"),
            (r"\\server\share\demo.pptx", "demo.pptx"),
        ] {
            let url = preview_url(path, Language::English).unwrap();
            assert!(url.starts_with("file://") && url.ends_with(suffix), "{url}");
        }
        let path = r"C:\文档\a # a%20 中文.docx";
        let url = preview_url(path, Language::Chinese).unwrap();
        assert_eq!(
            barehand_platform::system::file_path(&format!("{url}#page=2")).unwrap(),
            std::path::Path::new(path)
        );
        assert!(barehand_platform::system::file_path("file:///C:/A%00.docx").is_err());
        assert!(barehand_platform::system::file_path("https://example.org/").is_err());
        assert!(url.starts_with("file:///") && url.ends_with(".docx"));
    }

    #[test]
    fn refuses_malformed_addresses_and_inline_script_execution() {
        for input in [
            "",
            "https://",
            "//example.com",
            "https://user:password@example.com/",
            "javascript:alert(1)",
            "vbscript:msgbox(1)",
            "https://example.com\\@localhost",
            "https://exam%70le.com",
            "localhost:0",
            "localhost:65536",
            "localhost:notaport",
            "[::1",
            "[::1]extra",
            "::1",
            "http://[invalid]",
            "https://-bad.test",
            "https://a..test",
            "https://a b.test",
            "https://example.com/a\nb",
            "https://example.com/\0",
        ] {
            assert!(preview_url(input, Language::English).is_err(), "{input:?}");
        }
        assert!(
            preview_url(
                &format!("example.com/{}", "a".repeat(MAX_ADDRESS_BYTES)),
                Language::English
            )
            .is_err()
        );
        assert!(
            preview_url("https://", Language::Chinese)
                .unwrap_err()
                .contains("请输入")
        );
    }

    #[test]
    fn tab_limit_close_and_selection_are_stable() {
        let mut state = PreviewState::default();
        assert!(state.tabs.is_empty(), "a fresh window has no browser tabs");
        assert!(state.add_tab(None));
        let first = state.tabs[0].id;
        for _ in 1..MAX_BROWSER_TABS {
            assert!(state.add_tab(None));
        }
        assert!(!state.add_tab(None));
        let selected = state.tabs[state.selected].id;
        state.close_tab(0);
        assert_eq!(state.tabs[state.selected].id, selected);
        assert!(!state.retained().any(|id| id == first));
        while !state.tabs.is_empty() {
            state.close_tab(state.selected);
        }
        assert!(state.tabs.is_empty());
        assert_eq!(state.selected, 0);
        assert_eq!(state.retained().len(), 0);
        assert!(
            state.add_tab(None),
            "New tab still creates a fresh tab after closing all"
        );
        assert!(state.tabs[0].url.is_none());
    }

    #[test]
    fn session_tabs_restore_with_bounded_metadata_but_not_live_history() {
        let mut state = PreviewState::default();
        state.ensure_context(Some("one"));
        assert!(state.add_tab(None));
        state.tabs[0].address = "example.com".into();
        state.tabs[0].navigate(Language::English);
        let first = state.tabs[0].id;
        state.tabs[0].back = true;
        state.tabs[0].forward = true;
        state.tabs[0].favicon_bytes = Some(Arc::from([1, 2, 3]));
        state.add_tab(None);
        state.ensure_context(Some("two"));
        assert!(state.tabs.is_empty(), "a new conversation starts with no browser tabs");
        assert!(!state.retained().any(|id| id == first));
        state.ensure_context(Some("one"));
        assert_eq!(state.tabs.len(), 2);
        assert_eq!(state.selected, 1);
        assert_eq!(state.tabs[0].id, first);
        assert_eq!(state.tabs[0].url.as_deref(), Some("https://example.com"));
        assert!(!state.tabs[0].back);
        assert!(!state.tabs[0].forward);
        assert!(
            state.tabs[0].favicon_bytes.is_none(),
            "parked favicon bytes were retained"
        );
        for i in 0..100 {
            state.ensure_context(Some(&format!("session-{i}")));
        }
        assert_eq!(state.saved.len(), MAX_SAVED_SESSIONS);
    }

    #[test]
    fn empty_unsessioned_context_does_not_evict_parked_session_tabs() {
        let mut state = PreviewState::default();
        state.ensure_context(Some("keep"));
        assert!(state.add_tab(None));
        let kept = state.tabs[0].id;
        for _ in 0..(MAX_SAVED_SESSIONS * 3) {
            state.ensure_context(None);
            assert!(state.tabs.is_empty());
            state.ensure_context(Some("other"));
            state.ensure_context(None);
        }
        state.ensure_context(Some("keep"));
        assert_eq!(state.tabs.len(), 1);
        assert_eq!(state.tabs[0].id, kept);
        let none_count = state.saved.iter().filter(|entry| entry.context.is_none()).count();
        assert!(none_count <= 1, "at most one None-context snapshot retained");
    }

    #[test]
    fn stale_snapshots_do_not_replace_commands_or_address_drafts() {
        let mut state = PreviewState::default();
        assert!(state.add_tab(None));
        state.tabs[0].address = "example.com".into();
        state.tabs[0].navigate(Language::English);
        let id = state.tabs[0].id;
        let snapshot = |generation| PreviewSnapshot {
            tabs: vec![PreviewTabSnapshot {
                id,
                generation,
                url: "https://example.org/redirect".into(),
                title: "Redirected".into(),
                can_go_back: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        state.update(None, snapshot(0), Language::English);
        assert_eq!(state.tabs[0].url.as_deref(), Some("https://example.com"));
        state.tabs[0].address = "an unsent draft".into();
        state.tabs[0].dirty_address = true;
        state.update(None, snapshot(1), Language::English);
        assert_eq!(state.tabs[0].address, "an unsent draft");
        assert_eq!(state.tabs[0].url.as_deref(), Some("https://example.org/redirect"));
        assert!(state.tabs[0].back);
        state.update(None, PreviewSnapshot::default(), Language::English);
        assert!(!state.tabs[0].back);
        assert_eq!(state.tabs[0].address, "an unsent draft");
    }

    #[test]
    fn tab_switch_does_not_transfer_the_previous_address_focus_or_pending_selection() {
        let mut state = PreviewState::default();
        state.add_tab(Some("https://example.com/".to_owned()));
        let id = state.selected_id().unwrap();
        state.add_tab(None);
        assert!(state.focus_address);
        state.address_focused = true;
        state.select(0);
        assert!(!state.focus_address && !state.address_focused);
        state.update(
            None,
            PreviewSnapshot {
                tabs: vec![PreviewTabSnapshot {
                    id,
                    generation: 1,
                    url: "https://example.org/redirect".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            Language::English,
        );
        assert_eq!(state.tabs[0].address, "https://example.org/redirect");
        state.add_tab(None);
        state.close_tab(state.selected);
        assert!(!state.focus_address && !state.address_focused);
        state.close_tab(0);
        let tab = state.selector_tabs(Language::English).next().unwrap();
        assert_eq!(Some(tab.id), state.selected_id());
        assert_eq!(tab.index, 0);
        assert_ne!(tab.id, id);
    }

    #[test]
    fn stale_popups_are_ignored_and_tab_exhaustion_is_explicit() {
        let mut state = PreviewState::default();
        assert!(state.add_tab(None));
        let popup = |id| PreviewSnapshot {
            popup: Some((id, "https://example.com/".into())),
            ..Default::default()
        };
        state.update(None, popup(42), Language::English);
        assert_eq!(state.tabs.len(), 1);
        let id = state.tabs[0].id;
        state.update(None, popup(id), Language::English);
        assert_eq!(state.tabs.len(), 2);
        while state.add_tab(None) {}
        state.update(None, popup(id), Language::English);
        assert!(
            state.tabs[state.selected]
                .error
                .as_deref()
                .unwrap()
                .contains("Eight tabs")
        );
    }

    #[test]
    fn browser_chrome_fits_narrow_and_wide_workbenches_in_both_palettes() {
        for width in [280.0, 360.0, 460.0, 720.0] {
            for palette in [Palette::light(), Palette::dark()] {
                let ctx = Context::default();
                barehand_ui::install(&ctx, palette.dark);
                barehand_ui::motion::set_enabled(&ctx, false);
                let mut state = PreviewState::default();
                let mut icons = IconCache::new();
                assert!(state.add_tab(None));
                for _ in 1..MAX_BROWSER_TABS {
                    state.add_tab(Some("https://example.com/a-long-address".into()));
                }
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 600.0))),
                        ..Default::default()
                    },
                    |ui| {
                        let result = draw(ui, &mut state, &mut icons, palette, Language::English, true);
                        let surface = result.surface.unwrap();
                        assert!(surface.rect.is_positive());
                        if width < 460.0 {
                            assert!(
                                surface.rect.top() >= 84.0,
                                "narrow toolbar overlaps native content: {:?}",
                                surface.rect
                            );
                        }
                        assert!(surface.rect.right() <= width + 0.01);
                        assert_eq!(state.retained().len(), MAX_BROWSER_TABS);
                        assert_eq!(state.url_for(surface), Some("https://example.com/a-long-address"));
                        assert!(
                            ui.min_rect().right() <= width + 0.01,
                            "width {width}: {:?}",
                            ui.min_rect()
                        );
                    },
                );
                assert!(!output.shapes.is_empty());
                output.textures_delta.clear();
            }
        }
    }

    #[test]
    fn webview_favicon_decode_is_bounded() {
        let image = image::RgbaImage::from_pixel(64, 64, image::Rgba([220, 40, 60, 255]));
        let mut png = Vec::new();
        image
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let pixels = favicon_pixels(&png).expect("a valid PNG favicon");
        assert_eq!(pixels.size, [32, 32]);
        assert!(favicon_pixels(b"not an image").is_none());
        let oversized = image::RgbaImage::from_pixel(MAX_FAVICON_EDGE + 1, 8, image::Rgba([220, 40, 60, 255]));
        let mut oversized_png = Vec::new();
        oversized
            .write_to(&mut std::io::Cursor::new(&mut oversized_png), image::ImageFormat::Png)
            .unwrap();
        assert!(favicon_pixels(&oversized_png).is_none());
        assert!(favicon_pixels(&vec![0; MAX_FAVICON_BYTES + 1]).is_none());
    }

    #[test]
    fn failed_favicon_bytes_are_remembered_and_a_later_good_favicon_replaces_them() {
        let ctx = Context::default();
        let mut state = PreviewState::default();
        assert!(state.add_tab(Some("https://example.com/".into())));
        let id = state.tabs[0].id;
        let generation = state.tabs[0].generation;
        let bad = b"not a png".to_vec();
        let (tx, rx) = std::sync::mpsc::channel();
        let queue = background::Queue::start(Arc::new(move || {
            let _ = tx.send(());
        }))
        .unwrap();
        let wait = || rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        let snapshot = |favicon: Vec<u8>| PreviewSnapshot {
            tabs: vec![PreviewTabSnapshot {
                id,
                generation,
                url: "https://example.com/".into(),
                favicon: Some(favicon.into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        state.update(Some(&queue), snapshot(bad.clone()), Language::English);
        assert!(state.tabs[0].favicon.is_none());
        wait();
        state.collect_favicons(&ctx);
        assert_eq!(state.tabs[0].favicon_bytes.as_deref(), Some(bad.as_slice()));
        // Repeating the same invalid stream is a no-op, so the UI thread does not decode it again.
        state.update(Some(&queue), snapshot(bad), Language::English);
        assert!(state.tabs[0].favicon.is_none());
        assert!(!state.tabs[0].decoding.pending());
        assert_eq!(state.tabs[0].favicon_bytes.as_deref(), Some(b"not a png".as_slice()));

        let image = image::RgbaImage::from_pixel(16, 16, image::Rgba([20, 120, 220, 255]));
        let mut png = Vec::new();
        image
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let mut output = ctx.run_ui(Default::default(), |_| {});
        output.textures_delta.clear();
        state.update(Some(&queue), snapshot(png.clone()), Language::English);
        wait();
        assert!(state.tabs[0].favicon.is_none());
        state.collect_favicons(&ctx);
        assert!(state.tabs[0].favicon.is_some());
        assert_eq!(state.tabs[0].favicon_bytes.as_deref(), Some(png.as_slice()));
        let mut missing = snapshot(Vec::new());
        missing.tabs[0].favicon = None;
        state.update(Some(&queue), missing, Language::English);
        assert!(state.tabs[0].favicon.is_none() && state.tabs[0].favicon_bytes.is_none());
        state.update(Some(&queue), snapshot(png.clone()), Language::English);
        wait();
        state.update(
            Some(&queue),
            snapshot(vec![0; MAX_FAVICON_BYTES + 1]),
            Language::English,
        );
        assert!(state.tabs[0].favicon_bytes.is_none());
        state.update(Some(&queue), snapshot(png), Language::English);
        wait();
        state.tabs[0].command(PreviewAction::Reload);
        state.collect_favicons(&ctx);
        assert!(
            state.tabs[0].favicon.is_none(),
            "a landed old icon must not cross navigation"
        );
    }

    #[test]
    fn the_toolbar_keeps_one_gap_between_its_controls() {
        for width in [720.0_f32, 520.0, 380.0] {
            let narrow = width < 460.0;
            let bar = Rect::from_min_size(Pos2::ZERO, Vec2::new(width, if narrow { 84.0 } else { 46.0 }));
            let rects = toolbar_rects(bar, narrow, width);
            assert!(
                (rects.back.left() - 8.0).abs() < 0.01,
                "width {width}: back at {:?}",
                rects.back
            );
            assert!(
                (bar.right() - rects.external.right() - 8.0).abs() < 0.01,
                "width {width}: external at {:?}",
                rects.external
            );
            if !narrow {
                for (left, right, what) in [
                    (rects.forward.left(), rects.back.right(), "back to forward"),
                    (rects.refresh.left(), rects.forward.right(), "forward to refresh"),
                    (rects.field.left(), rects.refresh.right(), "refresh to field"),
                    (rects.devices.left(), rects.field.right(), "field to devices"),
                    (rects.external.left(), rects.devices.right(), "devices to external"),
                ] {
                    assert!(
                        (left - right - 8.0).abs() < 0.01,
                        "width {width}: {what} gap is {}, expected 8",
                        left - right
                    );
                }
            }
        }
    }

    #[test]
    fn the_localhost_button_leaves_to_localhost_even_with_an_address_draft() {
        let mut state = PreviewState::default();
        assert!(state.add_tab(None));
        state.tabs[0].address = "example.com".to_owned();
        state.tabs[0].dirty_address = true;
        // What the empty-state button does: explicit destination, not the field's draft.
        state.tabs[0].navigate_to("localhost:3000", Language::English);
        assert_eq!(state.tabs[0].url.as_deref(), Some("http://localhost:3000"));
        assert_eq!(state.tabs[0].address, "http://localhost:3000");
        assert!(!state.tabs[0].dirty_address);
        assert_eq!(state.tabs[0].action, PreviewAction::Navigate);
        // Enter in the address field still submits what the person typed there.
        assert!(state.add_tab(None));
        state.tabs[1].address = "example.com".to_owned();
        state.tabs[1].navigate(Language::English);
        assert_eq!(state.tabs[1].url.as_deref(), Some("https://example.com"));
    }

    /// One headless preview frame at a chosen motion time; returns its output plus the shapes.
    fn preview_frame(
        ctx: &Context,
        state: &mut PreviewState,
        icons: &mut IconCache,
        palette: Palette,
        seconds: f64,
        events: Vec<egui::Event>,
        width: f32,
    ) -> (PreviewOutput, Vec<egui::epaint::ClippedShape>) {
        let mut preview_output = None;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 700.0))),
                time: Some(seconds),
                predicted_dt: 1.0 / 60.0,
                events,
                ..Default::default()
            },
            |ui| {
                ui.set_width(width);
                preview_output = Some(draw(ui, state, icons, palette, Language::English, true));
            },
        );
        output.textures_delta.clear();
        (preview_output.expect("the preview drew a frame"), output.shapes)
    }

    fn preview_pointer_button(pos: Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        }
    }

    /// The full-panel backdrop is the stage's outer fill: full width, no corner radius.
    fn backdrop_fill(shapes: &[egui::epaint::ClippedShape], width: f32) -> Option<Color32> {
        shapes.iter().find_map(|clipped| match &clipped.shape {
            egui::Shape::Rect(r)
                if (r.rect.width() - width).abs() < 0.01 && r.corner_radius == egui::CornerRadius::ZERO =>
            {
                Some(r.fill)
            }
            _ => None,
        })
    }

    #[test]
    fn the_phone_toggle_eases_the_stage_and_backdrop_between_the_panel_and_phone_sizes() {
        let palette = Palette::light();
        let ctx = Context::default();
        barehand_ui::install(&ctx, palette.dark);
        motion::set_enabled(&ctx, true);
        let mut state = PreviewState::default();
        assert!(state.add_tab(Some("https://example.com/".into())));
        let mut icons = IconCache::new();
        // Settle at full panel width first: the first use of a fraction starts at its target.
        let settled = preview_frame(&ctx, &mut state, &mut icons, palette, 0.0, Vec::new(), 800.0).0;
        let full = settled.surface.expect("a loaded tab has a native surface").rect;
        assert!(full.width() > 390.0, "expected the full panel width, got {full:?}");
        // Click the Phone width segment of the device track.
        let devices = toolbar_rects(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 46.0)), false, 800.0).devices;
        let phone_button =
            Rect::from_min_size(devices.min + Vec2::new(2.0 + 27.0, 2.0), Vec2::new(27.0, 24.0)).center();
        preview_frame(
            &ctx,
            &mut state,
            &mut icons,
            palette,
            1.0 / 60.0,
            vec![
                egui::Event::PointerMoved(phone_button),
                preview_pointer_button(phone_button, true),
            ],
            800.0,
        );
        preview_frame(
            &ctx,
            &mut state,
            &mut icons,
            palette,
            2.0 / 60.0,
            vec![preview_pointer_button(phone_button, false)],
            800.0,
        );
        assert!(state.phone, "the phone segment click should select phone width");
        // Step the calm clock: the stage narrows and the backdrop tints between the frames, and
        // every step moves the native rectangle with the painted stage.
        let mut rects = Vec::new();
        let mut backdrops = Vec::new();
        for step in 3..=20 {
            let t = step as f64 / 60.0;
            let (out, shapes) = preview_frame(&ctx, &mut state, &mut icons, palette, t, Vec::new(), 800.0);
            rects.push(out.surface.expect("loaded surface").rect);
            if step <= 12 {
                let fill = backdrop_fill(&shapes, 800.0).expect("the stage paints its backdrop");
                backdrops.push(fill);
            }
        }
        let phone_rect = Rect::from_center_size(
            full.center(),
            Vec2::new((full.width() - 24.0).clamp(0.0, 390.0), (full.height() - 32.0).max(0.0)),
        );
        let mid_widths: Vec<f32> = rects.iter().take(5).map(Rect::width).collect();
        assert!(
            mid_widths[0] < full.width() && mid_widths[0] > phone_rect.width(),
            "the first stepped frame should be mid-flight between the panel and phone widths: {mid_widths:?}"
        );
        assert!(
            mid_widths.windows(2).all(|w| w[1] <= w[0]),
            "the stage should only narrow while opening phone width: {mid_widths:?}"
        );
        let last = rects.last().copied().unwrap();
        assert!(
            (last.width() - phone_rect.width()).abs() < 0.01
                && (last.height() - phone_rect.height()).abs() < 0.01
                && (last.center() - full.center()).length() < 0.01,
            "expected the phone-sized stage around the same centre, got {last:?} vs {phone_rect:?}"
        );
        assert_ne!(
            backdrops[0], palette.side,
            "the backdrop should still be leaving the page colour on the early frames: {backdrops:?}"
        );
        let distinct = backdrops.windows(2).filter(|w| w[0] != w[1]).count();
        assert!(
            distinct >= 2,
            "the backdrop should tint while the stage travels: {backdrops:?}"
        );
        // Past the calm clock the backdrop is the side colour and the stage is settled.
        let (out, shapes) = preview_frame(&ctx, &mut state, &mut icons, palette, 1.0, Vec::new(), 800.0);
        assert_eq!(backdrop_fill(&shapes, 800.0), Some(palette.side));
        assert!((out.surface.unwrap().rect.width() - phone_rect.width()).abs() < 0.01);
    }

    fn button_frame(
        ctx: &Context,
        icons: &mut IconCache,
        palette: Palette,
        id: Id,
        seconds: f64,
        active: bool,
    ) -> (Vec<Color32>, Vec<Color32>) {
        button_frame_events(ctx, icons, palette, id, seconds, active, Vec::new())
    }

    fn button_frame_events(
        ctx: &Context,
        icons: &mut IconCache,
        palette: Palette,
        id: Id,
        seconds: f64,
        active: bool,
        events: Vec<egui::Event>,
    ) -> (Vec<Color32>, Vec<Color32>) {
        let rect = Rect::from_min_size(Pos2::new(20.0, 20.0), Vec2::new(27.0, 24.0));
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(200.0, 100.0))),
                time: Some(seconds),
                predicted_dt: 1.0 / 60.0,
                events,
                ..Default::default()
            },
            |ui| {
                icon_button(
                    ui,
                    icons,
                    rect,
                    id,
                    "phone",
                    "Phone width",
                    ButtonStyle::device(palette, active),
                );
            },
        );
        let mut fills = Vec::new();
        let mut inks = Vec::new();
        for clipped in &output.shapes {
            match &clipped.shape {
                egui::Shape::Rect(r) if r.stroke.width == 0.0 => fills.push(r.fill),
                // Icons are cached tinted textures: the vertex colour carries the ink.
                egui::Shape::Mesh(mesh) => {
                    if let Some(vertex) = mesh.vertices.first() {
                        inks.push(vertex.color);
                    }
                }
                _ => {}
            }
        }
        output.textures_delta.clear();
        (fills, inks)
    }

    #[test]
    fn the_selected_device_button_still_shows_hover_and_press_feedback() {
        for motion_enabled in [false, true] {
            let palette = Palette::dark();
            let ctx = Context::default();
            barehand_ui::install(&ctx, palette.dark);
            motion::set_enabled(&ctx, motion_enabled);
            let mut icons = IconCache::new();
            let id = Id::unique(("preview-device-hover-test", motion_enabled as u8));
            let rect = Rect::from_min_size(Pos2::new(20.0, 20.0), Vec2::new(27.0, 24.0));

            // Rest on a selected, unhovered plate; step past the clocks when motion is on.
            let mut resting_fills = Vec::new();
            for step in 0..=20 {
                let (fills, _) = button_frame(&ctx, &mut icons, palette, id, step as f64 / 60.0, true);
                resting_fills = fills;
            }
            assert_eq!(
                resting_fills.len(),
                1,
                "one plate is painted, not stacked plates: {resting_fills:?}"
            );
            let resting = resting_fills[0];
            assert_eq!(resting, palette.press);

            // Hovering the selected segment changes its single plate and keeps it bright.
            let mut hovered_fill = None;
            for step in 1..=20 {
                let (fills, _) = button_frame_events(
                    &ctx,
                    &mut icons,
                    palette,
                    id,
                    1.0 + step as f64 / 60.0,
                    true,
                    vec![egui::Event::PointerMoved(rect.center())],
                );
                assert_eq!(fills.len(), 1);
                hovered_fill = fills.last().copied();
            }
            let hovered_fill = hovered_fill.expect("a plate was painted while hovered");
            assert_ne!(
                hovered_fill, resting,
                "a selected device must still show hover feedback"
            );
            assert!(alpha(hovered_fill) > alpha(resting));

            // Pressing the selected segment also shows press feedback (plate wash and scale).
            let mut visual_width = rect.width();
            for step in 0..=20 {
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(200.0, 100.0))),
                        time: Some(3.0 + step as f64 / 60.0),
                        predicted_dt: 1.0 / 60.0,
                        events: if step == 0 {
                            vec![
                                egui::Event::PointerMoved(rect.center()),
                                preview_pointer_button(rect.center(), true),
                            ]
                        } else {
                            vec![]
                        },
                        ..Default::default()
                    },
                    |ui| {
                        icon_button(
                            ui,
                            &mut icons,
                            rect,
                            id,
                            "phone",
                            "Phone width",
                            ButtonStyle::device(palette, true),
                        );
                    },
                );
                for clipped in &output.shapes {
                    if let egui::Shape::Rect(r) = &clipped.shape
                        && r.stroke.width == 0.0
                    {
                        visual_width = r.rect.width();
                    }
                }
                output.textures_delta.clear();
            }
            assert!(
                visual_width < rect.width() - 0.5,
                "press scales the selected device plate: {visual_width} vs {}",
                rect.width()
            );
        }
    }
    fn alpha(color: Color32) -> u8 {
        color.a()
    }

    #[test]
    fn the_device_buttons_ease_the_active_plate_and_ink_in_and_out() {
        let palette = Palette::dark();
        let ctx = Context::default();
        barehand_ui::install(&ctx, palette.dark);
        motion::set_enabled(&ctx, true);
        let mut icons = IconCache::new();
        let id = Id::unique(("preview-device-test", "phone"));

        // Inactive: the shared quiet button rests transparent with the muted ink.
        let (fills, inks) = button_frame(&ctx, &mut icons, palette, id, 0.0, false);
        assert_eq!(
            fills.last().copied(),
            Some(Color32::TRANSPARENT),
            "a quiet device rests transparent"
        );
        let muted_ink = inks.last().copied().expect("the device paints its icon");
        assert_ne!(muted_ink, palette.ink);

        // Active: the press plate and ink first appear eased over the clock, not at once.
        let mut active_alpha = Vec::new();
        let mut active_ink = Vec::new();
        for step in 1..=10 {
            let t = step as f64 / 60.0;
            let (fills, inks) = button_frame(&ctx, &mut icons, palette, id, t, true);
            let plate = *fills.last().expect("paint_button always paints a plate");
            active_alpha.push(alpha(plate));
            active_ink.push(inks.last().copied().expect("icon painted"));
        }
        assert!(
            active_alpha[0] < *active_alpha.last().expect("ten active frames"),
            "the first active frame must be a part of the plate, not the whole: {active_alpha:?}"
        );
        assert!(
            active_alpha.windows(2).all(|w| w[1] >= w[0]) && active_alpha[2] > active_alpha[0],
            "the active plate should only grow while activating: {active_alpha:?}"
        );
        assert_eq!(
            active_alpha.last().copied(),
            Some(alpha(palette.press)),
            "an active device settles on the full press plate"
        );
        assert_eq!(
            active_ink.last().copied(),
            Some(palette.ink),
            "active ink settles on the full ink colour"
        );

        // Deactivating eases back: present shortly after the click, gone once released.
        let (fills, _) = button_frame(&ctx, &mut icons, palette, id, 0.25, false);
        let leaving = *fills.last().unwrap();
        assert!(
            alpha(leaving) > 0 && leaving != palette.press,
            "the plate should fade out over the slide clock: {leaving:?}"
        );
        let (fills, _) = button_frame(&ctx, &mut icons, palette, id, 0.5, false);
        assert_eq!(
            fills.last().copied(),
            Some(Color32::TRANSPARENT),
            "the active plate is gone once released"
        );
    }

    #[test]
    fn escape_restores_the_committed_address_and_clears_the_dirty_flag() {
        let palette = Palette::light();
        let ctx = Context::default();
        barehand_ui::install(&ctx, palette.dark);
        motion::set_enabled(&ctx, false);
        let mut state = PreviewState::default();
        assert!(state.add_tab(Some("https://example.com/".into())));
        let tab_id = state.tabs[0].id;
        let address_id = Id::unique(("preview-address", tab_id));
        let mut icons = IconCache::new();

        let run = |time: f64, events: Vec<egui::Event>, state: &mut PreviewState, icons: &mut IconCache| {
            let escape_sent = events.iter().any(|event| {
                matches!(
                    event,
                    egui::Event::Key {
                        key: egui::Key::Escape,
                        pressed: true,
                        ..
                    }
                )
            });
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 700.0))),
                    time: Some(time),
                    predicted_dt: 1.0 / 60.0,
                    events,
                    ..Default::default()
                },
                |ui| {
                    ui.set_width(800.0);
                    let _ = draw(ui, state, icons, palette, Language::English, true);
                    if escape_sent {
                        assert!(
                            !ui.input(|input| input.key_pressed(egui::Key::Escape)),
                            "the field must consume Escape so later handlers do not also act on it"
                        );
                    }
                },
            );
            output.textures_delta.clear();
        };
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };

        // Click into the field with real pointer events, then give focus a frame to lock its filter.
        let field = toolbar_rects(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 46.0)), false, 800.0).field;
        let click = field.center();
        run(0.0, vec![], &mut state, &mut icons);
        run(
            1.0 / 60.0,
            vec![egui::Event::PointerMoved(click), preview_pointer_button(click, true)],
            &mut state,
            &mut icons,
        );
        run(
            2.0 / 60.0,
            vec![preview_pointer_button(click, false)],
            &mut state,
            &mut icons,
        );
        assert!(
            ctx.memory(|memory| memory.has_focus(address_id)),
            "the click focused the field"
        );
        assert!(state.address_focused);

        // Type a draft without submitting it.
        run(
            3.0 / 60.0,
            vec![egui::Event::Text("/unsent-draft".into())],
            &mut state,
            &mut icons,
        );
        assert!(state.tabs[0].dirty_address, "typing marks the draft dirty");
        assert_ne!(state.tabs[0].address, "https://example.com/");
        assert_eq!(state.tabs[0].url.as_deref(), Some("https://example.com/"));

        // A bare Escape must restore the committed URL and clear the dirty draft.
        state.tabs[0].error = Some("invalid draft".into());
        run(4.0 / 60.0, vec![key(egui::Key::Escape)], &mut state, &mut icons);
        assert_eq!(state.tabs[0].address, "https://example.com/");
        assert!(!state.tabs[0].dirty_address);
        assert!(state.tabs[0].error.is_none());
        assert!(!state.address_focused);
        assert!(!ctx.memory(|memory| memory.has_focus(address_id)));
    }
}
