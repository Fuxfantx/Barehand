//! Temporary HTTP(S) browsing in the workbench; only the two most recently used pages stay live.
//! Tab metadata is bounded and session-local. WebView2 remains the system browser engine.

use std::collections::VecDeque;
use std::io::Cursor;
use std::net::{IpAddr, Ipv6Addr};

use barehand_core::config::Language;
use barehand_platform::webview::{MAX_BROWSER_TABS, PreviewAction, PreviewSnapshot};
use barehand_ui::icons::IconCache;
use barehand_ui::theme::Palette;
use barehand_ui::widgets::ButtonKind;
use barehand_ui::{fonts, theme, widgets};
use egui::{Context, FontId, Id, Pos2, Rect, Sense, Stroke, StrokeKind, TextureHandle, Ui, Vec2};

use super::{PreviewSurface, i18n::t};

const MAX_ADDRESS_BYTES: usize = 8192;
const MAX_SAVED_SESSIONS: usize = 8;
const MAX_FAVICON_BYTES: usize = 256 * 1024;
const MAX_FAVICON_EDGE: u32 = 1024;
const MAX_FAVICON_ALLOC: u64 = 8 * 1024 * 1024;

/// Shared compact treatment for Workbench-owned single-line fields: the Files filter and this
/// address field, for the Git panel to mirror. The height includes the hairline on both sides.
pub(super) const WORKBENCH_FIELD_HEIGHT: f32 = 30.0;
pub(super) const WORKBENCH_FIELD_RADIUS: u8 = 10;
pub(super) const WORKBENCH_FIELD_INSET_X: f32 = 12.0;

struct BrowserTab {
    id: u64,
    address: String,
    url: Option<String>,
    title: String,
    generation: u64,
    action: PreviewAction,
    back: bool,
    forward: bool,
    loading: bool,
    live: bool,
    dirty_address: bool,
    error: Option<String>,
    /// The last favicon input considered, including bytes that failed to decode, so a bad
    /// favicon is not decoded again on every snapshot update.
    favicon_bytes: Option<Vec<u8>>,
    favicon: Option<TextureHandle>,
}

impl BrowserTab {
    fn blank(id: u64) -> Self {
        Self {
            id,
            address: String::new(),
            url: None,
            title: String::new(),
            generation: 0,
            action: PreviewAction::Navigate,
            back: false,
            forward: false,
            loading: false,
            live: false,
            dirty_address: false,
            error: None,
            favicon_bytes: None,
            favicon: None,
        }
    }

