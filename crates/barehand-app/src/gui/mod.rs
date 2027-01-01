//! The winit host: window, surface, egui input, on-demand frame pacing, VRR boost and the event
//! loop's wake path from worker threads.

mod app;
mod attachments;
mod background;
mod changes_diff;
mod changes_panel;
pub(crate) mod context_menu;
mod context_view;
mod conversation;
mod dropdown;
pub(crate) mod file_links;
mod find;
mod git_panel;
pub(crate) mod i18n;
mod markdown;
mod menubar_history;
mod pacing;
mod preview;
pub(crate) mod reply_images;
mod review;
mod search;
mod selectable;
mod shell_shared;
pub(crate) mod shortcuts;
pub(crate) mod status_card;
mod storage;
pub(crate) mod syntax;
mod timeline;
mod workbench_header;

use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::ViewportId;
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalSize;
use winit::dpi::{LogicalPosition, LogicalSize, PhysicalPosition};
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;
use winit::window::{Theme, Window, WindowId};

use barehand_core::config::{Config, ThemeMode};
use barehand_core::paths::Paths;
use barehand_platform::vrr;
use barehand_platform::webview::PreviewHost;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use app::App;

/// Messages that can wake the event loop.
#[derive(Debug, Clone)]
pub(crate) enum UserEvent {
    /// A worker thread has new state for the UI.
    Agent,
    /// The web preview host finished or failed something; redraw to poll it.
    Preview,
    TextDragEnded,
    /// An egui worker requested a future frame; the pass number discards already-serviced wakes.
    Repaint {
        at: Instant,
        pass: u64,
    },
}

/// The screen rectangle and navigation the Preview tab has assigned to the WebView2 child.
#[derive(Clone, Copy)]
pub(super) struct PreviewSurface {
    pub rect: egui::Rect,
    pub menu: Option<egui::Rect>,
    pub generation: u64,
    pub id: u64,
    pub action: barehand_platform::webview::PreviewAction,
}

/// Build the event loop and run the window until it closes.
pub fn run() {
    let _single_instance = match barehand_platform::single_instance::acquire() {
        barehand_platform::single_instance::Instance::Primary(guard) => Some(guard),
        barehand_platform::single_instance::Instance::Existing => return,
        barehand_platform::single_instance::Instance::Unavailable(error) => {
            eprintln!("barehand: {error}");
            None
        }
    };
    // Windows precision touchpads otherwise arrive as coarse WM_MOUSEWHEEL line notches.
    // Winit reads this when the event loop is built, so it must be set first; when the
    // platform rejects the registration, wheel input falls back to the normal line path.
    #[cfg(target_os = "windows")]
    winit::platform::windows::set_touchpad_wheels(true);
    let event_loop = match EventLoop::<UserEvent>::with_user_event().build() {
        Ok(event_loop) => event_loop,
        Err(error) => {
            eprintln!("barehand: the event loop could not start: {error}");
            return;
        }
    };
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy = event_loop.create_proxy();
    let mut shell = Shell::new(proxy);
    if let Err(error) = event_loop.run_app(&mut shell) {
        eprintln!("barehand: {error}");
    }
}

struct Shell {
    ctx: egui::Context,
    proxy: EventLoopProxy<UserEvent>,
    window: Option<Arc<Window>>,
    state: Option<egui_winit::State>,
    painter: Option<egui_wgpu::winit::Painter>,
    app: Option<App>,
    clear: [f32; 4],
    dark: bool,
    next_frame: Option<Instant>,
    pointer_held: bool,
    drag_source: Option<egui::text_selection::TextDragSource>,
    boost_active: bool,
    boost_last_input: Instant,
    #[cfg(debug_assertions)]
    texture_report: Option<(Instant, std::ffi::OsString)>,
    shutting_down: bool,
    preview_host: Option<PreviewHost>,
    /// Last activation identifies startup failures without cross-tab generation collisions.
    preview_activation: Option<(u64, u64)>,
    preview_failed_activation: Option<(u64, u64)>,
    /// Nominal presentation period, independent of idle time and redraw bursts.
    display_clock: Option<(winit::monitor::MonitorHandle, f32)>,
    modifiers: ModifiersState,
    ime_composing: bool,
}

impl Shell {
    fn new(proxy: EventLoopProxy<UserEvent>) -> Self {
        let paths = Paths::discover();
        let (config, config_recovery, version) = crate::config_health::load(&paths);
        let dark = theme_is_dark(&config);
        let ctx = egui::Context::default();
        let repaint_proxy = proxy.clone();
        ctx.set_request_repaint_callback(move |info| {
            if info.viewport_id == ViewportId::ROOT
                && let Some(at) = Instant::now().checked_add(info.delay)
            {
                let _ = repaint_proxy.send_event(UserEvent::Repaint {
                    at,
                    pass: info.current_cumulative_pass_nr,
                });
            }
        });
        barehand_ui::install(&ctx, dark);
        let wheel_lines = barehand_platform::system::wheel_scroll_lines();
        ctx.options_mut(|options| {
            options.input_options.line_scroll_speed = wheel_line_scroll_speed(wheel_lines);
        });
        configure_motion(&ctx);
        // Must happen before the swap chain is created.
        let _ = vrr::disable_vblank_virtualization();
        let mut app = App::new(&ctx, paths, config, dark, proxy.clone(), config_recovery);
        app.config_version = version;
        let clear = app.palette().bg.to_normalized_gamma_f32();
        Self {
            ctx,
            proxy,
            window: None,
            state: None,
            painter: None,
            app: Some(app),
            clear,
            dark,
            next_frame: None,
            pointer_held: false,
            drag_source: None,
            boost_active: false,
            boost_last_input: Instant::now(),
            #[cfg(debug_assertions)]
            texture_report: std::env::var_os("BAREHAND_QA_TEX_REPORT")
                .map(|path| (Instant::now() + Duration::from_secs(3), path)),
            shutting_down: false,
            preview_host: None,
            preview_activation: None,
            preview_failed_activation: None,
            display_clock: None,
            modifiers: ModifiersState::empty(),
            ime_composing: false,
        }
    }

    fn set_boost(&mut self, on: bool) {
        if self.boost_active != on {
            let _ = vrr::set_compositor_boost(on);
            self.boost_active = on;
        }
    }

