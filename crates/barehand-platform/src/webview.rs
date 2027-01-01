//! System WebView2 host. COM objects stay on one STA; the UI exchanges bounded plain state.
use std::ffi::c_void;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_FAVICON_IMAGE_FORMAT_PNG, COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN,
    COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL,
    COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
    COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC, CreateCoreWebView2EnvironmentWithOptions, ICoreWebView2,
    ICoreWebView2_11, ICoreWebView2_15, ICoreWebView2_19, ICoreWebView2ContextMenuRequestedEventArgs,
    ICoreWebView2Controller, ICoreWebView2Deferral, ICoreWebView2Environment, ICoreWebView2EnvironmentOptions,
};
use webview2_com::{
    AcceleratorKeyPressedEventHandler, CoTaskMemPWSTR, ContextMenuRequestedEventHandler,
    CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler,
    DocumentTitleChangedEventHandler, FaviconChangedEventHandler, FocusChangedEventHandler, GetFaviconCompletedHandler,
    HistoryChangedEventHandler, NavigationCompletedEventHandler, NavigationStartingEventHandler,
    NewWindowRequestedEventHandler, SourceChangedEventHandler,
};
use windows::Win32::Foundation::{E_POINTER, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{CombineRgn, CreateRectRgn, CreateRoundRectRgn, RGN_DIFF, RGN_ERROR, SetWindowRgn};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, GetKeyState, SetFocus, VK_CONTROL, VK_MENU, VK_SHIFT};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetForegroundWindow, GetMessageW, MSG, PM_NOREMOVE, PeekMessageW,
    PostThreadMessageW, SW_HIDE, SW_SHOWNA, SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPos, ShowWindow, TranslateMessage,
    WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS,
};
use windows::core::Interface;
use windows::core::{BOOL, Owned, PCWSTR, PWSTR, w};

const WM_APP: u32 = 0x8000;
pub const MAX_BROWSER_TABS: usize = 8;
const MAX_LIVE_VIEWS: usize = 2;
pub const MAX_URL_BYTES: usize = 2 * 1024 * 1024;
/// A child window cannot be larger than this in either direction.
const MAX_CONTROLLER_PIXELS: i32 = 8192;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PreviewAction {
    #[default]
    Navigate,
    Back,
    Forward,
    Reload,
}

pub const MAX_FAVICON_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PreviewTabSnapshot {
    pub id: u64,
    pub generation: u64,
    pub url: String,
    pub title: String,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub error: Option<String>,
    /// A PNG returned by WebView2's own favicon cache, if the site has one.
    pub favicon: Option<Arc<[u8]>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewShortcut {
    Address,
    NewTab,
    CloseTab,
    NextTab,
    PreviousTab,
    Reload,
    Back,
    Forward,
}

#[derive(Debug, Default)]
pub struct PreviewSnapshot {
    pub tabs: Vec<PreviewTabSnapshot>,
    pub popup: Option<(u64, String)>,
    pub shortcut: Option<(u64, PreviewShortcut)>,
    pub menu: Option<PageMenu>,
}

impl PreviewSnapshot {
    fn tab_mut(&mut self, id: u64) -> &mut PreviewTabSnapshot {
        if let Some(at) = self.tabs.iter().position(|s| s.id == id) {
            return &mut self.tabs[at];
        }
        if self.tabs.len() >= MAX_LIVE_VIEWS {
            self.tabs.remove(0);
        }
        self.tabs.push_mut(PreviewTabSnapshot {
            id,
            ..Default::default()
        })
    }
}

#[derive(Default)]
struct Updates {
    state: PreviewSnapshot,
    dirty: bool,
}

type SharedUpdates = Arc<Mutex<Updates>>;

#[derive(Clone, PartialEq, Eq)]
struct Activation {
    workspace: Option<std::path::PathBuf>,
    id: u64,
    url: String,
    generation: u64,
    action: PreviewAction,
}

/// A popup's full rounded rectangle in physical pixels relative to the preview.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MenuCutout {
    pub edges: [i32; 4],
    pub radius: i32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Layout {
    origin: [i32; 2],
    size: [i32; 2],
    menu: Option<MenuCutout>,
    input_blocked: bool,
}

#[derive(Default)]
struct Pending {
    thread_id: u32,
    layout: Option<Layout>,
    visible: Option<bool>,
    activation: Option<Activation>,
    retained: Option<Vec<u64>>,
    focus_parent: bool,
    close: bool,
    posted: bool,
}

impl Pending {
    fn take_commands(&mut self, thread_id: u32) -> Self {
        // Publish the thread ID only after its Win32 message queue exists. Any commands
        // submitted during startup are already in this first batch, including close.
        std::mem::replace(
            self,
            Self {
                thread_id,
                ..Default::default()
            },
        )
    }

    fn retain_tabs(&mut self, retained: &[u64]) {
        // A close can overtake the first navigation while the runtime starts.
        if self.activation.as_ref().is_some_and(|a| !retained.contains(&a.id)) {
            self.activation = None;
        }
        self.retained = Some(retained.to_vec());
    }

    fn supersedes(&self, id: u64) -> bool {
        self.close || self.activation.is_some() || self.retained.as_ref().is_some_and(|ids| !ids.contains(&id))
    }

    fn has_work(&self) -> bool {
        self.close
            || self.focus_parent
            || self.activation.is_some()
            || self.retained.is_some()
            || self.layout.is_some()
            || self.visible.is_some()
    }
}

#[derive(Default)]
struct Sent {
    retained: Vec<u64>,
    layout: Option<Layout>,
    visible: Option<bool>,
    activation: Option<Activation>,
}

/// The host owns at most two lazy controllers, sharing one system runtime/environment/profile.
/// Least-recently-selected controllers are closed; their UI tabs retain only URL/title strings.
pub struct PreviewHost {
    pending: Arc<Mutex<Pending>>,
    sent: Mutex<Sent>,
    error: Arc<Mutex<Option<String>>>,
    updates: SharedUpdates,
}

impl PreviewHost {
    pub fn new(
        parent: isize,
        user_data: &Path,
        markdown: MarkdownRenderer,
        wake: Box<dyn Fn() + Send + 'static>,
    ) -> Result<Self, String> {
        let pending = Arc::new(Mutex::new(Pending::default()));
        let updates = Arc::new(Mutex::new(Updates::default()));
        let error = Arc::new(Mutex::new(None));
        let thread_pending = Arc::clone(&pending);
        let thread_updates = Arc::clone(&updates);
        let thread_error = Arc::clone(&error);
        let data = user_data.to_path_buf();
        // The STA consumes commands queued before it is ready. Never wait for COM,
        // the filesystem or the native message queue on the UI thread.
        std::thread::Builder::new()
            .name("barehand-webview".into())
            .spawn(move || {
                let wake: Rc<dyn Fn()> = Rc::from(wake as Box<dyn Fn()>);
                let result = run_preview(parent, &data, &thread_pending, thread_updates, wake.clone(), markdown);
                if let Ok(mut pending) = thread_pending.lock() {
                    pending.thread_id = 0;
                }
                if let Err(message) = result {
                    if let Ok(mut slot) = thread_error.lock() {
                        *slot = Some(message);
                    }
                    wake();
                }
            })
            .map_err(|error| format!("Could not start the WebView2 thread: {error}"))?;
        Ok(Self {
            pending,
            sent: Mutex::new(Sent::default()),
            error,
            updates,
        })
    }

    /// Coalesce position, size and cutout as one unit, even during a workbench slide.
    pub fn set_layout(&self, origin: [i32; 2], size: [i32; 2], menu: Option<MenuCutout>, input_blocked: bool) {
        let layout = Layout {
            origin,
            size: size.map(|n| n.clamp(0, MAX_CONTROLLER_PIXELS)),
            menu,
            input_blocked,
        };
        if let Ok(mut sent) = self.sent.lock()
            && sent.layout != Some(layout)
        {
            sent.layout = Some(layout);
            self.post(|p| p.layout = Some(layout));
        }
    }

    pub fn set_visible(&self, visible: bool) {
        if let Ok(mut sent) = self.sent.lock() {
            if sent.visible == Some(visible) {
                return;
            }
            sent.visible = Some(visible);
            self.post(|p| p.visible = Some(visible));
        }
    }

    /// Select a stable UI tab. Generation changes represent explicit user commands, not frames.
    pub fn activate(
        &self,
        id: u64,
        url: &str,
        generation: u64,
        action: PreviewAction,
        retained: &[u64],
        workspace: Option<&Path>,
    ) {
        if id == 0 || url.len() > MAX_URL_BYTES {
            return;
        }
        if let Ok(mut sent) = self.sent.lock() {
            let retained = &retained[..retained.len().min(MAX_BROWSER_TABS)];
            // Compare borrowed values before allocating: an idle frame does not rebuild strings.
            if sent.activation.as_ref().is_some_and(|a| {
                a.id == id
                    && a.generation == generation
                    && a.action == action
                    && a.url == url
                    && a.workspace.as_deref() == workspace
                    && sent.retained == retained
            }) {
                return;
            }
            let activation = Activation {
                workspace: workspace.map(Path::to_owned),
                id,
                url: url.to_owned(),
                generation,
                action,
            };
            sent.retained.clear();
            sent.retained.extend_from_slice(retained);
            sent.activation = Some(activation.clone());
            self.post(|p| {
                p.activation = Some(activation);
                p.retain_tabs(retained);
            });
        }
    }

    /// Prune closed tabs even if the selected tab is empty or the workbench is hidden.
    pub fn retain_tabs(&self, retained: &[u64]) {
        if let Ok(mut sent) = self.sent.lock() {
            let retained = &retained[..retained.len().min(MAX_BROWSER_TABS)];
            if sent.retained == retained {
                return;
            }
            if sent.activation.as_ref().is_some_and(|a| !retained.contains(&a.id)) {
                sent.activation = None;
            }
            sent.retained.clear();
            sent.retained.extend_from_slice(retained);
            self.post(|p| p.retain_tabs(retained));
        }
    }

    /// Never synchronously cross the native child/UI thread boundary from a pointer handler.
    pub fn focus_parent(&self) {
        self.post(|p| p.focus_parent = true);
    }

    pub fn take_snapshot(&self) -> Option<PreviewSnapshot> {
        let mut updates = self.updates.lock().ok()?;
        if !updates.dirty {
            return None;
        }
        updates.dirty = false;
        Some(PreviewSnapshot {
            tabs: updates
                .state
                .tabs
                .iter_mut()
                .map(|tab| {
                    let error = tab.error.take();
                    PreviewTabSnapshot { error, ..tab.clone() }
                })
                .collect(),
            popup: updates.state.popup.take(),
            shortcut: updates.state.shortcut.take(),
            menu: updates.state.menu.take(),
        })
    }

    pub fn take_error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|mut slot| slot.take())
    }

    fn post(&self, change: impl FnOnce(&mut Pending)) {
        if let Ok(mut pending) = self.pending.lock() {
            change(&mut pending);
            if !pending.posted && pending.thread_id != 0 {
                pending.posted = unsafe { PostThreadMessageW(pending.thread_id, WM_APP, WPARAM(0), LPARAM(0)) }.is_ok();
            }
        }
    }
}