    fn navigate(&mut self, language: Language) {
        let input = if self.address.trim().is_empty() {
            "localhost:3000"
        } else {
            &self.address
        };
        match preview_url(input, language) {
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
        self.action = action;
        self.generation = self.generation.wrapping_add(1);
        self.loading = true;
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
pub(super) struct BrowserTabView {
    pub index: usize,
    pub label: String,
    pub favicon: Option<TextureHandle>,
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
        for tab in &mut self.tabs {
            tab.live = false;
            tab.back = false;
            tab.forward = false;
            tab.loading = false;
        }
        // Saved tabs are metadata until their context returns; a favicon's decoded bytes and GPU
        // texture are not needed while the tab is parked. The next live snapshot repopulates both
        // from the favicon bytes the host still keeps for the tab.
        let mut parked = std::mem::take(&mut self.tabs);
        for tab in &mut parked {
            tab.favicon_bytes = None;
            tab.favicon = None;
        }
        self.saved.push_back(SavedTabs {
            context: self.context.take(),
            tabs: parked,
            selected: self.selected,
        });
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

    pub(super) fn retained(&self) -> Vec<u64> {
        self.tabs.iter().map(|tab| tab.id).collect()
    }

    pub(super) fn add_tab(&mut self, url: Option<String>) -> bool {
        if self.tabs.len() >= MAX_BROWSER_TABS {
            return false;
        }
        let mut tab = BrowserTab::blank(self.next_id);
        self.next_id = self.next_id.wrapping_add(1).max(1);
        if let Some(url) = url {
            tab.address.clone_from(&url);
            tab.url = Some(url);
            tab.command(PreviewAction::Navigate);
        }
        self.tabs.push(tab);
        self.selected = self.tabs.len() - 1;
        self.focus_address = self.tabs[self.selected].url.is_none();
        true
    }

    pub(super) fn close_tab(&mut self, at: usize) {
        if at >= self.tabs.len() {
            return;
        }
        self.tabs.remove(at);
        if at < self.selected {
            self.selected -= 1;
        }
        self.selected = self.selected.min(self.tabs.len().saturating_sub(1));
    }

    pub(super) fn has_tabs(&self) -> bool {
        !self.tabs.is_empty()
    }

    pub(super) fn select(&mut self, index: usize) {
        if index < self.tabs.len() {
            self.selected = index;
        }
    }

    pub(super) fn selected_label(&self, language: Language) -> Option<String> {
        self.tabs.get(self.selected).map(|tab| tab.label(language).to_owned())
    }

    pub(super) fn selected_favicon(&self) -> Option<TextureHandle> {
        self.tabs.get(self.selected).and_then(|tab| tab.favicon.clone())
    }

    /// The browser tabs as the Workbench selector needs them: one lightweight descriptor per tab.
    pub(super) fn selector_tabs(&self, language: Language) -> Vec<BrowserTabView> {
        self.tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| BrowserTabView {
                index,
                label: tab.label(language).to_owned(),
                favicon: tab.favicon.clone(),
                selected: index == self.selected,
            })
            .collect()
    }

    /// Returns true when a file-document popup should bring the Preview page forward.
    pub(super) fn update(&mut self, ctx: &Context, state: PreviewSnapshot, language: Language) -> bool {
        let selected_id = self.tabs_id_selected();
        for tab in &mut self.tabs {
            let Some(snapshot) = state.tabs.iter().find(|s| s.id == tab.id) else {
                if tab.live {
                    tab.live = false;
                    tab.loading = false;
                    tab.back = false;
                    tab.forward = false;
                }
                continue;
            };
            if snapshot.generation != tab.generation {
                continue;
            }
            tab.live = true;
            tab.back = snapshot.can_go_back;
            tab.forward = snapshot.can_go_forward;
            tab.loading = snapshot.loading;
            tab.title.clone_from(&snapshot.title);
            if let Some(bytes) = snapshot.favicon.as_deref()
                && tab.favicon_bytes.as_deref() != Some(bytes)
            {
                // Decode at most once per distinct favicon stream, even when the stream is
                // corrupt or outside the decode budget. A later good favicon replaces both.
                tab.favicon = favicon_texture(ctx, tab.id, bytes);
                tab.favicon_bytes = Some(bytes.to_vec());
            }
            if snapshot.error.is_some() || !tab.dirty_address {
                tab.error.clone_from(&snapshot.error);
            }
            if !snapshot.url.is_empty() {
                if !tab.dirty_address && !(selected_id == Some(tab.id) && self.address_focused) {
                    tab.address.clone_from(&snapshot.url);
                }
                tab.url = Some(snapshot.url.clone());
            }
        }
        if let Some((source, shortcut)) = state.shortcut
            && self.tabs.get(self.selected).is_some_and(|tab| tab.id == source)
        {
            use barehand_platform::webview::PreviewShortcut;
            match shortcut {
                PreviewShortcut::Address => self.focus_address = true,
                PreviewShortcut::NewTab => {
                    self.add_tab(None);
                }
                PreviewShortcut::CloseTab => self.close_tab(self.selected),
                PreviewShortcut::NextTab | PreviewShortcut::PreviousTab => {
                    let count = self.tabs.len();
                    if count == 0 {
                        return false;
                    }
                    self.selected = (self.selected
                        + if shortcut == PreviewShortcut::PreviousTab {
                            count - 1
                        } else {
                            1
                        })
                        % count;
                }
                PreviewShortcut::Reload => self.tabs[self.selected].command(PreviewAction::Reload),
                PreviewShortcut::Back => {
                    if self.tabs[self.selected].back {
                        self.tabs[self.selected].command(PreviewAction::Back);
                    }
                }
                PreviewShortcut::Forward => {
                    if self.tabs[self.selected].forward {
                        self.tabs[self.selected].command(PreviewAction::Forward);
                    }
                }
            }
        }
        if let Some((source, url)) = state.popup
            && (source == 0 || self.tabs.iter().any(|tab| tab.id == source))
            && let Ok(url) = preview_url(&url, language)
        {
            if self.add_tab(Some(url)) {
                return source == 0;
            }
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
        false
    }

    fn tabs_id_selected(&self) -> Option<u64> {
        self.tabs.get(self.selected).map(|tab| tab.id)
    }

    fn shortcuts(&mut self, ctx: &Context) {
        use egui::{Key, Modifiers};
        let (address, new, close, previous, next, reload, back, forward) = ctx.input_mut(|i| {
            (
                i.consume_key(Modifiers::CTRL, Key::L),
                i.consume_key(Modifiers::CTRL, Key::T),
                i.consume_key(Modifiers::CTRL, Key::W),
                i.consume_key(Modifiers::CTRL | Modifiers::SHIFT, Key::Tab),
                i.consume_key(Modifiers::CTRL, Key::Tab),
                i.consume_key(Modifiers::CTRL, Key::R) || i.consume_key(Modifiers::NONE, Key::F5),
                i.consume_key(Modifiers::ALT, Key::ArrowLeft),
                i.consume_key(Modifiers::ALT, Key::ArrowRight),
            )
        });
        if new {
            self.add_tab(None);
        }
        if close {
            self.close_tab(self.selected);
        }
        if address {
            self.focus_address = true;
        }
        if next || previous {
            let count = self.tabs.len();
            if count == 0 {
                return;
            }
            self.selected = (self.selected + if previous { count - 1 } else { 1 }) % count;
        }
        if self.tabs.is_empty() {
            return;
        }
        let tab = &mut self.tabs[self.selected];
        if reload {
            tab.command(PreviewAction::Reload);
        }
        if back && tab.back {
            tab.command(PreviewAction::Back);
        }
        if forward && tab.forward {
            tab.command(PreviewAction::Forward);
        }
    }
}

/// Keep address parsing small and unambiguous; WebView2 does standards-level URL parsing.
/// Bare public hosts default to HTTPS, loopback/private IPs to HTTP. Never accept credentials,
/// shell protocols, drive paths, whitespace or backslash browser-normalisation surprises.
fn favicon_texture(ctx: &Context, tab: u64, bytes: &[u8]) -> Option<TextureHandle> {
    // The WebView2 host bounds the stream at 256 KiB and always asks for PNG. Decode it once when
    // it changes, then keep a 32-px texture: the Workbench paints it at 16 px.
    // Favicons come from web content, so apply the same kind of header/alloc budget as local
    // images before decoding on the UI thread instead of accepting the default 512 MiB.
    if bytes.is_empty() || bytes.len() > MAX_FAVICON_BYTES {
        return None;
    }
    let mut reader = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format().ok()?;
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
    let pixels = egui::ColorImage::from_rgba_unmultiplied([width as usize, height as usize], image.as_raw());
    Some(ctx.load_texture(format!("preview-favicon-{tab}"), pixels, egui::TextureOptions::LINEAR))
}

fn preview_url(input: &str, language: Language) -> Result<String, String> {
    let invalid = || {
        t(
            language,
            "Enter an HTTP(S) address, such as example.com or localhost:3000, without credentials or spaces.",
            "请输入 HTTP(S) 地址，例如 example.com 或 localhost:3000；不要包含登录信息或空格。",
        )
        .to_owned()
    };
    let typed = input.trim();
    if typed.is_empty()
        || typed.len() > MAX_ADDRESS_BYTES
        || typed.chars().any(|c| c.is_whitespace() || c.is_control() || c == '\\')
    {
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
}

pub(super) fn draw(
    ui: &mut Ui,
    state: &mut PreviewState,
    icons: &mut IconCache,
    palette: Palette,
    language: Language,
    host_error: Option<&str>,
    interactive: bool,
) -> PreviewOutput {
    ui.spacing_mut().item_spacing.y = 0.0;
    let mut output = PreviewOutput {
        surface: None,
        terminal: false,
        external: None,
    };
    if interactive {
        state.shortcuts(ui.ctx());
    }
    if state.tabs.is_empty() {
        let ctx = ui.ctx().clone();
        let available = ui.available_size();
        let rect = Rect::from_min_size(ui.cursor().min, available);
        let painter = ui.painter().clone();
        icons.paint_optical(
            &ctx,
            &painter,
            "globe",
            Rect::from_center_size(Pos2::new(rect.center().x, rect.top() + 96.0), Vec2::splat(26.0)),
            palette.muted,
        );
        let text = widgets::layout_text(
            &ctx,
            t(language, "No browser tabs yet.", "还没有浏览器标签页。"),
            FontId::new(14.0, fonts::named(fonts::SEMIBOLD)),
            palette.ink,
            available.x - 48.0,
            Some(21.0),
        );
        widgets::paint_galley(
            &painter,
            Pos2::new(rect.center().x - text.size().x * 0.5, rect.top() + 118.0),
            text,
        );
        let detail = widgets::layout_text(
            &ctx,
            t(
                language,
                "Use New tab in the Workbench selector to open one.",
                "在 Workbench 选择器中使用“新标签页”打开一个。",
            ),
            FontId::new(12.5, fonts::regular()),
            palette.muted,
            (available.x - 64.0).max(120.0),
            Some(18.0),
        );
        widgets::paint_galley(
            &painter,
            Pos2::new(rect.center().x - detail.size().x * 0.5, rect.top() + 143.0),
            detail,
        );
        return output;
    }
    let width = ui.available_width();
    let narrow = width < 460.0;
    let (bar, _) = ui.allocate_exact_size(Vec2::new(width, if narrow { 84.0 } else { 46.0 }), Sense::hover());
    let painter = ui.painter().clone();
    let y = if narrow { bar.bottom() - 21.0 } else { bar.center().y };
    let button = |x| Rect::from_center_size(Pos2::new(x, y), Vec2::splat(28.0));
    let back = button(bar.left() + 22.0);
    let forward = button(back.right() + 16.0);
    let refresh = button(forward.right() + 16.0);
    let external = button(bar.right() - 22.0);
    let devices = Rect::from_center_size(Pos2::new(external.left() - 34.0, y), Vec2::new(58.0, 28.0));
    let field = if narrow {
        Rect::from_min_size(
            bar.min + Vec2::splat(8.0),
            Vec2::new((width - 16.0).max(1.0), WORKBENCH_FIELD_HEIGHT),
        )
    } else {
        Rect::from_min_max(
            Pos2::new(refresh.right() + 6.0, y - WORKBENCH_FIELD_HEIGHT * 0.5),
            Pos2::new(devices.left() - 6.0, y + WORKBENCH_FIELD_HEIGHT * 0.5),
        )
    };
    let retained = state.retained();
    let tab = &mut state.tabs[state.selected];
    if icon_button(
        ui,
        icons,
        back,
        Id::unique("preview-back"),
        "back",
        t(language, "Back · Alt+Left", "后退 · Alt+←"),
        false,
        tab.back,
        palette,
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
        false,
        tab.forward,
        palette,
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
        false,
        tab.url.is_some(),
        palette,
    ) {
        tab.command(PreviewAction::Reload);
    }
    let address_id = Id::unique(("preview-address", tab.id));
    let focused = ui.ctx().memory(|m| m.has_focus(address_id));
    painter.rect_filled(
        field,
        f32::from(WORKBENCH_FIELD_RADIUS),
        if focused { palette.bg } else { palette.fill },
    );
    if focused {
        painter.rect_stroke(
            field,
            f32::from(WORKBENCH_FIELD_RADIUS),
            Stroke::new(1.0, palette.accent),
            StrokeKind::Inside,
        );
    }
    let response = ui
        .scope_builder(egui::UiBuilder::new().max_rect(field), |ui| {
            // The theme floors a TextEdit at the 34 px control height; this scope lets the address
            // field take the shared compact height without changing the rest of the toolbar.
            ui.spacing_mut().interact_size.y = WORKBENCH_FIELD_HEIGHT;
            ui.put(
                field,
                egui::TextEdit::singleline(&mut tab.address)
                    .id(address_id)
                    .hint_text("example.com / localhost:3000")
                    .font(FontId::new(13.0, fonts::regular()))
                    .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(WORKBENCH_FIELD_INSET_X as i8, 0)))
                    .align(egui::Align2::LEFT_CENTER)
                    .min_size(field.size())
                    .desired_width(field.width())
                    .char_limit(MAX_ADDRESS_BYTES),
            )
        })
        .inner;
    if state.focus_address {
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
    state.address_focused = response.has_focus();
    tab.dirty_address |= response.changed();
    if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
        tab.navigate(language);
    }
    if response.has_focus() && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        tab.address = tab.url.clone().unwrap_or_default();
        tab.dirty_address = false;
        response.surrender_focus();
    }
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
            state.phone == (index == 1),
            true,
            palette,
        ) {
            state.phone = index == 1;
        }
    }
    if icon_button(
        ui,
        icons,
        external,
        Id::unique("preview-external"),
        "external",
        t(language, "Open in your browser", "在浏览器中打开"),
        false,
        tab.url.is_some(),
        palette,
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
    let problem = tab.error.as_deref().or(host_error);
    let (outer, _) = ui.allocate_exact_size(ui.available_size().max(Vec2::ZERO), Sense::hover());
    let stage = Rect::from_min_max(
        outer.min,
        Pos2::new(
            outer.right(),
            (outer.bottom() - if problem.is_some() { 32.0 } else { 0.0 }).max(outer.top()),
        ),
    );
    painter.rect_filled(
        outer,
        0.0,
        if state.phone && tab.url.is_some() {
            palette.side
        } else {
            palette.bg
        },
    );
    let stage = if state.phone && tab.url.is_some() {
        Rect::from_center_size(
            stage.center(),
            Vec2::new(
                (stage.width() - 24.0).clamp(0.0, 390.0),
                (stage.height() - 32.0).max(0.0),
            ),
        )
    } else {
        stage
    };
    if let Some(problem) = problem {
        let band = Rect::from_min_max(
            Pos2::new(outer.left(), stage.bottom().max(outer.bottom() - 32.0)),
            outer.max,
        );
        let text = widgets::truncated_line(
            ui.ctx(),
            problem,
            FontId::new(12.0, fonts::regular()),
            palette.red,
            (band.width() - 24.0).max(0.0),
        );
        widgets::paint_galley_text_band_centered(
            &painter.with_clip_rect(band),
            band.left() + 12.0,
            band.center().y,
            text,
        );
        ui.interact(band, Id::unique("preview-problem"), Sense::hover())
            .on_hover_text(problem);
    }
    if let Some(url) = &tab.url {
        output.surface = Some(PreviewSurface {
            rect: stage,
            id: tab.id,
            url: url.clone(),
            generation: tab.generation,
            action: tab.action,
            retained,
        });
    } else {
        ui.scope_builder(egui::UiBuilder::new().max_rect(stage.shrink2(Vec2::new(24.0, 0.0))), |ui| {
            ui.set_clip_rect(stage.intersect(ui.clip_rect()));
            ui.vertical_centered(|ui| {
                ui.add_space(((stage.height() - 190.0) * 0.5).max(16.0));
                let (icon, _) = ui.allocate_exact_size(Vec2::splat(44.0), Sense::hover());
                ui.painter().rect_filled(icon, 12.0, palette.fill_strong);
                icons.paint_optical(ui.ctx(), ui.painter(), "globe", Rect::from_center_size(icon.center(), Vec2::splat(22.0)), palette.muted);
                ui.add_space(10.0);
                ui.label(egui::RichText::new(t(language, "Preview a site", "预览网页")).font(FontId::new(15.0, fonts::named(fonts::SEMIBOLD))).color(palette.ink));
                ui.add_space(4.0);
                ui.add(egui::Label::new(egui::RichText::new(t(language,
                "Open a website above, or start a local dev server in Shell. Tabs are temporary; inactive pages may reload to save memory.",
                    "在上方输入网址，或在 Shell 中启动本地开发服务器。标签页临时保留；非活动页面可能重新加载以节省内存。")).size(13.0).color(palette.muted)).wrap());
                ui.add_space(14.0);
                if empty_button(ui, t(language, "Open localhost:3000", "打开 localhost:3000"), true, palette) { tab.navigate(language); }
                ui.add_space(6.0);
                if empty_button(ui, t(language, "Open Shell", "打开 Shell"), false, palette) { output.terminal = true; }
            });
        });
    }
    output
}