    fn start_text_drag(&mut self, window: &Window) {
        let Some(payload) = egui::DragAndDrop::payload::<egui::text_selection::DraggedText>(&self.ctx) else {
            return;
        };
        egui::DragAndDrop::clear_payload(&self.ctx);
        let (Some(hwnd), Some(app), Some(state)) = (window_hwnd(window), self.app.as_mut(), self.state.as_mut()) else {
            return;
        };
        let egui::text_selection::DraggedText { text, source } = Arc::unwrap_or_clone(payload);
        let preview = App::drag_preview(&self.ctx, &text);
        let style = app.drag_style();
        let proxy = self.proxy.clone();
        if !barehand_platform::window::post_text_drag(hwnd, move || {
            if let Err(error) = barehand_platform::drag_out::drag_text(text, preview, style) {
                log::warn!("{error}");
            }
            let _ = proxy.send_event(UserEvent::TextDragEnded);
        }) {
            return;
        }
        app.begin_text_drag(&self.ctx);
        self.drag_source = source;
        // Hand capture to OLE without generating a click or a second drop.
        state
            .egui_input_mut()
            .events
            .push(egui::Event::PointerCancelled(egui::PointerButton::Primary));
        self.pointer_held = false;
        self.set_boost(false);
        window.request_redraw();
    }

    fn pointer_input(&mut self, dragging: bool) {
        self.boost_last_input = Instant::now();
        if dragging {
            self.set_boost(true);
        }
    }

    fn save_and_leave(&mut self, window: &Window, event_loop: &ActiveEventLoop) {
        if self.shutting_down {
            event_loop.exit();
            return;
        }
        self.shutting_down = true;
        self.set_boost(false);
        if let Some(app) = self.app.as_mut() {
            // Windows moves minimized windows to sentinel coordinates. Neither those nor
            // the maximized monitor's origin describe the normal restore rectangle.
            if !window.is_minimized().unwrap_or(false) {
                let maximized = window.is_maximized();
                let logical = window
                    .inner_size()
                    .to_logical::<f32>(if qa_1x() { 1.0 } else { window.scale_factor() });
                let position = window.outer_position().ok().filter(|_| !maximized);
                app.persist_window(
                    (!maximized).then_some((logical.width, logical.height)),
                    position.map(|p| (p.x, p.y)),
                    maximized,
                );
            }
            // Close is committed and the normal restore geometry is captured. Dismiss the
            // native window before draining writers; they must finish in order on shutdown.
            window.set_visible(false);
            app.shutdown();
        }
        event_loop.exit();
    }

    /// The one close gate shared by every window-close path. Native requests (Alt+F4, taskbar,
    /// Win+Tab, the title-bar system menu, the native Close button and our own title-bar Close)
    /// all arrive here through `CloseRequested` after a `WM_CLOSE`. A closing UI button posts the
    /// same native message instead of exiting directly, so no route can skip the working-session
    /// confirmation.
    fn request_close(&mut self, window: &Window, event_loop: &ActiveEventLoop) {
        if let Some(app) = self.app.as_mut()
            && !app.confirm_close()
        {
            window.request_redraw();
            return;
        }
        self.save_and_leave(window, event_loop);
    }

    fn create_window(&mut self, event_loop: &ActiveEventLoop) -> Result<(), String> {
        let app = self.app.as_ref().ok_or("the application is not ready")?;
        let window_state = &app.config().window;
        let maximized = window_state.maximized;
        // winit's initial `LogicalSize` conversion can use a stale scale factor when the
        // process first attaches to a monitor. Convert explicitly with the monitor the window
        // will appear on, so the saved logical size stays logical at every DPI.
        let qa_1x = qa_1x();
        let position = window_state.x.zip(window_state.y);
        let monitor = position.and_then(|pos| {
            event_loop.available_monitors().find(|m| {
                let width = (window_state.width as f64 * if qa_1x { 1.0 } else { m.scale_factor() }) as u32;
                titlebar_visible(pos, width.min(m.size().width), m.position(), m.size())
            })
        });
        let position = position.filter(|_| monitor.is_some());
        let monitor = monitor.or_else(|| event_loop.primary_monitor());
        let scale = if qa_1x {
            1.0
        } else {
            monitor.as_ref().map_or(1.0, |m| m.scale_factor())
        };
        let mut inner = PhysicalSize::new(
            (window_state.width as f64 * scale).round().max(1.0) as u32,
            (window_state.height as f64 * scale).round().max(1.0) as u32,
        );
        if let Some(monitor) = monitor {
            let size = monitor.size();
            inner.width = inner.width.min(size.width);
            inner.height = inner.height.min(size.height);
        }
        let minimum = PhysicalSize::new((420.0 * scale).round() as u32, (480.0 * scale).round() as u32);
        let mut attributes = Window::default_attributes()
            .with_title("Barehand")
            .with_decorations(false)
            .with_inner_size(inner)
            .with_min_inner_size(minimum)
            .with_visible(false);
        if let Some((width, height, rgba)) = barehand_ui::brand::icon_rgba(256)
            && let Ok(icon) = winit::window::Icon::from_rgba(rgba, width, height)
        {
            attributes = attributes.with_window_icon(Some(icon));
        }
        if let Some((x, y)) = position {
            attributes = attributes.with_position(PhysicalPosition::new(x, y));
        }
        let window = Arc::new(
            event_loop
                .create_window(attributes)
                .map_err(|error| error.to_string())?,
        );
        if let Some(hwnd) = window_hwnd(&window) {
            let _ = barehand_platform::window::prepare_frameless(hwnd);
            let _ = barehand_platform::window::install_custom_titlebar(hwnd);
        }
        // SW_MAXIMIZE shows even a hidden HWND. Let Windows compute the maximized client
        // and normal restore bounds before sizing the swap chain, but do not let DWM expose
        // that implicit show (or the subsequent SW_SHOW) until the first present.
        let cloaked =
            window_hwnd(&window).filter(|&hwnd| maximized && barehand_platform::window::cloak(hwnd, true).is_ok());
        if cloaked.is_some() {
            window.set_maximized(true);
            // winit reapplies SW_MAXIMIZE when visibility changes. Finish *both* show
            // transitions before attaching the surface, never between present and reveal.
            window.set_visible(true);
        }
        // Passing a fixed theme at creation suppresses winit's WM_SETTINGCHANGE listener,
        // including after a later switch back to System. Keep that listener subscribed.
        if app.config().theme != ThemeMode::System {
            window.set_theme(Some(if self.dark { Theme::Dark } else { Theme::Light }));
        }
        let state = egui_winit::State::new(
            self.ctx.clone(),
            ViewportId::ROOT,
            window.as_ref(),
            Some(window.scale_factor() as f32),
            Some(if self.dark { Theme::Dark } else { Theme::Light }),
            Some(2048),
        );
        if qa_1x {
            // Design review and pixel comparison use one physical pixel per CSS pixel. The
            // release build leaves egui at the monitor's native scale.
            self.ctx.set_zoom_factor(1.0 / window.scale_factor() as f32);
        }
        let painter = open_painter(&self.ctx, &window)?;
        self.update_display_clock(&window);
        self.window = Some(window.clone());
        self.state = Some(state);
        self.painter = Some(painter);
        // Paint while still hidden, then show the window, so the first visible frame is a fully
        // composed splash instead of the unpainted client area.
        self.redraw(event_loop);
        if let Some(hwnd) = cloaked {
            barehand_platform::window::cloak(hwnd, false)?;
        } else {
            window.set_visible(true);
            if maximized {
                // If cloaking was unavailable, at least show a painted normal window first.
                window.set_maximized(true);
            }
        }
        window.request_redraw();
        Ok(())
    }