impl Drop for PreviewHost {
    fn drop(&mut self) {
        // Close can synchronously message the parent HWND. Joining here on its UI thread would
        // deadlock; the STA owns all COM state and releases it after this final mailbox command.
        self.post(|p| p.close = true);
    }
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

/// WebView2 draws above the swap chain. Clip a child we own, not any private
/// browser HWND. Its controller keeps the full viewport (no resize or reflow).
struct Viewport(HWND);

impl Viewport {
    fn new(parent: HWND) -> windows::core::Result<Self> {
        unsafe {
            CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                w!(""),
                WS_CHILD | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
                0,
                0,
                0,
                0,
                Some(parent),
                None,
                None,
                None,
            )
            .map(Self)
        }
    }

    fn set_menu(&self, [width, height]: [i32; 2], menu: Option<MenuCutout>) -> Result<(), String> {
        unsafe {
            let region = if let Some(MenuCutout {
                edges: [left, top, right, bottom],
                radius,
            }) = menu
            {
                let full = Owned::new(CreateRectRgn(0, 0, width, height));
                let d = radius.saturating_mul(2);
                let panel = Owned::new(CreateRoundRectRgn(left, top, right, bottom, d, d));
                if full.is_invalid()
                    || panel.is_invalid()
                    || CombineRgn(Some(*full), Some(*full), Some(*panel), RGN_DIFF) == RGN_ERROR
                {
                    return Err("Could not clip the browser viewport.".into());
                }
                Some(full)
            } else {
                None
            };
            if SetWindowRgn(self.0, region.as_deref().copied(), true) == 0 {
                return Err("Could not apply the browser viewport region.".into());
            }
            // Only a successful SetWindowRgn transfers ownership to the system.
            std::mem::forget(region);
        }
        Ok(())
    }
}

impl Drop for Viewport {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

struct LiveView {
    id: u64,
    generation: Rc<std::cell::Cell<u64>>,
    visible: bool,
    memory_low: bool,
    layout: Option<Layout>,
    viewport: Viewport,
    controller: ICoreWebView2Controller,
    webview: ICoreWebView2,
    document: Rc<DocumentSlot>,
    menu: MenuSlot,
}
impl LiveView {
    // Hide the host before WebView2 clears its child; otherwise the STATIC
    // control's system-colour background can be exposed during Close.
    fn hide_viewport(&mut self) {
        self.menu.take();
        if self.visible {
            unsafe {
                let _ = ShowWindow(self.viewport.0, SW_HIDE);
            }
            self.visible = false;
        }
    }