fn empty_button(ui: &mut Ui, label: &str, primary: bool, palette: Palette) -> bool {
    let font = FontId::new(13.0, fonts::regular());
    let width = widgets::line(ui.ctx(), label, font.clone(), palette.ink).size().x + 24.0;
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

#[allow(clippy::too_many_arguments)]
fn icon_button(
    ui: &mut Ui,
    icons: &mut IconCache,
    rect: Rect,
    id: Id,
    icon: &str,
    label: &str,
    active: bool,
    enabled: bool,
    palette: Palette,
) -> bool {
    let response = ui.interact(rect, id, if enabled { Sense::click() } else { Sense::hover() });
    let color = if active {
        ui.painter()
            .rect_filled(rect, theme::control_radius(rect.height()), palette.press);
        palette.ink
    } else if enabled {
        widgets::paint_button(ui, rect, &response, ButtonKind::Quiet, palette)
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
    fn refuses_ambiguous_and_non_web_addresses() {
        for input in [
            "",
            "https://",
            "//example.com",
            "https://user:password@example.com/",
            "javascript:alert(1)",
            "data:text/html,test",
            "file:///C:/a.html",
            "mailto:a@b.com",
            "ftp://example.com",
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
            "C:\\file.html",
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
            preview_url("ftp://a", Language::Chinese)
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
        assert!(!state.retained().contains(&first));
        while !state.tabs.is_empty() {
            state.close_tab(state.selected);
        }
        assert!(state.tabs.is_empty());
        assert_eq!(state.selected, 0);
        assert!(state.retained().is_empty());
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
        state.tabs[0].live = true;
        state.tabs[0].favicon_bytes = Some(vec![1, 2, 3]);
        state.add_tab(None);
        state.ensure_context(Some("two"));
        assert!(state.tabs.is_empty(), "a new conversation starts with no browser tabs");
        assert!(!state.retained().contains(&first));
        state.ensure_context(Some("one"));
        assert_eq!(state.tabs.len(), 2);
        assert_eq!(state.selected, 1);
        assert_eq!(state.tabs[0].id, first);
        assert_eq!(state.tabs[0].url.as_deref(), Some("https://example.com"));
        assert!(!state.tabs[0].back);
        assert!(!state.tabs[0].live);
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
        let ctx = Context::default();
        state.update(&ctx, snapshot(0), Language::English);
        assert_eq!(state.tabs[0].url.as_deref(), Some("https://example.com"));
        state.tabs[0].address = "an unsent draft".into();
        state.tabs[0].dirty_address = true;
        state.update(&ctx, snapshot(1), Language::English);
        assert_eq!(state.tabs[0].address, "an unsent draft");
        assert_eq!(state.tabs[0].url.as_deref(), Some("https://example.org/redirect"));
        assert!(state.tabs[0].back);
        state.update(&ctx, PreviewSnapshot::default(), Language::English);
        assert!(!state.tabs[0].back);
        assert!(!state.tabs[0].loading);
    }

    #[test]
    fn stale_popups_are_ignored_and_tab_exhaustion_is_explicit() {
        let mut state = PreviewState::default();
        assert!(state.add_tab(None));
        let popup = |id| PreviewSnapshot {
            popup: Some((id, "https://example.com/".into())),
            ..Default::default()
        };
        let ctx = Context::default();
        state.update(&ctx, popup(42), Language::English);
        assert_eq!(state.tabs.len(), 1);
        let id = state.tabs[0].id;
        state.update(&ctx, popup(id), Language::English);
        assert_eq!(state.tabs.len(), 2);
        while state.add_tab(None) {}
        state.update(&ctx, popup(id), Language::English);
        assert!(
            state.tabs[state.selected]
                .error
                .as_deref()
                .unwrap()
                .contains("Eight tabs")
        );
    }

    #[test]
    fn browser_chrome_fits_narrow_and_wide_drawers_in_both_palettes() {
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
                        let result = draw(ui, &mut state, &mut icons, palette, Language::English, None, true);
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
                        assert_eq!(surface.retained.len(), MAX_BROWSER_TABS);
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
    fn webview_favicon_bytes_become_a_small_texture() {
        let image = image::RgbaImage::from_pixel(64, 64, image::Rgba([220, 40, 60, 255]));
        let mut png = Vec::new();
        image
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let ctx = Context::default();
        let mut loaded = None;
        let mut output = ctx.run_ui(Default::default(), |ui| {
            loaded = favicon_texture(ui.ctx(), 7, &png);
        });
        output.textures_delta.clear();
        let texture = loaded.expect("a valid PNG favicon");
        assert_eq!(texture.size_vec2(), Vec2::new(32.0, 32.0));
        assert!(favicon_texture(&ctx, 8, b"not an image").is_none());
        let oversized = image::RgbaImage::from_pixel(MAX_FAVICON_EDGE + 1, 8, image::Rgba([220, 40, 60, 255]));
        let mut oversized_png = Vec::new();
        oversized
            .write_to(&mut std::io::Cursor::new(&mut oversized_png), image::ImageFormat::Png)
            .unwrap();
        assert!(favicon_texture(&ctx, 9, &oversized_png).is_none());
        assert!(favicon_texture(&ctx, 10, &vec![0; MAX_FAVICON_BYTES + 1]).is_none());
    }

    #[test]
    fn failed_favicon_bytes_are_remembered_and_a_later_good_favicon_replaces_them() {
        let ctx = Context::default();
        let mut state = PreviewState::default();
        assert!(state.add_tab(Some("https://example.com/".into())));
        let id = state.tabs[0].id;
        let generation = state.tabs[0].generation;
        let bad = b"not a png".to_vec();
        let snapshot = |favicon| PreviewSnapshot {
            tabs: vec![PreviewTabSnapshot {
                id,
                generation,
                url: "https://example.com/".into(),
                favicon: Some(favicon),
                ..Default::default()
            }],
            ..Default::default()
        };
        state.update(&ctx, snapshot(bad.clone()), Language::English);
        assert!(state.tabs[0].favicon.is_none());
        assert_eq!(state.tabs[0].favicon_bytes.as_deref(), Some(bad.as_slice()));
        // Repeating the same invalid stream is a no-op, so the UI thread does not decode it again.
        state.update(&ctx, snapshot(bad), Language::English);
        assert!(state.tabs[0].favicon.is_none());
        assert_eq!(state.tabs[0].favicon_bytes.as_deref(), Some(b"not a png".as_slice()));

        let image = image::RgbaImage::from_pixel(16, 16, image::Rgba([20, 120, 220, 255]));
        let mut png = Vec::new();
        image
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let mut output = ctx.run_ui(Default::default(), |_| {});
        output.textures_delta.clear();
        state.update(&ctx, snapshot(png.clone()), Language::English);
        assert!(state.tabs[0].favicon.is_some());
        assert_eq!(state.tabs[0].favicon_bytes.as_deref(), Some(png.as_slice()));
    }
}