    fn redraw(&mut self, event_loop: &ActiveEventLoop) {
        let Some(window) = self.window.clone() else {
            return;
        };
        let Some(painter) = self.painter.as_mut() else {
            return;
        };
        let Some(state) = self.state.as_mut() else {
            return;
        };
        let Some(app) = self.app.as_mut() else {
            return;
        };

        app.preview_context();
        if let Some(snapshot) = self.preview_host.as_ref().and_then(PreviewHost::take_snapshot) {
            // A page menu must leave the native selection focused until a command is chosen.
            if snapshot.shortcut.is_some()
                && let Some(host) = self.preview_host.as_ref()
            {
                host.focus_parent();
            }
            app.update_preview_state(&self.ctx, snapshot);
        }
        if app.preview_occluded()
            && let Some(host) = self.preview_host.as_ref()
        {
            host.set_visible(false);
        }
        let worker_pending = app.drain_worker(&self.ctx);
        let mut raw_input = state.take_egui_input(&window);
        route_ime_keys(&mut raw_input.events, &mut self.ime_composing);
        if let Some((_, period)) = &self.display_clock {
            raw_input.predicted_dt = *period;
        }
        let mut earliest = worker_pending.then_some(Duration::from_millis(16));
        let full_output = self.ctx.run_ui(raw_input, |ui| app.ui(ui));
        for output in full_output.viewport_output.into_values() {
            if output.repaint_delay < Duration::MAX {
                earliest = Some(earliest.map_or(output.repaint_delay, |old| old.min(output.repaint_delay)));
            }
            for command in output.commands {
                match command {
                    egui::ViewportCommand::Close => {
                        // Our own title-bar actions request the same native close as every
                        // other Windows close surface. WM_CLOSE becomes CloseRequested and reaches
                        // the shared gate above; a direct exit here would skip confirmation.
                        let posted = window_hwnd(&window).is_some_and(barehand_platform::window::request_close);
                        if !posted {
                            log::error!("could not post WM_CLOSE to the main window");
                        }
                    }
                    egui::ViewportCommand::Focus => {
                        window.focus_window();
                        if let Some(host) = self.preview_host.as_ref() {
                            host.focus_parent();
                        }
                    }
                    egui::ViewportCommand::Title(title) => window.set_title(&title),
                    egui::ViewportCommand::Visible(visible) => window.set_visible(visible),
                    egui::ViewportCommand::InnerSize(size) => {
                        let _ = window.request_inner_size(LogicalSize::new(size.x, size.y));
                    }
                    egui::ViewportCommand::Minimized(minimized) => window.set_minimized(minimized),
                    egui::ViewportCommand::Maximized(maximized) => window.set_maximized(maximized),
                    egui::ViewportCommand::Fullscreen(fullscreen) => {
                        window.set_fullscreen(fullscreen.then_some(winit::window::Fullscreen::Borderless(None)));
                    }
                    egui::ViewportCommand::RequestUserAttention(kind) => {
                        window.request_user_attention(match kind {
                            egui::UserAttentionType::Reset => None,
                            egui::UserAttentionType::Critical => Some(winit::window::UserAttentionType::Critical),
                            egui::UserAttentionType::Informational => {
                                Some(winit::window::UserAttentionType::Informational)
                            }
                        });
                    }
                    egui::ViewportCommand::SetTheme(theme) => {
                        window.set_theme(match theme {
                            egui::SystemTheme::Dark => Some(Theme::Dark),
                            egui::SystemTheme::Light => Some(Theme::Light),
                            egui::SystemTheme::SystemDefault => None,
                        });
                    }
                    egui::ViewportCommand::CursorPosition(position) => {
                        let _ = window.set_cursor_position(LogicalPosition::new(position.x as f64, position.y as f64));
                    }
                    _ => {}
                }
            }
        }
        app.set_window_maximized(window.is_maximized());
        state.handle_platform_output_with_event_loop(&window, event_loop, full_output.platform_output);

        // Keep the swap-chain clear in step with the app's palette *before* the present. Updating
        // it after painting left a single frame of the previous theme showing at startup and when
        // the theme flipped.
        let dark = app.dark();
        if dark != self.dark {
            self.dark = dark;
            self.clear = app.palette().bg.to_normalized_gamma_f32();
            configure_motion(&self.ctx);
            window.set_theme(Some(if dark { Theme::Dark } else { Theme::Light }));
        }
        let pixels_per_point = full_output.pixels_per_point;
        if pixels_per_point <= 0.0 {
            return;
        }
        let clipped = self.ctx.tessellate(full_output.shapes, pixels_per_point);
        let mut textures_delta = full_output.textures_delta;
        // The surface was attached once in create_window; resize events keep it current.
        painter.paint_and_update_textures(
            ViewportId::ROOT,
            pixels_per_point,
            self.clear,
            &clipped,
            &mut textures_delta,
            Vec::new(),
            &window,
        );
        // OLE pumps WM_PAINT but not winit's about_to_wait. Let an animated
        // insertion caret settle even when the pointer has stopped moving.
        if state.egui_input().hovered_text && earliest == Some(Duration::ZERO) {
            window.request_redraw();
        }
        self.next_frame = earliest.and_then(|delay| Instant::now().checked_add(delay));
        #[cfg(debug_assertions)]
        if let Some((due, path)) = &self.texture_report {
            if *due <= Instant::now() {
                write_tex_report(&self.ctx, painter, path);
                self.texture_report = None;
            } else {
                self.next_frame = Some(self.next_frame.map_or(*due, |next| next.min(*due)));
            }
        }
        update_preview(
            &mut self.preview_host,
            &mut self.preview_activation,
            &mut self.preview_failed_activation,
            &self.proxy,
            &self.ctx,
            app,
            &window,
        );
        if self.pointer_held {
            self.start_text_drag(&window);
        }
    }
}