    fn set_layout(&mut self, layout: Layout) -> Result<(), String> {
        let resized = self.layout.is_none_or(|old| old.size != layout.size);
        let moved = self.layout.is_none_or(|old| old.origin != layout.origin);
        let old_menu = self.layout.and_then(|old| old.menu);
        let [x, y] = layout.origin;
        let [width, height] = layout.size;
        unsafe {
            if moved || resized {
                SetWindowPos(
                    self.viewport.0,
                    None,
                    x,
                    y,
                    width,
                    height,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                )
                .map_err(|e| format!("Browser viewport: {e}"))?;
            }
            if resized {
                self.controller
                    .SetBounds(RECT {
                        right: width,
                        bottom: height,
                        ..Default::default()
                    })
                    .map_err(|e| format!("WebView2 bounds: {e}"))?;
            }
            if moved {
                let _ = self.controller.NotifyParentWindowPositionChanged();
            }
            if self.layout.is_some_and(|old| old.input_blocked) != layout.input_blocked {
                // A click outside a popup belongs to egui, not the page behind it.
                let _ = EnableWindow(self.viewport.0, !layout.input_blocked);
            }
        }
        if old_menu != layout.menu || (resized && layout.menu.is_some()) {
            self.viewport.set_menu(layout.size, layout.menu)?;
        }
        self.layout = Some(layout);
        Ok(())
    }
}

impl Drop for LiveView {
    fn drop(&mut self) {
        self.hide_viewport();
        self.document.pending.take();
        self.document.next_icon();
        unsafe {
            let _ = self.controller.Close();
        }
    }
}

/// A hidden page keeps its state but may let WebView2 trim its renderer's memory; a visible page
/// keeps the normal target so interaction stays at full priority.
fn memory_target_level(shown: bool) -> COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL {
    if shown {
        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
    } else {
        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
    }
}

fn run_preview(
    parent: isize,
    data: &Path,
    pending: &Mutex<Pending>,
    updates: SharedUpdates,
    wake: Rc<dyn Fn()>,
    markdown: MarkdownRenderer,
) -> Result<(), String> {
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
        .ok()
        .map_err(|error| format!("WebView2 needs a single-threaded COM apartment: {error}"))?;
    let _apartment = Apartment;
    // PostThreadMessage requires the destination queue to exist, not just a thread ID.
    let mut message = MSG::default();
    unsafe {
        let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
    }
    let thread_id = unsafe { GetCurrentThreadId() };
    // The WebView2 environment owns the browser process. Create it only when a preview view is
    // actually needed, and drop it again once no tab owns a view, so closing the last preview tab
    // does not leave a hidden browser process behind for the rest of the app run.
    let mut environment: Option<ICoreWebView2Environment> = None;
    let mut views: Vec<LiveView> = Vec::with_capacity(MAX_LIVE_VIEWS);
    let mut active = None;
    let mut visible = false;
    let mut layout = Layout::default();
    loop {
        // Nested WebView2 setup pumps can consume WM_APP. Check the mailbox before
        // sleeping, but don't reapply layout or prune snapshots for every native message.
        let commands = loop {
            for view in &views {
                complete_preview(view);
                complete_menu(view);
            }
            let mut p = pending.lock().map_err(|_| "WebView2 command mailbox poisoned.")?;
            if p.thread_id == 0 || p.has_work() {
                break p.take_commands(thread_id);
            }
            drop(p);
            match unsafe { GetMessageW(&mut message, None, 0, 0) }.0 {
                // Only our mailbox `close` command stops this STA. A stray WM_QUIT (for example
                // posted by WebView2 teardown or a nested pump) is removed by GetMessageW; keep
                // pumping instead of leaving a dead host that never wakes or reports an error.
                0 => continue,
                -1 => return Err("WebView2 message pump failed.".into()),
                _ => unsafe {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                },
            }
        };
        if commands.close {
            break;
        }
        if let Some(area) = commands.layout {
            layout = area;
        }
        if let Some(show) = commands.visible {
            visible = show;
        }
        let mut retained = commands.retained;
        if let Some(request) = commands.activation {
            let existing = views.iter().position(|view| view.id == request.id);
            if let Some(at) = existing {
                let view = views.remove(at);
                view.document.workspace.replace(request.workspace);
                if view.generation.get() != request.generation {
                    view.document.pending.take();
                    view.menu.take();
                    view.generation.set(request.generation);
                    unsafe {
                        match request.action {
                            PreviewAction::Navigate => navigate(&view.webview, &request.url)?,
                            PreviewAction::Back => {
                                let _ = view.webview.GoBack();
                            }
                            PreviewAction::Forward => {
                                let _ = view.webview.GoForward();
                            }
                            PreviewAction::Reload => {
                                let _ = view.webview.Reload();
                            }
                        }
                    }
                }
                views.push(view);
            } else {
                // Make room before constructing a new controller. A warm switch
                // instead keeps its predecessor until the replacement is shown.
                if let Some(ids) = retained.take() {
                    views.retain(|view| ids.contains(&view.id));
                }
                if views.len() == MAX_LIVE_VIEWS {
                    views.remove(0);
                }
                let env = match &environment {
                    Some(env) => env.clone(),
                    None => {
                        let created = create_environment(data)?;
                        environment = Some(created.clone());
                        created
                    }
                };
                let superseded = || {
                    pending
                        .lock()
                        .map(|p| p.supersedes(request.id))
                        .map_err(|_| "WebView2 command mailbox poisoned.")
                };
                if superseded()? {
                    continue;
                }
                let viewport =
                    Viewport::new(HWND(parent as *mut c_void)).map_err(|e| format!("Browser viewport: {e}"))?;
                let (controller, webview) = create_controller(viewport.0, env.clone())?;
                // Establish the Close guard before fallible setup and navigation.
                let view = LiveView {
                    id: request.id,
                    generation: Rc::new(std::cell::Cell::new(request.generation)),
                    visible: false,
                    memory_low: false,
                    layout: None,
                    viewport,
                    controller,
                    webview,
                    document: Default::default(),
                    menu: MenuSlot::default(),
                };
                view.document.workspace.replace(request.workspace);
                install_document_preview(&view, env, updates.clone(), wake.clone(), markdown)
                    .map_err(|e| e.to_string())?;
                unsafe { view.controller.SetIsVisible(false) }.map_err(|e| e.to_string())?;
                if superseded()? {
                    continue;
                }
                install_events(&view, updates.clone(), wake.clone())?;
                install_shortcuts(&view, parent, updates.clone(), wake.clone())?;
                navigate(&view.webview, &request.url)?;
                views.push(view);
            }
            active = Some(request.id);
        }
        // The active controller is last in LRU order. Show it before retiring its predecessor.
        for view in views.iter_mut().rev() {
            if retained.as_ref().is_some_and(|ids| !ids.contains(&view.id)) {
                continue;
            }
            let show = visible && Some(view.id) == active;
            if Some(view.id) == active && view.layout != Some(layout) {
                view.set_layout(layout)?;
            }
            unsafe {
                if view.visible != show {
                    if !show {
                        view.hide_viewport();
                    }
                    view.controller
                        .SetIsVisible(show)
                        .map_err(|e| format!("WebView2 visibility: {e}"))?;
                    if show {
                        let _ = ShowWindow(view.viewport.0, SW_SHOWNA);
                        view.visible = true;
                    }
                }
                // A hidden controller keeps its page and state, but asks WebView2 to trim its
                // renderer's memory. Showing it again restores normal priority. Older runtimes
                // without ICoreWebView2_19 simply keep the default level.
                if view.memory_low == show {
                    if let Ok(modern) = view.webview.cast::<ICoreWebView2_19>() {
                        let _ = modern.SetMemoryUsageTargetLevel(memory_target_level(show));
                    }
                    view.memory_low = !show;
                }
            }
        }
        if let Some(retained) = retained {
            views.retain(|view| retained.contains(&view.id));
        }
        if views.is_empty() {
            environment = None;
        }
        // Publish eviction as well as navigation, so suspended tabs lose stale history controls.
        let pruned = if let Ok(mut state) = updates.lock() {
            let before = state.state.tabs.len();
            state
                .state
                .tabs
                .retain(|tab| views.iter().any(|view| view.id == tab.id));
            let changed = state.state.tabs.len() != before;
            let notify = changed && !state.dirty;
            state.dirty |= changed;
            notify
        } else {
            false
        };
        if pruned {
            wake();
        }
        if commands.focus_parent {
            unsafe {
                let _ = SetFocus(Some(HWND(parent as *mut c_void)));
            }
        }
    }
    // Controllers and their callbacks are released before the environment and COM apartment.
    drop(views);
    Ok(())
}

fn navigate(webview: &ICoreWebView2, url: &str) -> Result<(), String> {
    let url = wide(url);
    unsafe {
        webview
            .Navigate(PCWSTR(url.as_ptr()))
            .map_err(|e| format!("WebView2 navigation: {e}"))
    }
}

fn update(updates: &SharedUpdates, wake: &Rc<dyn Fn()>, change: impl FnOnce(&mut PreviewSnapshot)) {
    if let Ok(mut updates) = updates.lock() {
        change(&mut updates.state);
        let notify = !updates.dirty;
        updates.dirty = true;
        drop(updates);
        if notify {
            wake();
        }
    }
}

fn read_string(get: impl FnOnce(*mut PWSTR) -> windows::core::Result<()>) -> String {
    let mut value = PWSTR::null();
    let result = get(&mut value);
    let owned = CoTaskMemPWSTR::from(value);
    if result.is_ok() {
        owned.to_string()
    } else {
        String::new()
    }
}

fn read_state(
    webview: &ICoreWebView2,
    id: u64,
    generation: u64,
    updates: &SharedUpdates,
    wake: &Rc<dyn Fn()>,
    error: Option<String>,
) {
    let url = read_string(|p| unsafe { webview.Source(p) });
    let mut title = read_string(|p| unsafe { webview.DocumentTitle(p) });
    title.truncate(title.floor_char_boundary(256));
    let mut back = BOOL(0);
    let mut forward = BOOL(0);
    unsafe {
        let _ = webview.CanGoBack(&mut back);
        let _ = webview.CanGoForward(&mut forward);
    }
    update(updates, wake, |state| {
        let tab = state.tab_mut(id);
        tab.generation = generation;
        if url.len() <= MAX_URL_BYTES {
            tab.url = url;
        }
        tab.title = title;
        tab.can_go_back = back.as_bool();
        tab.can_go_forward = forward.as_bool();
        if error.is_some() {
            tab.error = error;
        }
    });
}

/// Browser tabs defer URI handling to WebView2, not ShellExecute.
pub fn browser_uri(url: &str) -> bool {
    if url.len() > MAX_URL_BYTES || url.chars().any(char::is_control) {
        return false;
    }
    let Some((scheme, _)) = url.split_once(':') else {
        return false;
    };
    let mut chars = scheme.bytes();
    chars.next().is_some_and(|b| b.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'-' | b'.'))
        && !scheme.eq_ignore_ascii_case("javascript")
        && !scheme.eq_ignore_ascii_case("vbscript")
}

