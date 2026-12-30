//! System WebView2 host. COM objects stay on one STA; the UI exchanges bounded plain state.
use std::ffi::c_void;
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};

use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_FAVICON_IMAGE_FORMAT_PNG, COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN,
    COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL,
    COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
    CreateCoreWebView2EnvironmentWithOptions, ICoreWebView2, ICoreWebView2_15, ICoreWebView2_19,
    ICoreWebView2Controller, ICoreWebView2Environment, ICoreWebView2EnvironmentOptions,
};
use webview2_com::{
    AcceleratorKeyPressedEventHandler, CoTaskMemPWSTR, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, DocumentTitleChangedEventHandler, FaviconChangedEventHandler,
    GetFaviconCompletedHandler, HistoryChangedEventHandler, NavigationCompletedEventHandler,
    NavigationStartingEventHandler, NewWindowRequestedEventHandler, SourceChangedEventHandler,
};
use windows::Win32::Foundation::{E_POINTER, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{CombineRgn, CreateRectRgn, CreateRoundRectRgn, RGN_DIFF, RGN_ERROR, SetWindowRgn};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, GetKeyState, SetFocus, VK_CONTROL, VK_MENU, VK_SHIFT};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
    SW_HIDE, SW_SHOWNA, SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPos, ShowWindow, TranslateMessage, WS_CHILD,
    WS_CLIPCHILDREN, WS_CLIPSIBLINGS,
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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PreviewTabSnapshot {
    pub id: u64,
    pub generation: u64,
    pub url: String,
    pub title: String,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub loading: bool,
    pub error: Option<String>,
    /// A PNG returned by WebView2's own favicon cache, if the site has one.
    pub favicon: Option<Vec<u8>>,
}

/// Latest states only, not a navigation log. At most two live views and one pending popup.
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

#[derive(Clone, Debug, Default)]
pub struct PreviewSnapshot {
    pub tabs: Vec<PreviewTabSnapshot>,
    pub popup: Option<(u64, String)>,
    pub shortcut: Option<(u64, PreviewShortcut)>,
}

#[derive(Default)]
struct Updates {
    state: PreviewSnapshot,
    dirty: bool,
}

type SharedUpdates = Arc<Mutex<Updates>>;

#[derive(Clone, PartialEq, Eq)]
struct Activation {
    id: u64,
    url: String,
    generation: u64,
    action: PreviewAction,
    retained: Vec<u64>,
}