/// Device limits for the UI device. Everything except the binding reservation keeps wgpu's
/// defaults; the D3D12 backend uses the binding reservation to size its descriptor heap.
fn renderer_limits() -> wgpu::Limits {
    wgpu::Limits {
        max_non_sampler_bindings: 16_384,
        ..wgpu::Limits::default()
    }
}

/// Keep wgpu's suballocator from reserving the large default blocks at startup.
fn renderer_memory_hints() -> wgpu::MemoryHints {
    // `MemoryUsage` starts at an 8 MB device block and a 4 MB host block. The settled
    // application allocates only 2.4–3.2 MB, so the first device block is half empty.
    // Start the device suballocator at 4 MB and let it grow on demand; the host side keeps
    // wgpu's 4 MB `MemoryUsage` block. This removes one reserved 4 MB slab without changing
    // any per-frame behavior.
    wgpu::MemoryHints::Manual {
        suballocated_device_memory_block_size: 4 * 1024 * 1024..64 * 1024 * 1024,
    }
}

fn renderer_instance_descriptor() -> wgpu::InstanceDescriptor {
    wgpu::InstanceDescriptor {
        backends: wgpu::Backends::DX12,
        // `InstanceFlags::default()` turns on validation (and the D3D12 debug layer)
        // in debug builds, which costs tens of MB of process and GPU memory on top
        // of the driver's device allocation. This is an application, not a wgpu
        // test harness; opt into validation explicitly with WGPU_VALIDATION=1 when
        // it is actually needed.
        flags: wgpu::InstanceFlags::empty().with_env(),
        memory_budget_thresholds: Default::default(),
        backend_options: Default::default(),
        display: None,
    }
}

fn renderer_device_descriptor() -> wgpu::DeviceDescriptor<'static> {
    wgpu::DeviceDescriptor {
        label: Some("barehand"),
        required_features: wgpu::Features::empty(),
        // The D3D12 backend sizes its shader-visible CBV/SRV/UAV descriptor heap from
        // this limit. wgpu's default of 1,000,000 bindings reserves a heap the UI will
        // never come close to using (tens of MB on Windows/Adreno); egui needs a few
        // hundred descriptors at most, so keep a generous but bounded reservation.
        required_limits: renderer_limits(),
        // wgpu's default (`Performance`) preallocates a 128 MB device block and a 64 MB
        // host block at device creation even though the UI only uses a few hundred KB of
        // them. `MemoryUsage` starts at 8 MB + 4 MB and still grows to 64 MB + 32 MB as
        // the texture atlas grows, so it costs nothing for a UI workload and saves ~180 MB
        // of committed memory at startup.
        memory_hints: renderer_memory_hints(),
        ..Default::default()
    }
}

fn create_painter(ctx: &egui::Context) -> egui_wgpu::winit::Painter {
    let setup = egui_wgpu::WgpuSetup::CreateNew(egui_wgpu::WgpuSetupCreateNew {
        instance_descriptor: renderer_instance_descriptor(),
        power_preference: wgpu::PowerPreference::HighPerformance,
        device_descriptor: Arc::new(|_adapter| renderer_device_descriptor()),
        ..egui_wgpu::WgpuSetupCreateNew::without_display_handle()
    });
    let wgpu_config = egui_wgpu::WgpuConfiguration {
        surface: egui_wgpu::SurfaceConfig {
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: Some(frame_latency()),
        },
        wgpu_setup: setup,
        ..Default::default()
    };
    pollster::block_on(egui_wgpu::winit::Painter::new(
        ctx.clone(),
        wgpu_config,
        false,
        egui_wgpu::RendererOptions {
            msaa_samples: 1,
            depth_stencil_format: None,
            dithering: true,
            ..Default::default()
        },
    ))
}

/// One frame of latency saves a full-window DX12 buffer versus wgpu's default of two.
fn frame_latency() -> u32 {
    #[cfg(debug_assertions)]
    if let Ok(value) = std::env::var("BAREHAND_QA_FRAME_LATENCY")
        && let Some(latency) = parse_frame_latency(&value)
    {
        return latency;
    }
    1
}

#[cfg(any(debug_assertions, test))]
fn parse_frame_latency(value: &str) -> Option<u32> {
    value.parse::<u32>().ok().filter(|latency| (1..=3).contains(latency))
}

#[cfg(debug_assertions)]
fn write_tex_report(ctx: &egui::Context, painter: &egui_wgpu::winit::Painter, path: &std::ffi::OsStr) {
    use std::fmt::Write as _;
    let mut out = String::new();
    if let Some(state) = painter.render_state()
        && let Some(report) = state.device.generate_allocator_report()
    {
        let _ = writeln!(
            out,
            "ALLOCATED {} RESERVED {} BLOCKS {:?}",
            report.total_allocated_bytes,
            report.total_reserved_bytes,
            report.blocks.iter().map(|block| block.size).collect::<Vec<_>>()
        );
        for allocation in &report.allocations {
            let _ = writeln!(out, "{} {} {}", allocation.size, allocation.offset, allocation.name);
        }
    }
    let manager = ctx.tex_manager();
    let manager = manager.read();
    let _ = writeln!(out, "EGUI TEXTURES {}", manager.num_allocated());
    for (id, meta) in manager.allocated() {
        let _ = writeln!(
            out,
            "{id:?} {}x{} {} bytes {}",
            meta.size[0],
            meta.size[1],
            meta.bytes_used(),
            meta.name
        );
    }
    drop(manager);
    let _ = std::fs::write(path, out);
}

fn open_painter(ctx: &egui::Context, window: &Arc<Window>) -> Result<egui_wgpu::winit::Painter, String> {
    let mut painter = create_painter(ctx);
    pollster::block_on(painter.set_window(ViewportId::ROOT, Some(window.clone())))
        .map_err(|error| error.to_string())?;
    Ok(painter)
}

impl Drop for Shell {
    fn drop(&mut self) {
        // Close the browser controller before the parent window is destroyed.
        self.preview_host = None;
    }
}