mod local;
use local::Content;
pub use local::preview_file_url;

pub const MAX_MARKDOWN_SOURCE: usize = 2 * 1024 * 1024;

/// Called on the document reader, never on the UI or WebView thread.
pub type MarkdownRenderer = fn(&Path, Option<&Path>, &AtomicBool) -> Result<String, String>;

#[derive(Default)]
struct DocumentSlot {
    workspace: std::cell::RefCell<Option<std::path::PathBuf>>,
    icon_request: std::cell::Cell<u64>,
    navigation: std::cell::RefCell<String>,
    pending: std::cell::Cell<Option<DocumentRequest>>,
}

impl DocumentSlot {
    // Page-initiated navigations and successive icon changes can share a host generation.
    fn next_icon(&self) -> u64 {
        let request = self.icon_request.get().wrapping_add(1);
        self.icon_request.set(request);
        request
    }
}

// COM requests and their deferrals remain on the WebView STA. Only owned text
// crosses to the bounded, lazily started reader. A new navigation drops the slot.
struct DocumentRequest {
    args: webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2WebResourceRequestedEventArgs,
    deferral: ICoreWebView2Deferral,
    env: ICoreWebView2Environment,
    cancelled: Arc<AtomicBool>,
    result: mpsc::Receiver<Result<Content, String>>,
    generation: u64,
    updates: SharedUpdates,
    wake: Rc<dyn Fn()>,
    responded: bool,
}

const HTML_HEADERS: PCWSTR = w!(
    "Content-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Security-Policy: default-src 'none'; img-src data:; style-src 'unsafe-inline'; sandbox\r\nX-Content-Type-Options: nosniff"
);
const TEXT_HEADERS: PCWSTR = w!(
    "Content-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nContent-Security-Policy: default-src 'none'; sandbox"
);

impl DocumentRequest {
    fn respond(&mut self, bytes: &[u8], headers: PCWSTR) -> windows::core::Result<()> {
        use windows::Win32::UI::Shell::SHCreateMemStream;
        unsafe {
            let stream = SHCreateMemStream(Some(bytes)).ok_or_else(|| windows::core::Error::from(E_POINTER))?;
            let response = self.env.CreateWebResourceResponse(&stream, 200, w!("OK"), headers)?;
            self.args.SetResponse(&response)?;
        }
        self.responded = true;
        Ok(())
    }
}
impl Drop for DocumentRequest {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        if !self.responded {
            let _ = self.respond(b"<!doctype html>", HTML_HEADERS);
        }
        unsafe {
            let _ = self.deferral.Complete();
        }
    }
}

struct DocumentJob {
    workspace: Option<std::path::PathBuf>,
    uri: String,
    cancelled: Arc<AtomicBool>,
    reply: mpsc::SyncSender<Result<Content, String>>,
}

fn document_reader(markdown: MarkdownRenderer) -> std::io::Result<mpsc::SyncSender<DocumentJob>> {
    let (tx, rx) = mpsc::sync_channel::<DocumentJob>(MAX_LIVE_VIEWS);
    let sta = unsafe { GetCurrentThreadId() };
    std::thread::Builder::new()
        .name("barehand-document".into())
        .spawn(move || {
            for job in rx {
                if job.cancelled.load(Ordering::Relaxed) {
                    continue;
                }
                let result = local::read(&job.uri, job.workspace.as_deref(), markdown, &job.cancelled);
                if job.reply.try_send(result).is_ok() {
                    unsafe {
                        let _ = PostThreadMessageW(sta, WM_APP, WPARAM(0), LPARAM(0));
                    }
                }
            }
        })?;
    Ok(tx)
}