/// The selector's full rounded rectangle in physical pixels relative to the preview.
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
        // A close can overtake the first navigation while the runtime starts. Do not
        // recreate the closed tab or prune newer tabs using an older activation's list.
        if let Some(request) = &mut self.activation {
            if request.id != 0 && !retained.contains(&request.id) {
                self.activation = None;
            } else {
                request.retained.clear();
                request.retained.extend_from_slice(retained);
            }
        }
        self.retained = Some(retained.to_vec());
    }

    fn supersedes(&self, id: u64) -> bool {
        self.close
            || self.activation.is_some()
            || (id != 0 && self.retained.as_ref().is_some_and(|ids| !ids.contains(&id)))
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
    pub fn new(parent: isize, user_data: &Path, wake: Box<dyn Fn() + Send + 'static>) -> Result<Self, String> {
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
                let result = run_preview(parent, &data, &thread_pending, thread_updates, wake.clone());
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

    /// The preview area in physical pixels, as a top-left origin and a size.
    ///
    /// A controller is a child window, which Windows cannot make larger than MAX_CONTROLLER_PIXELS
    /// in either direction; a bigger preview is shown scaled down by the same rule every frame.
    pub fn set_area(&self, origin: [i32; 2], size: [i32; 2]) {
        self.set_layout(origin, size, None);
    }

    /// Coalesce position, size and cutout as one unit, even during a drawer slide.
    pub fn set_layout(&self, origin: [i32; 2], size: [i32; 2], menu: Option<MenuCutout>) {
        let layout = Layout {
            origin,
            size: size.map(|n| n.clamp(0, MAX_CONTROLLER_PIXELS)),
            menu,
        };
        if let Ok(mut sent) = self.sent.lock()
            && sent.layout != Some(layout)
        {
            sent.layout = Some(layout);
            self.post(|p| p.layout = Some(layout));
        }
    }

    /// [`Self::set_area`] with edges instead of a size.
    pub fn set_bounds(&self, left: i32, top: i32, right: i32, bottom: i32) {
        self.set_area([left, top], [right.saturating_sub(left), bottom.saturating_sub(top)]);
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
    pub fn activate(&self, id: u64, url: &str, generation: u64, action: PreviewAction, retained: &[u64]) {
        if url.len() > MAX_URL_BYTES {
            return;
        }
        if let Ok(mut sent) = self.sent.lock() {
            let retained = &retained[..retained.len().min(MAX_BROWSER_TABS)];
            // Compare borrowed values before allocating: an idle frame does not rebuild strings.
            if sent.activation.as_ref().is_some_and(|a| {
                a.id == id && a.generation == generation && a.action == action && a.url == url && a.retained == retained
            }) {
                return;
            }
            let activation = Activation {
                id,
                url: url.to_owned(),
                generation,
                action,
                retained: retained.to_vec(),
            };
            sent.retained.clone_from(&activation.retained);
            sent.activation = Some(activation.clone());
            self.post(|p| {
                p.retained = None;
                p.activation = Some(activation);
            });
        }
    }

    /// Prune closed tabs even if the selected tab is empty or the drawer is hidden.
    pub fn retain_tabs(&self, retained: &[u64]) {
        if let Ok(mut sent) = self.sent.lock() {
            let retained = &retained[..retained.len().min(MAX_BROWSER_TABS)];
            if sent.retained == retained {
                return;
            }
            if sent
                .activation
                .as_ref()
                .is_some_and(|a| a.id != 0 && !retained.contains(&a.id))
            {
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
    requested_url: String,
    visible: bool,
    memory_low: bool,
    layout: Option<Layout>,
    viewport: Viewport,
    controller: ICoreWebView2Controller,
    webview: ICoreWebView2,
    office: OfficeSlot,
}
impl LiveView {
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
            if old_menu.is_some() != layout.menu.is_some() {
                // A click outside the selector belongs to egui, not the page behind it.
                let _ = EnableWindow(self.viewport.0, layout.menu.is_none());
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
        self.office.take();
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
        if let Some(retained) = commands.retained {
            views.retain(|view| view.id == 0 || retained.contains(&view.id));
        }
        if let Some(request) = commands.activation {
            views.retain(|view| {
                (view.id == 0 || request.retained.contains(&view.id))
                // File navigation permission belongs to a document, not a reusable tab ID.
                && !(request.id == 0 && view.id == 0 && view.requested_url != request.url)
            });
            let existing = views.iter().position(|view| view.id == request.id);
            if let Some(at) = existing {
                let mut view = views.remove(at);
                if view.generation.get() != request.generation {
                    view.office.take();
                    view.generation.set(request.generation);
                    if request.action == PreviewAction::Navigate {
                        view.requested_url.clone_from(&request.url);
                    }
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
                    requested_url: request.url,
                    visible: false,
                    memory_low: false,
                    layout: None,
                    viewport,
                    controller,
                    webview,
                    office: OfficeSlot::default(),
                };
                if request.id != 0 {
                    install_office_preview(&view, env, updates.clone(), wake.clone()).map_err(|e| e.to_string())?;
                }
                unsafe { view.controller.SetIsVisible(false) }.map_err(|e| e.to_string())?;
                if superseded()? {
                    continue;
                }
                install_events(
                    &view.webview,
                    view.id,
                    view.generation.clone(),
                    updates.clone(),
                    wake.clone(),
                    &view.requested_url,
                )?;
                install_shortcuts(&view.controller, view.id, updates.clone(), wake.clone())?;
                navigate(&view.webview, &view.requested_url)?;
                views.push(view);
            }
            active = Some(request.id);
        }
        for view in &mut views {
            let show = visible && Some(view.id) == active;
            if Some(view.id) == active && view.layout != Some(layout) {
                view.set_layout(layout)?;
            }
            unsafe {
                if view.visible != show {
                    view.controller
                        .SetIsVisible(show)
                        .map_err(|e| format!("WebView2 visibility: {e}"))?;
                    let _ = ShowWindow(view.viewport.0, if show { SW_SHOWNA } else { SW_HIDE });
                    view.visible = show;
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
        if views.is_empty() && environment.is_some() {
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
    loading: Option<bool>,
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
        let at = state.tabs.iter().position(|s| s.id == id).unwrap_or_else(|| {
            if state.tabs.len() >= MAX_LIVE_VIEWS {
                state.tabs.remove(0);
            }
            state.tabs.push(PreviewTabSnapshot {
                id,
                ..Default::default()
            });
            state.tabs.len() - 1
        });
        let tab = &mut state.tabs[at];
        tab.generation = generation;
        if url.len() <= MAX_URL_BYTES {
            tab.url = url;
        }
        tab.title = title;
        tab.can_go_back = back.as_bool();
        tab.can_go_forward = forward.as_bool();
        if let Some(loading) = loading {
            tab.loading = loading;
        }
        if error.is_some() {
            tab.error = error;
        }
    });
}

fn is_web_url(url: &str) -> bool {
    url.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        || url.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://"))
}

/// Browser tabs defer URI handling to WebView2, not ShellExecute. A standalone
/// document viewer is still pinned to the file the user selected and its fragments.
pub fn browser_uri(url: &str) -> bool {
    if url.len() > MAX_URL_BYTES || url.chars().any(char::is_control) {
        return false;
    }
    let Some((scheme, _)) = url.split_once(':') else {
        return false;
    };
    let mut chars = scheme.bytes();
    matches!(chars.next(),Some(b) if b.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'-' | b'.'))
        && !scheme.eq_ignore_ascii_case("javascript")
        && !scheme.eq_ignore_ascii_case("vbscript")
}

fn allowed_navigation(url: &str, file: Option<&str>) -> bool {
    browser_uri(url) && file.is_none_or(|file| is_web_url(url) || url.split('#').next() == file.split('#').next())
}

use std::sync::atomic::{AtomicBool, Ordering};
type OfficeSlot = std::rc::Rc<std::cell::Cell<Option<OfficeRequest>>>;

// COM requests and their deferrals remain on the WebView STA. Only owned text
// crosses to the bounded, lazily started reader. A new navigation drops the slot.
struct OfficeRequest {
    args: webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2WebResourceRequestedEventArgs,
    deferral: webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Deferral,
    env: ICoreWebView2Environment,
    cancelled: Arc<AtomicBool>,
    result: std::sync::mpsc::Receiver<Result<String, crate::office::Error>>,
    generation: u64,
    updates: SharedUpdates,
    wake: Rc<dyn Fn()>,
    responded: bool,
}

impl OfficeRequest {
    fn respond(&mut self, html: &str) -> windows::core::Result<()> {
        use windows::Win32::UI::Shell::SHCreateMemStream;
        use windows::core::w;
        unsafe {
            let stream = SHCreateMemStream(Some(html.as_bytes()));
            let response=self.env.CreateWebResourceResponse(stream.as_ref(),200,w!("OK"),
              w!("Content-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; sandbox\r\nX-Content-Type-Options: nosniff"))?;
            self.args.SetResponse(&response)?;
        }
        self.responded = true;
        Ok(())
    }
}
impl Drop for OfficeRequest {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        if !self.responded {
            let _ = self.respond("<!doctype html>");
        }
        unsafe {
            let _ = self.deferral.Complete();
        }
    }
}

struct OfficeJob {
    uri: String,
    kind: crate::office::Format,
    cancelled: Arc<AtomicBool>,
    reply: std::sync::mpsc::SyncSender<Result<String, crate::office::Error>>,
}

fn document_reader() -> std::io::Result<std::sync::mpsc::SyncSender<OfficeJob>> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<OfficeJob>(MAX_LIVE_VIEWS);
    let sta = unsafe { GetCurrentThreadId() };
    std::thread::Builder::new()
        .name("barehand-office".into())
        .spawn(move || {
            for job in rx {
                if job.cancelled.load(Ordering::Relaxed) {
                    continue;
                }
                let result = crate::office::render(&job.uri, job.kind, &job.cancelled);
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
    use std::sync::mpsc::TryRecvError;
    let Some(mut req) = view.office.take() else { return };
    if req.generation != view.generation.get() {
        return;
    }
    let message = match req.result.try_recv() {
        Err(TryRecvError::Empty) => {
            view.office.set(Some(req));
            return;
        }
        Ok(Ok(html)) if req.respond(&html).is_ok() => return,
        Ok(Err(crate::office::Error::Cancelled)) => return,
        Ok(Err(crate::office::Error::TooLarge)) => "This document is too large for an in-browser preview.",
        _ => "Could not preview this Office document. Open it with the system app instead.",
    };
    read_state(
        &view.webview,
        view.id,
        req.generation,
        &req.updates,
        &req.wake,
        Some(false),
        Some(message.to_owned()),
    );
}

fn install_office_preview(
    view: &LiveView,
    env: ICoreWebView2Environment,
    updates: SharedUpdates,
    wake: Rc<dyn Fn()>,
) -> windows::core::Result<()> {
    use webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT;
    use webview2_com::WebResourceRequestedEventHandler;
    use windows::core::w;
    let mut token = 0;
    let slot = view.office.clone();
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
                let Some(kind) = crate::office::format(&uri) else {
                    return Ok(());
                };
                let (reply, result) = std::sync::mpsc::sync_channel(1);
                let job = OfficeJob {
                    uri,
                    kind,
                    cancelled: Arc::default(),
                    reply,
                };
                let pending = OfficeRequest {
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
                slot.set(Some(pending));
                if let Ok(tx) = reader.get_or_init(document_reader) {
                    let _ = tx.try_send(job);
                }
                Ok(())
            })),
            &mut token,
        )?;
    }
    Ok(())
}

fn install_events(
    webview: &ICoreWebView2,
    id: u64,
    generation: Rc<std::cell::Cell<u64>>,
    updates: SharedUpdates,
    wake: Rc<dyn Fn()>,
    initial: &str,
) -> Result<(), String> {
    let file = (id == 0 && initial.starts_with("file:")).then(|| initial.to_owned());
    let mut token = 0;
    unsafe {
        if let Ok(settings) = webview.Settings() {
            let _ = settings.SetAreDefaultContextMenusEnabled(false);
            let _ = settings.SetAreDevToolsEnabled(false);
        }
        let (u, w, g) = (updates.clone(), wake.clone(), generation.clone());
        webview
            .add_NavigationStarting(
                &NavigationStartingEventHandler::create(Box::new(move |_sender, args| {
                    if let Some(args) = args {
                        let url = read_string(|p| args.Uri(p));
                        if !allowed_navigation(&url, file.as_deref()) {
                            args.SetCancel(true)?;
                            update(&u, &w, |state| {
                                if let Some(tab) = state.tabs.iter_mut().find(|tab| tab.id == id) {
                                    tab.loading = false;
                                    tab.error = Some("This address cannot be opened in this view.".into());
                                }
                            });
                            return Ok(());
                        }
                    }
                    update(&u, &w, |state| {
                        let at = state.tabs.iter().position(|s| s.id == id).unwrap_or_else(|| {
                            if state.tabs.len() >= MAX_LIVE_VIEWS {
                                state.tabs.remove(0);
                            }
                            state.tabs.push(PreviewTabSnapshot {
                                id,
                                ..Default::default()
                            });
                            state.tabs.len() - 1
                        });
                        let tab = &mut state.tabs[at];
                        if tab.generation != g.get() {
                            tab.url.clear();
                        }
                        tab.generation = g.get();
                        tab.loading = true;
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
            webview15
                .add_FaviconChanged(
                    &FaviconChangedEventHandler::create(Box::new(move |sender, _| {
                        if let Some(webview) = sender {
                            fetch_favicon(&webview, id, &g, &u, &w);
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
                        read_state(&view, id, g.get(), &u, &w, None, None);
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
                        read_state(&view, id, g.get(), &u, &w, None, None);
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
                        read_state(&view, id, g.get(), &u, &w, None, None);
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
                            Some(false),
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
                        if user.as_bool() && allowed_navigation(&url, None) {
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
    generation: &Rc<std::cell::Cell<u64>>,
    updates: &SharedUpdates,
    wake: &Rc<dyn Fn()>,
) {
    let Ok(webview) = webview.cast::<ICoreWebView2_15>() else {
        return;
    };
    let (updates, wake, generation) = (updates.clone(), wake.clone(), generation.clone());
    let _ = unsafe {
        webview.GetFavicon(
            COREWEBVIEW2_FAVICON_IMAGE_FORMAT_PNG,
            &GetFaviconCompletedHandler::create(Box::new(move |result, stream| {
                let bytes = if result.is_ok() {
                    stream.and_then(|stream| read_favicon(&stream))
                } else {
                    None
                };
                update(&updates, &wake, |state| {
                    // Discard a favicon read that finished after a newer navigation, and clear
                    // the icon when this page has none so the old site's icon never sticks.
                    if let Some(tab) = state.tabs.iter_mut().find(|tab| tab.id == id)
                        && tab.generation == generation.get()
                    {
                        tab.favicon = bytes;
                    }
                });
                Ok(())
            })),
        )
    };
}

fn read_favicon(stream: &windows::Win32::System::Com::IStream) -> Option<Vec<u8>> {
    // Favicons are tiny; a cap keeps a malformed stream from growing the UI snapshot without bound.
    const MAX_FAVICON_BYTES: usize = 256 * 1024;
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
    (!bytes.is_empty()).then_some(bytes)
}

fn install_shortcuts(
    controller: &ICoreWebView2Controller,
    id: u64,
    updates: SharedUpdates,
    wake: Rc<dyn Fn()>,
) -> Result<(), String> {
    let mut token = 0;
    unsafe {
        controller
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
                    // Files keep their native document keyboard commands.
                    if id == 0 {
                        return Ok(());
                    }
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

/// The preview's physical-pixel geometry from the window's own physical rectangle: the
/// top-left corner of the client area and its size. winit reports both, so no frame arithmetic
/// (and no scale conversion) is involved.
pub fn physical_area(outer: (i32, i32), inner: (i32, i32)) -> ([i32; 2], [i32; 2]) {
    ([outer.0, outer.1], [inner.0, inner.1])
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
            assert!(allowed_navigation(url, None), "{url}");
        }
        for url in [
            "javascript:alert(1)",
            "vbscript:msgbox(1)",
            "https://a\0b",
            "no scheme",
            "1bad:scheme",
        ] {
            assert!(!allowed_navigation(url, None), "{url}");
        }
        assert!(!allowed_navigation(
            &format!("https://a/{}", "x".repeat(MAX_URL_BYTES)),
            None
        ));
    }

    #[test]
    fn only_hidden_preview_views_ask_for_low_memory() {
        assert_eq!(memory_target_level(true), COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL);
        assert_eq!(memory_target_level(false), COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW);
    }

    #[test]
    fn file_permissions_cover_only_the_requested_document_and_its_fragments() {
        let file = "file:///C:/workspace/one.html";
        assert!(allowed_navigation(file, Some(file)));
        assert!(allowed_navigation(&format!("{file}#section"), Some(file)));
        assert!(!allowed_navigation("file:///C:/workspace/two.html", Some(file)));
        assert!(!allowed_navigation("file:///C:/workspace/one.html.bak", Some(file)));
        assert!(allowed_navigation("https://example.org", Some(file)));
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
                menu: None,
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
    fn closed_tab_is_not_resurrected_by_pending_activation_and_can_be_restored() {
        let host = unstarted_host();
        let activate = || host.activate(3, "https://example.org", 1, PreviewAction::Navigate, &[3]);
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
        host.set_bounds(i32::MIN, i32::MAX, i32::MAX, i32::MIN);
        assert_eq!(
            host.sent.lock().unwrap().layout.unwrap().size,
            [MAX_CONTROLLER_PIXELS, 0]
        );
        host.set_area([0, 0], [9000, 40]);
        let sent = host.sent.lock().unwrap().layout.unwrap();
        assert_eq!(sent.size, [MAX_CONTROLLER_PIXELS, 40]);
        host.set_area([0, 0], [5_000, 20_000]);
        let sent = host.sent.lock().unwrap().layout.unwrap();
        assert_eq!(sent.size, [5_000, MAX_CONTROLLER_PIXELS]);
        // A normal window is passed through untouched, so scrolling does not change its size.
        host.set_area([10, 20], [800, 600]);
        let sent = host.sent.lock().unwrap().layout.unwrap();
        assert_eq!((sent.origin, sent.size), ([10, 20], [800, 600]));
    }

    #[test]
    fn the_child_area_is_the_window_s_physical_client_rect() {
        // The window's physical outer corner and the client size it reports, both unchanged.
        assert_eq!(physical_area((900, 700), (800, 600)), ([900, 700], [800, 600]));
        // Resizing keeps the origin and takes the new client size.
        assert_eq!(physical_area((900, 700), (1024, 768)), ([900, 700], [1024, 768]));
    }
}