fn update_preview(
    host: &mut Option<PreviewHost>,
    activation: &mut Option<(u64, u64)>,
    failed_activation: &mut Option<(u64, u64)>,
    proxy: &EventLoopProxy<UserEvent>,
    ctx: &egui::Context,
    app: &mut App,
    window: &Window,
) {
    let surface = app.preview_surface();
    if surface.is_none() && host.is_none() {
        return;
    }
    let mut ids = [0; barehand_platform::webview::MAX_BROWSER_TABS];
    let retained = {
        let tabs = app.preview_tabs().retained();
        let count = tabs.len();
        for (slot, id) in ids.iter_mut().zip(tabs) {
            *slot = id;
        }
        &ids[..count]
    };
    if let Some(error) = host.as_ref().and_then(PreviewHost::take_error) {
        app.set_preview_host_error(Some(error));
        *failed_activation = *activation;
        *host = None;
        *activation = None;
        ctx.request_repaint();
        return;
    }
    // Activation carries its own retained set. A separate prune before it would
    // tear down the visible HWND before the STA knows its replacement.
    let hide = |current: &PreviewHost| {
        current.set_visible(false);
        current.retain_tabs(retained);
    };
    let Some(surface) = surface else {
        if let Some(current) = host.as_ref() {
            hide(current);
        }
        return;
    };
    let key = (surface.id, surface.generation);
    if host.is_none() {
        if *failed_activation == Some(key) {
            return;
        }
        let Some(parent) = window_hwnd(window) else {
            app.set_preview_host_error(Some("The main window has no Win32 handle.".to_owned()));
            *failed_activation = Some(key);
            ctx.request_repaint();
            return;
        };
        let proxy = proxy.clone();
        let wake: Box<dyn Fn() + Send + 'static> = Box::new(move || {
            let _ = proxy.send_event(UserEvent::Preview);
        });
        match PreviewHost::new(parent, &app.preview_data_dir(), crate::export::markdown_preview, wake) {
            Ok(created) => {
                app.set_preview_host_error(None);
                *failed_activation = None;
                *host = Some(created);
            }
            Err(error) => {
                app.set_preview_host_error(Some(error));
                *failed_activation = Some(key);
                ctx.request_repaint();
                return;
            }
        }
    }
    let Some(current) = host.as_ref() else {
        return;
    };
    let scale = ctx.pixels_per_point().max(0.1);
    let left = (surface.rect.left() * scale).round() as i32;
    let top = (surface.rect.top() * scale).round() as i32;
    let right = (surface.rect.right() * scale).round() as i32;
    let bottom = (surface.rect.bottom() * scale).round() as i32;
    if right <= left || bottom <= top {
        hide(current);
        return;
    }
    let Some(url) = app.preview_tabs().url_for(surface) else {
        hide(current);
        return;
    };
    let menu = surface
        .menu
        .filter(|panel| panel.intersects(surface.rect))
        .map(|panel| barehand_platform::webview::MenuCutout {
            // Keep the original corners even if the panel starts above the child.
            edges: [
                (panel.left() * scale).floor() as i32 - left,
                (panel.top() * scale).floor() as i32 - top,
                (panel.right() * scale).ceil() as i32 - left,
                (panel.bottom() * scale).ceil() as i32 - top,
            ],
            radius: (f32::from(barehand_ui::theme::MENU_RADIUS) * scale).round() as i32,
        });
    current.set_layout([left, top], [right - left, bottom - top], menu, app.preview_menu_open());
    current.activate(
        surface.id,
        url,
        surface.generation,
        surface.action,
        retained,
        app.current_folder().map(std::path::Path::new),
    );
    *activation = Some(key);
    current.set_visible(true);
}

fn window_hwnd(window: &Window) -> Option<isize> {
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
        _ => None,
    }
}

impl Shell {
    fn update_display_clock(&mut self, window: &Window) {
        let Some(monitor) = window.current_monitor() else {
            return;
        };
        if self.display_clock.as_ref().is_some_and(|(old, _)| old == &monitor) {
            return;
        }
        let rate = monitor
            .refresh_rate_millihertz()
            .filter(|hz| *hz != 0)
            .unwrap_or(60_000);
        self.display_clock = Some((monitor, (1000.0 / rate as f32).clamp(1.0 / 480.0, 0.05)));
    }
}