fn complete_preview(view: &LiveView) {
    let Some(mut req) = view.document.pending.take() else {
        return;
    };
    if req.generation != view.generation.get() {
        return;
    }
    let message = match req.result.try_recv() {
        Err(mpsc::TryRecvError::Empty) => {
            view.document.pending.set(Some(req));
            return;
        }
        Ok(Ok(Content::Native)) => {
            req.responded = true;
            return;
        }
        Ok(Ok(Content::Html(html))) if req.respond(html.as_bytes(), HTML_HEADERS).is_ok() => return,
        Ok(Ok(Content::Text(bytes))) if req.respond(&bytes, TEXT_HEADERS).is_ok() => return,
        Ok(Err(message)) => message,
        _ => "Could not preview this document. Open it with the system app instead.".into(),
    };
    read_state(
        &view.webview,
        view.id,
        req.generation,
        &req.updates,
        &req.wake,
        Some(message),
    );
}

fn without_fragment(uri: &str) -> &str {
    uri.split_once('#').map_or(uri, |(url, _)| url)
}

fn install_document_preview(
    view: &LiveView,
    env: ICoreWebView2Environment,
    updates: SharedUpdates,
    wake: Rc<dyn Fn()>,
    markdown: MarkdownRenderer,
) -> windows::core::Result<()> {
    use webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT;
    use webview2_com::WebResourceRequestedEventHandler;
    let mut token = 0;
    let slot = view.document.clone();
    let generation = view.generation.clone();
    let reader = std::cell::OnceCell::new();
    unsafe {
        view.webview
            .AddWebResourceRequestedFilter(w!("file://*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT)?;
        view.webview.add_WebResourceRequested(
            &WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let request = args.Request()?;
                let uri = read_string(|p| request.Uri(p));
                // DOCUMENT also includes iframes. Only intercept the top-level file,
                // once, so a frame cannot replace its parent's pending response.
                if slot.navigation.borrow().as_str() != without_fragment(&uri) {
                    return Ok(());
                }
                slot.navigation.borrow_mut().clear();
                let (reply, result) = mpsc::sync_channel(1);
                let job = DocumentJob {
                    workspace: slot.workspace.borrow().clone(),
                    uri,
                    cancelled: Arc::default(),
                    reply,
                };
                let pending = DocumentRequest {
                    args: args.clone(),
                    deferral: args.GetDeferral()?,
                    env: env.clone(),
                    cancelled: job.cancelled.clone(),
                    result,
                    generation: generation.get(),
                    updates: updates.clone(),
                    wake: wake.clone(),
                    responded: false,
                };
                slot.pending.set(Some(pending));
                if let Ok(tx) = reader.get_or_init(|| document_reader(markdown)) {
                    let _ = tx.try_send(job);
                }
                Ok(())
            })),
            &mut token,
        )?;
    }
    Ok(())
}

/// The UI receives only bounded target metadata and opaque, single-request commands.
/// WebView2 executes the command in the original frame, including in editable fields.
#[derive(Debug, Default)]
pub struct PageMenu {
    pub id: u64,
    pub generation: u64,
    /// Physical pixels relative to the controller, not the main window.
    pub point: [i32; 2],
    pub editable: bool,
    /// Empty for editable or oversized selections. Native Copy still operates on the original.
    pub selection: Option<String>,
    pub link: Option<String>,
    pub commands: Vec<(String, Option<PageCommand>)>,
    pub input: Option<PageMenuInput>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageMenuKey {
    Dismiss,
    Up,
    Down,
    Home,
    End,
    Enter,
}

impl PageMenuKey {
    fn from_virtual_key(key: u32) -> Option<Self> {
        match key {
            0x1B | 0x09 => Some(Self::Dismiss),
            0x26 => Some(Self::Up),
            0x28 => Some(Self::Down),
            0x24 => Some(Self::Home),
            0x23 => Some(Self::End),
            0x0D => Some(Self::Enter),
            _ => None,
        }
    }
}

/// Native focus stays with the page. Keys live only as long as this menu's deferral.
#[derive(Debug)]
pub struct PageMenuInput {
    keys: mpsc::Receiver<PageMenuKey>,
    _reply: Arc<MenuReply>,
}

impl PageMenuInput {
    pub fn poll(&self) -> Option<PageMenuKey> {
        match self.keys.try_recv() {
            Ok(key) => Some(key),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(PageMenuKey::Dismiss),
        }
    }
}

#[derive(Debug)]
pub struct PageCommand {
    id: i32,
    reply: Arc<MenuReply>,
}

impl PageCommand {
    pub fn select(self) {
        self.reply.selected.store(self.id, Ordering::Relaxed);
    }
}

// Dropping a menu without selecting a command also completes its deferral.
#[derive(Debug)]
struct MenuReply {
    selected: AtomicI32,
    result: mpsc::Sender<i32>,
    sta: u32,
}

impl Drop for MenuReply {
    fn drop(&mut self) {
        if self.result.send(*self.selected.get_mut()).is_ok() {
            unsafe {
                let _ = PostThreadMessageW(self.sta, WM_APP, WPARAM(0), LPARAM(0));
            }
        }
    }
}

type MenuSlot = Rc<std::cell::Cell<Option<DeferredMenu>>>;

struct DeferredMenu {
    args: ICoreWebView2ContextMenuRequestedEventArgs,
    deferral: ICoreWebView2Deferral,
    result: mpsc::Receiver<i32>,
    keys: mpsc::SyncSender<PageMenuKey>,
}

impl Drop for DeferredMenu {
    fn drop(&mut self) {
        unsafe {
            let _ = self.deferral.Complete();
        }
    }
}

fn complete_menu(view: &LiveView) {
    // The UI can release the command before its next layout re-enables the HWND.
    if view.layout.is_some_and(|layout| layout.input_blocked) {
        return;
    }
    let Some(menu) = view.menu.take() else { return };
    match menu.result.try_recv() {
        Ok(id) if id >= 0 && view.visible => unsafe {
            let _ = view.controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
            let _ = menu.args.SetSelectedCommandId(id);
        },
        Err(mpsc::TryRecvError::Empty) => view.menu.set(Some(menu)),
        _ => {}
    }
}

fn page_menu(
    args: ICoreWebView2ContextMenuRequestedEventArgs,
    slot: &MenuSlot,
    id: u64,
    generation: u64,
) -> windows::core::Result<PageMenu> {
    unsafe {
        args.SetHandled(true)?;
        let target = args.ContextMenuTarget()?;
        let mut point = POINT::default();
        args.Location(&mut point)?;
        let (mut editable, mut selection, mut link) = (BOOL::default(), BOOL::default(), BOOL::default());
        target.IsEditable(&mut editable)?;
        target.HasSelection(&mut selection)?;
        target.HasLinkUri(&mut link)?;
        let selection = selection.as_bool().then(|| {
            if !editable.as_bool() {
                let text = read_string(|p| target.SelectionText(p));
                if text.len() <= 64 * 1024 {
                    return text;
                }
            }
            String::new()
        });
        let link = link
            .as_bool()
            .then(|| read_string(|p| target.LinkUri(p)))
            .filter(|url| url.len() <= MAX_URL_BYTES && crate::system::is_web_address(url));
        let items = args.MenuItems()?;
        let mut count = 0;
        items.Count(&mut count)?;
        let (tx, result) = mpsc::channel();
        let reply = Arc::new(MenuReply {
            selected: AtomicI32::new(-1),
            result: tx,
            sta: GetCurrentThreadId(),
        });
        let count = count.min(64);
        let mut commands = Vec::with_capacity(count as usize);
        for index in 0..count {
            let item = items.GetValueAtIndex(index)?;
            let name = read_string(|p| item.Name(p));
            if name.is_empty() || name.len() > 64 {
                continue;
            }
            let mut command = -1;
            let mut enabled = BOOL::default();
            item.CommandId(&mut command)?;
            item.IsEnabled(&mut enabled)?;
            let action = (enabled.as_bool() && command >= 0).then(|| PageCommand {
                id: command,
                reply: reply.clone(),
            });
            commands.push((name, action));
        }
        let (keys, input) = mpsc::sync_channel(8);
        slot.set(Some(DeferredMenu {
            keys,
            deferral: args.GetDeferral()?,
            args,
            result,
        }));
        Ok(PageMenu {
            input: Some(PageMenuInput {
                keys: input,
                _reply: reply,
            }),
            id,
            generation,
            point: [point.x, point.y],
            editable: editable.as_bool(),
            selection,
            link,
            commands,
        })
    }
}

fn install_events(view: &LiveView, updates: SharedUpdates, wake: Rc<dyn Fn()>) -> Result<(), String> {
    let webview = &view.webview;
    let id = view.id;
    let generation = view.generation.clone();
    let mut token = 0;
    unsafe {
        if let Ok(settings) = webview.Settings() {
            let _ = settings.SetAreDevToolsEnabled(false);
        }
        // ContextMenuRequested requires default menus enabled. Older runtimes retain
        // their native menu rather than losing every editing command.
        if let Ok(modern) = webview.cast::<ICoreWebView2_11>() {
            let (u, w, g, slot) = (updates.clone(), wake.clone(), generation.clone(), view.menu.clone());
            modern
                .add_ContextMenuRequested(
                    &ContextMenuRequestedEventHandler::create(Box::new(move |_, args| {
                        if let Some(args) = args {
                            let menu = page_menu(args, &slot, id, g.get())?;
                            update(&u, &w, |state| state.menu = Some(menu));
                        }
                        Ok(())
                    })),
                    &mut token,
                )
                .map_err(|e| e.to_string())?;
        }
        let menu = view.menu.clone();
        let document = view.document.clone();
        let (u, w, g) = (updates.clone(), wake.clone(), generation.clone());
        webview
            .add_NavigationStarting(
                &NavigationStartingEventHandler::create(Box::new(move |_sender, args| {
                    menu.take();
                    if let Some(args) = args {
                        let url = read_string(|p| args.Uri(p));
                        document.pending.take();
                        document.navigation.borrow_mut().clear();
                        if url.get(..5).is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:")) {
                            document.navigation.borrow_mut().push_str(without_fragment(&url));
                        }
                        if !browser_uri(&url) {
                            args.SetCancel(true)?;
                            update(&u, &w, |state| {
                                if let Some(tab) = state.tabs.iter_mut().find(|tab| tab.id == id) {
                                    tab.error = Some("This address cannot be opened in this view.".into());
                                }
                            });
                            return Ok(());
                        }
                    }
                    document.next_icon();
                    update(&u, &w, |state| {
                        let tab = state.tab_mut(id);
                        if tab.generation != g.get() {
                            tab.url.clear();
                        }
                        tab.generation = g.get();
                        tab.error = None;
                        tab.favicon = None;
                    });
                    Ok(())
                })),
                &mut token,
            )
            .map_err(|e| e.to_string())?;
        // WebView2 caches the site's favicon. Reading it through the same engine avoids a second
        // HTTP client, keeps cookies/proxies consistent, and gives the tab selector real favicons.
        let (u, w) = (updates.clone(), wake.clone());
        if let Ok(webview15) = webview.cast::<ICoreWebView2_15>() {
            let g = generation.clone();
            let document = view.document.clone();
            webview15
                .add_FaviconChanged(
                    &FaviconChangedEventHandler::create(Box::new(move |sender, _| {
                        if let Some(webview) = sender {
                            fetch_favicon(&webview, id, g.get(), &document, &u, &w);
                        }
                        Ok(())
                    })),
                    &mut token,
                )
                .map_err(|e| e.to_string())?;
        }
        let (u, w, g) = (updates.clone(), wake.clone(), generation.clone());
        webview
            .add_SourceChanged(
                &SourceChangedEventHandler::create(Box::new(move |sender, _| {
                    if let Some(view) = sender {
                        read_state(&view, id, g.get(), &u, &w, None);
                    }
                    Ok(())
                })),
                &mut token,
            )
            .map_err(|e| e.to_string())?;
        let (u, w, g) = (updates.clone(), wake.clone(), generation.clone());
        webview
            .add_HistoryChanged(
                &HistoryChangedEventHandler::create(Box::new(move |sender, _| {
                    if let Some(view) = sender {
                        read_state(&view, id, g.get(), &u, &w, None);
                    }
                    Ok(())
                })),
                &mut token,
            )
            .map_err(|e| e.to_string())?;
        let (u, w, g) = (updates.clone(), wake.clone(), generation.clone());
        webview
            .add_DocumentTitleChanged(
                &DocumentTitleChangedEventHandler::create(Box::new(move |sender, _| {
                    if let Some(view) = sender {
                        read_state(&view, id, g.get(), &u, &w, None);
                    }
                    Ok(())
                })),
                &mut token,
            )
            .map_err(|e| e.to_string())?;
        let (u, w, g) = (updates.clone(), wake.clone(), generation);
        webview
            .add_NavigationCompleted(
                &NavigationCompletedEventHandler::create(Box::new(move |sender, args| {
                    use webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED;
                    let mut status = Default::default();
                    let mut success = BOOL(1);
                    if let Some(args) = args {
                        let _ = args.IsSuccess(&mut success);
                        if !success.as_bool() {
                            let _ = args.WebErrorStatus(&mut status);
                        }
                    }
                    if let Some(view) = sender {
                        read_state(
                            &view,
                            id,
                            g.get(),
                            &u,
                            &w,
                            (!success.as_bool() && status != COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED).then(
                                || "The page could not be loaded. Check the address or connection and reload.".into(),
                            ),
                        );
                    }
                    Ok(())
                })),
                &mut token,
            )
            .map_err(|e| e.to_string())?;
        webview
            .add_NewWindowRequested(
                &NewWindowRequestedEventHandler::create(Box::new(move |_, args| {
                    if let Some(args) = args {
                        args.SetHandled(true)?;
                        let url = read_string(|p| args.Uri(p));
                        // Only user-initiated popups become tabs; never spawn unmanaged windows.
                        let mut user = BOOL(0);
                        let _ = args.IsUserInitiated(&mut user);
                        if user.as_bool() && browser_uri(&url) {
                            update(&updates, &wake, |state| {
                                if state.popup.is_none() {
                                    state.popup = Some((id, url));
                                }
                            });
                        }
                    }
                    Ok(())
                })),
                &mut token,
            )
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Ask WebView2 for the current favicon as a bounded PNG. Event handlers run on the STA and must
/// not block; the read is a few kilobytes from an in-memory stream.
fn fetch_favicon(
    webview: &ICoreWebView2,
    id: u64,
    generation: u64,
    document: &Rc<DocumentSlot>,
    updates: &SharedUpdates,
    wake: &Rc<dyn Fn()>,
) {
    let Ok(webview) = webview.cast::<ICoreWebView2_15>() else {
        return;
    };
    let request = document.next_icon();
    let document = Rc::downgrade(document);
    let (updates, wake) = (updates.clone(), wake.clone());
    let _ = unsafe {
        webview.GetFavicon(
            COREWEBVIEW2_FAVICON_IMAGE_FORMAT_PNG,
            &GetFaviconCompletedHandler::create(Box::new(move |result, stream| {
                if document.upgrade().is_none_or(|doc| doc.icon_request.get() != request) {
                    return Ok(());
                }
                let bytes = if result.is_ok() {
                    stream.and_then(|stream| read_favicon(&stream))
                } else {
                    None
                };
                update(&updates, &wake, |state| {
                    // Discard a favicon read that finished after a newer navigation, and clear
                    // the icon when this page has none so the old site's icon never sticks.
                    if let Some(tab) = state.tabs.iter_mut().find(|tab| tab.id == id)
                        && tab.generation == generation
                    {
                        tab.favicon = bytes;
                    }
                });
                Ok(())
            })),
        )
    };
}

fn read_favicon(stream: &windows::Win32::System::Com::IStream) -> Option<Arc<[u8]>> {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        let mut read = 0u32;
        let status = unsafe { stream.Read(buffer.as_mut_ptr().cast(), buffer.len() as u32, Some(&mut read)) };
        if status.is_err() || read as usize > buffer.len() {
            return None;
        }
        if read == 0 {
            break;
        }
        if bytes.len() + read as usize > MAX_FAVICON_BYTES {
            return None;
        }
        bytes.extend_from_slice(&buffer[..read as usize]);
    }
    (!bytes.is_empty()).then(|| bytes.into())
}

fn install_shortcuts(view: &LiveView, parent: isize, updates: SharedUpdates, wake: Rc<dyn Fn()>) -> Result<(), String> {
    let mut token = 0;
    unsafe {
        let slot = view.menu.clone();
        let notify = wake.clone();
        view.controller
            .add_LostFocus(
                &FocusChangedEventHandler::create(Box::new(move |_, _| {
                    if GetForegroundWindow().0 as isize != parent && slot.take().is_some() {
                        notify();
                    }
                    Ok(())
                })),
                &mut token,
            )
            .map_err(|e| e.to_string())?;
        let id = view.id;
        let slot = view.menu.clone();
        view.controller
            .add_AcceleratorKeyPressed(
                &AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else {
                        return Ok(());
                    };
                    let mut kind = COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN;
                    args.KeyEventKind(&mut kind)?;
                    if kind != COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN
                        && kind != COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN
                    {
                        return Ok(());
                    }
                    let mut key = 0;
                    args.VirtualKey(&mut key)?;
                    if let Some(menu) = slot.take() {
                        let sent = PageMenuKey::from_virtual_key(key).is_some_and(|k| menu.keys.try_send(k).is_ok());
                        slot.set(Some(menu));
                        args.SetHandled(true)?;
                        if sent {
                            wake();
                        }
                        return Ok(());
                    }
                    let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
                    let shift = GetKeyState(VK_SHIFT.0 as i32) < 0;
                    let alt = GetKeyState(VK_MENU.0 as i32) < 0;
                    let shortcut = match (key, ctrl, alt) {
                        (0x4C, true, false) => PreviewShortcut::Address,
                        (0x54, true, false) => PreviewShortcut::NewTab,
                        (0x57, true, false) => PreviewShortcut::CloseTab,
                        (0x09, true, false) => {
                            if shift {
                                PreviewShortcut::PreviousTab
                            } else {
                                PreviewShortcut::NextTab
                            }
                        }
                        (0x52, true, false) | (0x74, false, false) => PreviewShortcut::Reload,
                        (0x25, false, true) => PreviewShortcut::Back,
                        (0x27, false, true) => PreviewShortcut::Forward,
                        _ => return Ok(()),
                    };
                    args.SetHandled(true)?;
                    update(&updates, &wake, |state| {
                        if state.shortcut.is_none() {
                            state.shortcut = Some((id, shortcut));
                        }
                    });
                    Ok(())
                })),
                &mut token,
            )
            .map_err(|e| e.to_string())
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn create_environment(user_data: &Path) -> Result<ICoreWebView2Environment, String> {
    let folder = crate::system::wide_path(user_data)?;
    let (tx, rx) = mpsc::channel();
    CreateCoreWebView2EnvironmentCompletedHandler::wait_for_async_operation(
        Box::new(move |handler| unsafe {
            let options: Option<&ICoreWebView2EnvironmentOptions> = None;
            CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), PCWSTR(folder.as_ptr()), options, &handler)
                .map_err(webview2_com::Error::WindowsError)
        }),
        Box::new(move |error, environment| {
            error?;
            let environment = environment.ok_or_else(|| windows::core::Error::from(E_POINTER))?;
            let _ = tx.send(environment);
            Ok(())
        }),
    )
    .map_err(|error| format!("WebView2 environment: {error:?}"))?;
    rx.recv()
        .map_err(|_| "WebView2 did not create an environment.".to_owned())
}