impl ApplicationHandler<UserEvent> for Shell {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        if let Err(error) = self.create_window(event_loop) {
            log::error!("could not create the main window: {error}");
            eprintln!("barehand: could not create the main window: {error}");
            event_loop.exit();
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, window_id: WindowId, event: WindowEvent) {
        let Some(window) = self.window.clone() else {
            return;
        };
        if window.id() != window_id {
            return;
        }

        if let WindowEvent::CloseRequested = event {
            self.request_close(&window, event_loop);
            return;
        }
        // After a confirmed exit, only pump native messages and outstanding receipts.
        // In particular a late media completion must not start another turn.
        if self.app.as_ref().is_some_and(|app| app.closing) {
            return;
        }

        if let WindowEvent::MouseWheel {
            source: Some(winit::event::TouchpadWheelSource::Touchpad),
            phase: winit::event::TouchPhase::Started,
            ..
        } = &event
        {
            // ninput keeps this setting across gestures. Use about half the Win11
            // translation deceleration for long reading surfaces; restore the normal
            // rate for compact panes. Contact deltas, rails and pinch stay native.
            let reading = self.app.as_ref().is_some_and(|app| app.pointer_over_log);
            winit::platform::windows::set_touchpad_deceleration(&window, if reading { 0.0013 } else { 0.00264 });
        }
        if let WindowEvent::ModifiersChanged(mods) = &event {
            self.modifiers = mods.state();
        }
        // Clear the host's composing flag synchronously with native focus/IME end so a key
        // arriving before the next redraw is never swallowed as a candidate-navigation key.
        if matches!(
            &event,
            WindowEvent::Focused(false) | WindowEvent::Ime(winit::event::Ime::Disabled)
        ) {
            self.ime_composing = false;
        }
        // Windows may still translate Win+Space to a space. The system owns this
        // shortcut, and egui's non-macOS modifiers do not carry the Windows key.
        if let WindowEvent::KeyboardInput { event: key, .. } = &event
            && key.state == ElementState::Pressed
            && self.modifiers.super_key()
            && key.physical_key == PhysicalKey::Code(KeyCode::Space)
        {
            return;
        }
        let mut terminal_control = false;
        if let WindowEvent::KeyboardInput {
            event: key,
            is_synthetic: false,
            ..
        } = &event
            && key.state == ElementState::Pressed
            && let Some(app) = self.app.as_mut()
        {
            if let Some(plain) = composer_paste_mode(self.modifiers, key.physical_key)
                && app.composer_wants_clipboard_paste(&self.ctx)
            {
                if !key.repeat
                    && let Some(state) = &mut self.state
                {
                    app.composer_paste(&self.ctx, plain, Some(&mut state.egui_input_mut().events));
                    window.request_redraw();
                }
                return;
            }
            if self.modifiers.control_key() && app.terminal_wants_keys() {
                // egui-winit suppresses text for Ctrl+Alt. Only forward the printable text
                // Windows actually committed with all modifiers (AltGr), not the base key.
                if self.modifiers.alt_key()
                    && let Some(text) = key.text_with_all_modifiers()
                    && !text.is_empty()
                    && !text.contains(char::is_control)
                    && let Some(state) = self.state.as_mut()
                {
                    state.egui_input_mut().events.push(egui::Event::Text(text.to_owned()));
                    window.request_redraw();
                    return;
                }
                // Keep Ctrl+C/X distinguishable from Ctrl+Insert, Shift+Delete and menu
                // actions. The dock needs the actual key to decide whether to interrupt.
                terminal_control = matches!(key.physical_key, PhysicalKey::Code(KeyCode::KeyC | KeyCode::KeyX));
            }
        }

        let response = self.state.as_mut().map(|state| {
            // Windows can end composition without sending a final empty preedit.
            // egui-winit ignores Disabled; clear the preedit in the same event stream.
            if matches!(&event, WindowEvent::Ime(winit::event::Ime::Disabled)) {
                state
                    .egui_input_mut()
                    .events
                    .push(egui::Event::Ime(egui::ImeEvent::Preedit {
                        text: String::new(),
                        active_range_chars: None,
                    }));
            }
            if !terminal_control {
                return state.on_window_event(&window, &event);
            }
            state.set_clipboard_shortcuts(false);
            let response = state.on_window_event(&window, &event);
            state.set_clipboard_shortcuts(true);
            response
        });
        if needs_event_redraw(&event, response.is_some_and(|response| response.repaint)) {
            window.request_redraw();
        }

        match &event {
            WindowEvent::RedrawRequested => self.redraw(event_loop),
            WindowEvent::Moved(_) => self.update_display_clock(&window),
            WindowEvent::DroppedText(_) => {
                if let Some(state) = &mut self.state
                    && let Some(drop) = &mut state.egui_input_mut().dropped_text
                {
                    drop.source = self.drag_source.take();
                }
            }
            WindowEvent::DroppedFile(path) => {
                if let Some(app) = self.app.as_mut() {
                    app.set_file_drag(false);
                    app.dropped_files(&self.ctx, vec![path.clone()]);
                }
                window.request_redraw();
            }
            WindowEvent::HoveredFile(_) => {
                if let Some(app) = self.app.as_mut() {
                    app.set_file_drag(true);
                }
                window.request_redraw();
            }
            WindowEvent::HoveredFileCancelled => {
                if let Some(app) = self.app.as_mut() {
                    app.set_file_drag(false);
                }
                window.request_redraw();
            }
            WindowEvent::Resized(size) => {
                // A minimized window can report a tiny non-zero client size; that is not a real
                // surface size change. The normal resize arrives when the window is restored.
                if !window.is_minimized().unwrap_or(false)
                    && size.width > 0
                    && size.height > 0
                    && let Some(painter) = self.painter.as_mut()
                    && let (Some(width), Some(height)) = (
                        std::num::NonZeroU32::new(size.width),
                        std::num::NonZeroU32::new(size.height),
                    )
                {
                    painter.on_window_resized(ViewportId::ROOT, width, height);
                }
                window.request_redraw();
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                let scale = if qa_1x() { 1.0 } else { *scale_factor };
                window.set_min_inner_size(Some(LogicalSize::new(420.0, 480.0).to_physical::<u32>(scale)));
                self.update_display_clock(&window);
                window.request_redraw();
            }
            WindowEvent::ThemeChanged(_) => {
                if let Some(app) = self.app.as_mut() {
                    if app.config().theme == ThemeMode::System {
                        app.apply_theme(&self.ctx);
                    } else {
                        window.set_theme(Some(if app.dark() { Theme::Dark } else { Theme::Light }));
                    }
                }
                window.request_redraw();
            }
            WindowEvent::Focused(focused) => {
                if !focused {
                    self.modifiers = ModifiersState::empty();
                    self.pointer_held = false;
                    self.set_boost(false);
                }
                if let Some(app) = self.app.as_mut() {
                    app.set_focused(*focused);
                    if !*focused {
                        app.dismiss_transient_menus(&self.ctx);
                        app.finish_text_drag(&self.ctx);
                    }
                }
                if *focused {
                    window.request_user_attention(None);
                    configure_motion(&self.ctx);
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button,
                ..
            } => {
                if *button == MouseButton::Left {
                    self.pointer_held = true;
                    self.pointer_input(true);
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button,
                ..
            } => {
                if *button == MouseButton::Left {
                    self.pointer_held = false;
                    self.set_boost(false);
                }
            }
            WindowEvent::CursorMoved { .. } => {
                if self.pointer_held {
                    self.pointer_input(true);
                }
            }
            WindowEvent::MouseWheel { .. } => {
                self.pointer_input(true);
            }
            _ => {}
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Repaint { at, pass } => {
                if pass >= self.ctx.cumulative_pass_nr() {
                    self.next_frame = Some(self.next_frame.map_or(at, |current| current.min(at)));
                }
                return;
            }
            UserEvent::TextDragEnded => {
                self.drag_source = None;
                if let Some(app) = &mut self.app {
                    app.finish_text_drag(&self.ctx);
                }
            }
            UserEvent::Agent | UserEvent::Preview => {}
        }
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(app) = &mut self.app
            && app.closing
        {
            // Also works with a minimized window where no redraw may be delivered.
            let backlog = app.drain_worker(&self.ctx);
            if !app.awaiting_input() {
                if let Some(window) = self.window.clone() {
                    self.save_and_leave(&window, event_loop);
                }
            } else {
                event_loop.set_control_flow(if backlog { ControlFlow::Poll } else { ControlFlow::Wait });
            }
            return;
        }
        let now = Instant::now();
        if self.boost_active {
            let since = now.saturating_duration_since(self.boost_last_input);
            // A wheel-only boost lasts briefly; a held pointer is released at button-up, with a
            // watchdog in case the release is lost.
            if since > Duration::from_millis(if self.pointer_held { 1500 } else { 250 }) {
                self.set_boost(false);
            }
        }
        let boost_deadline = if self.boost_active {
            Some(self.boost_last_input + Duration::from_millis(if self.pointer_held { 1500 } else { 250 }))
        } else {
            None
        };
        let (redraw, deadline) = wait_deadline(now, &mut self.next_frame, boost_deadline);
        if redraw && let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
        event_loop.set_control_flow(match deadline {
            Some(deadline) => ControlFlow::WaitUntil(deadline),
            None => ControlFlow::Wait,
        });
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.set_boost(false);
        if !self.shutting_down
            && let Some(app) = self.app.as_mut()
        {
            app.shutdown();
        }
    }
}

fn theme_is_dark(config: &Config) -> bool {
    match config.theme {
        ThemeMode::System => barehand_platform::system::prefers_dark(),
        ThemeMode::Light => false,
        ThemeMode::Dark => true,
    }
}

/// The byte offset of character `char_index`, or the string's length when it runs out.
///
/// Every text field in the shell maps egui's character index onto a slice boundary; the mentions
/// and slash completions do it too, so the rule lives here instead of in each of them.
pub(super) fn char_to_byte(text: &str, char_index: usize) -> usize {
    text.char_indices()
        .nth(char_index)
        .map(|(byte, _)| byte)
        .unwrap_or(text.len())
}

/// Windows' wheel-lines preference as egui's per-line wheel multiplier.
///
/// Winit reports a Windows wheel notch as one `Line` unit, so this also converts notches to
/// points. Chromium and Electron scroll 120 CSS pixels for the default three-line notch;
/// 40 points per line matches that while still following the user's Windows wheel setting.
fn wheel_line_scroll_speed(lines: Option<u32>) -> f32 {
    const DEFAULT_LINES: u32 = 3;
    const PIXELS_PER_LINE: f32 = 40.0;
    // SPI_GETWHEELSCROLLLINES returns WHEEL_PAGESCROLL (u32::MAX) for "one screen at a time".
    // Winit has no page-wheel unit here, so keep the conventional three-line notch.
    let lines = lines.unwrap_or(DEFAULT_LINES);
    let lines = if lines == u32::MAX {
        DEFAULT_LINES
    } else {
        lines.clamp(1, 20)
    };
    PIXELS_PER_LINE * lines as f32
}

fn qa_1x() -> bool {
    cfg!(debug_assertions) && std::env::var("BAREHAND_QA_DPR").is_ok_and(|value| value == "1")
}

/// Permit negative monitor coordinates and partially offscreen windows, but keep a draggable
/// piece of the title bar reachable after a display is disconnected or rearranged.
fn titlebar_visible((x, y): (i32, i32), width: u32, origin: PhysicalPosition<i32>, size: PhysicalSize<u32>) -> bool {
    let x = i64::from(x) - i64::from(origin.x);
    let y = i64::from(y) - i64::from(origin.y);
    y >= 0 && y + 32 <= i64::from(size.height) && (x + i64::from(width)).min(i64::from(size.width)) - x.max(0) >= 128
}

/// Candidate navigation belongs to the IME even on frames with no new preedit event.
/// Route it once before egui updates focus or a shortcut can send/stop a conversation.
fn route_ime_keys(events: &mut Vec<egui::Event>, composing: &mut bool) {
    use egui::{Event, ImeEvent, Key};
    events.retain(|event| {
        match event {
            Event::Ime(ImeEvent::Preedit { text, .. }) => *composing = !text.is_empty(),
            Event::Ime(ImeEvent::Commit(_)) | Event::WindowFocused(false) => *composing = false,
            Event::Key {
                pressed: true,
                key:
                    Key::Enter
                    | Key::Escape
                    | Key::Tab
                    | Key::ArrowUp
                    | Key::ArrowDown
                    | Key::ArrowLeft
                    | Key::ArrowRight
                    | Key::PageUp
                    | Key::PageDown
                    | Key::Home
                    | Key::End,
                ..
            } if *composing => return false,
            _ => {}
        }
        true
    });
}

fn composer_paste_mode(modifiers: ModifiersState, key: PhysicalKey) -> Option<bool> {
    if modifiers.alt_key() || modifiers.super_key() {
        return None;
    }
    match key {
        PhysicalKey::Code(KeyCode::KeyV) if modifiers.control_key() => Some(modifiers.shift_key()),
        PhysicalKey::Code(KeyCode::Insert) if modifiers.shift_key() && !modifiers.control_key() => Some(false),
        _ => None,
    }
}

/// egui-winit marks RedrawRequested itself as needing repaint. We service that event below;
/// enqueueing another one here would keep an otherwise idle window rendering forever.
fn needs_event_redraw(event: &WindowEvent, repaint: bool) -> bool {
    repaint && !matches!(event, WindowEvent::RedrawRequested)
}

/// Consume a due frame before choosing the next sleep. Never return a deadline in the past:
/// frame + boost used to keep WaitUntil(expired_frame) spinning until RedrawRequested arrived.
fn wait_deadline(now: Instant, frame: &mut Option<Instant>, boost: Option<Instant>) -> (bool, Option<Instant>) {
    let redraw = frame.is_some_and(|deadline| deadline <= now);
    if redraw {
        *frame = None;
    }
    let deadline = frame
        .iter()
        .copied()
        .chain(boost)
        .filter(|deadline| *deadline > now)
        .min();
    (redraw, deadline)
}

fn motion_enabled(system_enabled: bool, reduced: Option<&str>, qa_dpr: Option<&str>) -> bool {
    system_enabled
        && qa_dpr != Some("1")
        && !reduced
            .is_some_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "yes" | "true" | "on"))
}