fn create_controller(
    parent: HWND,
    environment: ICoreWebView2Environment,
) -> Result<(ICoreWebView2Controller, ICoreWebView2), String> {
    let (tx, rx) = mpsc::channel();
    CreateCoreWebView2ControllerCompletedHandler::wait_for_async_operation(
        Box::new(move |handler| unsafe {
            environment
                .CreateCoreWebView2Controller(parent, &handler)
                .map_err(webview2_com::Error::WindowsError)
        }),
        Box::new(move |error, controller| {
            error?;
            let controller = controller.ok_or_else(|| windows::core::Error::from(E_POINTER))?;
            let _ = tx.send(controller);
            Ok(())
        }),
    )
    .map_err(|error| format!("WebView2 controller: {error:?}"))?;
    let controller = rx
        .recv()
        .map_err(|_| "WebView2 did not create a controller.".to_owned())?;
    let webview = unsafe { controller.CoreWebView2() }.map_err(|error| {
        let _ = unsafe { controller.Close() };
        format!("WebView2 web content: {error}")
    })?;
    Ok((controller, webview))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_navigation_is_not_limited_to_localhost() {
        for url in [
            "https://example.org/a",
            "HTTP://example.com/",
            "http://192.168.1.4:8080",
            "http://[::1]:3000",
            "file:///C:/Documents/test.xlsx",
            "ms-settings:",
            "about:blank",
            "data:text/html,a",
            "mailto:test@example.org",
        ] {
            assert!(browser_uri(url), "{url}");
        }
        for url in [
            "javascript:alert(1)",
            "vbscript:msgbox(1)",
            "https://a\0b",
            "no scheme",
            "1bad:scheme",
        ] {
            assert!(!browser_uri(url), "{url}");
        }
        assert!(!browser_uri(&format!("https://a/{}", "x".repeat(MAX_URL_BYTES))));
    }

    #[test]
    fn only_hidden_preview_views_ask_for_low_memory() {
        assert_eq!(memory_target_level(true), COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL);
        assert_eq!(memory_target_level(false), COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW);
    }

    #[test]
    fn commands_coalesce_and_close_is_not_overwritten_by_layout() {
        let mut pending = Pending {
            close: true,
            ..Default::default()
        };
        for i in 0..10_000 {
            let origin = [i, 0];
            let size = [100, 100];
            pending.layout = Some(Layout {
                origin,
                size,
                ..Default::default()
            });
            pending.visible = Some(i % 2 == 0);
            pending.retained = Some(vec![1, 2]);
        }
        assert!(pending.close);
        assert_eq!(pending.layout.unwrap().origin[0], 9999);
        assert_eq!(pending.retained.unwrap(), [1, 2]);
    }

    fn unstarted_host() -> PreviewHost {
        PreviewHost {
            pending: Arc::new(Mutex::new(Pending::default())),
            sent: Mutex::new(Sent::default()),
            error: Arc::new(Mutex::new(None)),
            updates: Arc::new(Mutex::new(Updates::default())),
        }
    }

    #[test]
    fn dropping_during_sta_startup_stops_without_creating_a_profile() {
        let (tx, rx) = mpsc::channel();
        // No activation: this synthetic parent and intentionally invalid path must
        // never be passed to WebView2. Once the STA exits its wake sender drops.
        let host = PreviewHost::new(
            0,
            Path::new("invalid\0profile"),
            |_, _, _| unreachable!(),
            Box::new(move || {
                let _ = tx.send(());
            }),
        )
        .unwrap();
        host.set_visible(false);
        drop(host);
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn switching_and_pruning_are_one_command_even_when_the_tab_list_changes_again() {
        let host = unstarted_host();
        host.activate(1, "https://first.invalid", 1, PreviewAction::Navigate, &[1, 2], None);
        host.activate(2, "https://second.invalid", 1, PreviewAction::Navigate, &[2], None);
        host.retain_tabs(&[2, 3]);
        let mut pending = host.pending.lock().unwrap();
        assert_eq!(pending.activation.take().unwrap().id, 2);
        assert_eq!(pending.retained.take().unwrap(), [2, 3]);
    }

    #[test]
    fn closed_tab_is_not_resurrected_by_pending_activation_and_can_be_restored() {
        let host = unstarted_host();
        let activate = || host.activate(3, "https://example.org", 1, PreviewAction::Navigate, &[3], None);
        activate();
        host.retain_tabs(&[]);
        {
            let p = host.pending.lock().unwrap();
            assert!(p.activation.is_none());
            assert!(p.supersedes(3));
            assert!(!p.posted);
        }
        activate();
        let mailbox = host.pending.clone();
        drop(host);
        let mut p = mailbox.lock().unwrap();
        let batch = p.take_commands(7);
        assert!(batch.close);
        assert_eq!(batch.activation.unwrap().id, 3);
        assert_eq!(p.thread_id, 7);
        assert!(!p.has_work());
    }

    #[test]
    fn only_the_original_menu_receives_its_command_or_cancellation() {
        let request = || {
            let (tx, rx) = mpsc::channel();
            let reply = Arc::new(MenuReply {
                selected: AtomicI32::new(-1),
                result: tx,
                sta: 0,
            });
            (
                PageCommand {
                    id: 43,
                    reply: reply.clone(),
                },
                PageCommand { id: 91, reply },
                rx,
            )
        };
        let (first, other, result) = request();
        let (old, cancelled, previous) = request();
        first.select();
        drop(other);
        drop(old);
        drop(cancelled);
        assert_eq!(result.try_recv(), Ok(43));
        assert_eq!(previous.try_recv(), Ok(-1));
        assert_eq!(result.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }

    #[test]
    fn selector_cuts_only_its_rounded_overlap_and_clears_on_close() {
        use windows::Win32::Graphics::Gdi::{GetWindowRgn, PtInRegion};
        use windows::Win32::UI::WindowsAndMessaging::HWND_MESSAGE;
        let window = Viewport::new(HWND_MESSAGE).unwrap();
        let menu = MenuCutout {
            edges: [20, -60, 320, 160],
            radius: 10,
        };
        window.set_menu([600, 400], Some(menu)).unwrap();
        unsafe {
            let region = Owned::new(CreateRectRgn(0, 0, 0, 0));
            assert_ne!(GetWindowRgn(window.0, *region), RGN_ERROR);
            assert!(!PtInRegion(*region, 21, 1).as_bool());
            assert!(PtInRegion(*region, 21, 159).as_bool());
            assert!(PtInRegion(*region, 480, 10).as_bool());
            assert!(PtInRegion(*region, 60, 280).as_bool());
            window.set_menu([600, 400], None).unwrap();
            assert_eq!(GetWindowRgn(window.0, *region), RGN_ERROR);
        }
    }

    #[test]
    fn a_preview_larger_than_a_child_window_can_be_is_shrunk_to_the_limit() {
        let host = unstarted_host();
        host.set_layout([0, 0], [i32::MAX, i32::MIN], None, false);
        assert_eq!(
            host.sent.lock().unwrap().layout.unwrap().size,
            [MAX_CONTROLLER_PIXELS, 0]
        );
        host.set_layout([0, 0], [9000, 40], None, false);
        let sent = host.sent.lock().unwrap().layout.unwrap();
        assert_eq!(sent.size, [MAX_CONTROLLER_PIXELS, 40]);
        host.set_layout([0, 0], [5_000, 20_000], None, false);
        let sent = host.sent.lock().unwrap().layout.unwrap();
        assert_eq!(sent.size, [5_000, MAX_CONTROLLER_PIXELS]);
        // A normal window is passed through untouched, so scrolling does not change its size.
        host.set_layout([10, 20], [800, 600], None, false);
        let sent = host.sent.lock().unwrap().layout.unwrap();
        assert_eq!((sent.origin, sent.size), ([10, 20], [800, 600]));
    }
}