fn configure_motion(ctx: &egui::Context) {
    barehand_ui::motion::set_enabled(
        ctx,
        motion_enabled(
            barehand_platform::system::animations_enabled(),
            std::env::var("BAREHAND_REDUCED_MOTION").ok().as_deref(),
            std::env::var("BAREHAND_QA_DPR").ok().as_deref(),
        ),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_positions_need_a_reachable_titlebar() {
        let visible = |pos| titlebar_visible(pos, 800, PhysicalPosition::new(-1920, 0), PhysicalSize::new(1920, 1080));
        assert!(visible((-1920, 0)));
        assert!(visible((-2000, 400)));
        assert!(!visible((-32000, -32000)));
        assert!(!visible((100, 100)));
        assert!(!visible((-1800, 1079)));
        assert!(!visible((i32::MAX, i32::MIN)));
    }

    #[test]
    fn candidate_navigation_is_consumed_across_frames_but_a_later_enter_is_not() {
        use egui::{Event, ImeEvent, Key};
        let press = |key| Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let start = || {
            Event::Ime(ImeEvent::Preedit {
                text: "zhong".into(),
                active_range_chars: None,
            })
        };
        let mut active = false;
        route_ime_keys(&mut vec![start()], &mut active);
        route_ime_keys(&mut vec![], &mut active);
        let mut events = vec![
            press(Key::ArrowUp),
            press(Key::Escape),
            press(Key::Enter),
            Event::Ime(ImeEvent::Commit("中".into())),
            press(Key::Enter),
        ];
        route_ime_keys(&mut events, &mut active);
        assert_eq!(events, [Event::Ime(ImeEvent::Commit("中".into())), press(Key::Enter)]);
        assert!(!active);
        let mut events = vec![start(), Event::WindowFocused(false), press(Key::Tab)];
        route_ime_keys(&mut events, &mut active);
        assert_eq!(events.len(), 3);
    }

    #[test]
    fn composer_intercepts_only_paste_chords_and_respects_plain_text() {
        let ctrl = ModifiersState::CONTROL;
        let shift = ModifiersState::SHIFT;
        let v = PhysicalKey::Code(KeyCode::KeyV);
        assert_eq!(composer_paste_mode(ctrl, v), Some(false));
        assert_eq!(composer_paste_mode(ctrl | shift, v), Some(true));
        assert_eq!(composer_paste_mode(ctrl | ModifiersState::ALT, v), None);
        assert_eq!(composer_paste_mode(shift, KeyCode::Insert.into()), Some(false));
        for key in [KeyCode::Insert, KeyCode::KeyC, KeyCode::KeyX] {
            assert_eq!(composer_paste_mode(ctrl, key.into()), None);
        }
    }

    #[test]
    fn due_frame_with_active_boost_sleeps_until_boost_not_expired_frame() {
        let now = Instant::now();
        let mut frame = Some(now - Duration::from_millis(1));
        let boost = now + Duration::from_millis(100);
        assert_eq!(wait_deadline(now, &mut frame, Some(boost)), (true, Some(boost)));
        assert_eq!(frame, None);
        assert_eq!(wait_deadline(now, &mut frame, Some(boost)), (false, Some(boost)));
    }

    #[test]
    fn future_deadlines_choose_earliest_and_idle_has_no_timer() {
        let now = Instant::now();
        let later = now + Duration::from_millis(50);
        let sooner = now + Duration::from_millis(16);
        let mut frame = Some(later);
        assert_eq!(wait_deadline(now, &mut frame, Some(sooner)), (false, Some(sooner)));
        assert_eq!(frame, Some(later));
        assert_eq!(wait_deadline(later, &mut frame, Some(sooner)), (true, None));
        assert_eq!(wait_deadline(later, &mut frame, None), (false, None));
    }

    #[test]
    fn motion_respects_system_reduced_motion_and_screenshot_override() {
        assert!(motion_enabled(true, None, None));
        assert!(!motion_enabled(false, None, None));
        for reduced in ["1", "yes", "TRUE", " On "] {
            assert!(!motion_enabled(true, Some(reduced), None));
        }
        assert!(!motion_enabled(true, None, Some("1")));
        assert!(motion_enabled(true, Some("0"), Some("2")));
        assert!(!motion_enabled(false, Some("0"), None));
    }

    #[test]
    fn wheel_scroll_speed_matches_three_lines_unless_windows_says_otherwise() {
        assert_eq!(wheel_line_scroll_speed(None), 120.0);
        assert_eq!(wheel_line_scroll_speed(Some(3)), 120.0);
        assert_eq!(wheel_line_scroll_speed(Some(1)), 40.0);
        assert_eq!(wheel_line_scroll_speed(Some(6)), 240.0);
        // "One screen at a time" has no line count; keep the standard three-line notch.
        assert_eq!(wheel_line_scroll_speed(Some(u32::MAX)), 120.0);
        assert_eq!(wheel_line_scroll_speed(Some(0)), 40.0);
        assert_eq!(wheel_line_scroll_speed(Some(10_000)), 800.0);
    }

    #[test]
    fn handling_a_redraw_does_not_schedule_another_redraw() {
        assert!(!needs_event_redraw(&WindowEvent::RedrawRequested, true));
        assert!(needs_event_redraw(&WindowEvent::Focused(true), true));
        assert!(!needs_event_redraw(&WindowEvent::Focused(true), false));
        assert!(needs_event_redraw(
            &WindowEvent::Resized(PhysicalSize::new(800, 600)),
            true
        ));
    }

    #[test]
    fn renderer_limits_bound_the_d3d12_descriptor_heap_without_shrinking_other_limits() {
        let limits = renderer_limits();
        assert_eq!(limits.max_non_sampler_bindings, 16_384);
        let defaults = wgpu::Limits::default();
        assert_eq!(limits.max_texture_dimension_2d, defaults.max_texture_dimension_2d);
        assert_eq!(limits.max_bind_groups, defaults.max_bind_groups);
        assert_eq!(
            limits.max_samplers_per_shader_stage,
            defaults.max_samplers_per_shader_stage
        );
        assert_eq!(limits.max_buffer_size, defaults.max_buffer_size);
    }

    #[test]
    fn renderer_uses_the_small_initial_allocator_blocks() {
        match renderer_memory_hints() {
            wgpu::MemoryHints::Manual {
                suballocated_device_memory_block_size,
            } => {
                assert_eq!(suballocated_device_memory_block_size.start, 4 * 1024 * 1024);
                assert_eq!(suballocated_device_memory_block_size.end, 64 * 1024 * 1024);
            }
            other => panic!("unexpected allocator hints: {other:?}"),
        }
    }

    #[test]
    fn frame_latency_override_is_bounded() {
        assert_eq!(parse_frame_latency("1"), Some(1));
        assert_eq!(parse_frame_latency("2"), Some(2));
        assert_eq!(parse_frame_latency("3"), Some(3));
        assert_eq!(parse_frame_latency("0"), None);
        assert_eq!(parse_frame_latency("4"), None);
        assert_eq!(parse_frame_latency("fast"), None);
    }
}
