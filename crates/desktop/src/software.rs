//! Zero-OpenGL native window host built on `winit`, `egui-winit`, and `softbuffer`.
//!
//! Renders `egui` primitives directly on the CPU into `softbuffer`'s shared-memory
//! framebuffer with zero `unsafe` code and zero Mesa / OpenGL / EGL / Vulkan dependencies.

pub mod raster;

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{ViewportBuilder, ViewportCommand, ViewportId, ViewportInfo};
use egui_winit::ActionRequested;
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::{Window, WindowId};

use fixtester_desktop::{Result, invalid};
use raster::{CpuRasterizer, buffer_to_color_image};

/// Maximum texture side exposed to `egui` for font atlases and images.
const MAX_TEXTURE_SIDE: usize = 8192;

/// Minimum repaint interval while the window is minimized/zero-sized.
const MINIMIZED_REPAINT_INTERVAL: Duration = Duration::from_millis(100);

/// Linux display backend selection override.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnixBackend {
    Wayland,
    X11,
}

#[derive(Debug)]
enum UserEvent {
    RequestRepaint { when: Instant },
    AccessKit(egui_winit::accesskit_winit::Event),
}

impl From<egui_winit::accesskit_winit::Event> for UserEvent {
    fn from(event: egui_winit::accesskit_winit::Event) -> Self {
        Self::AccessKit(event)
    }
}

/// Configuration for running the CPU-rendered native window.
#[derive(Debug)]
pub struct HostOptions {
    pub title: String,
    pub inner_size: [f32; 2],
    pub min_inner_size: [f32; 2],
    pub backend: Option<UnixBackend>,
}

struct WindowHost {
    window: Arc<Window>,
    _context: softbuffer::Context<Arc<Window>>,
    surface: softbuffer::Surface<Arc<Window>, Arc<Window>>,
    surface_size: (u32, u32),
    egui_winit: egui_winit::State,
    viewport_info: ViewportInfo,
    actions_requested: Vec<ActionRequested>,
    close_requested: bool,
}

struct SoftwareRunner<F> {
    options: HostOptions,
    egui_ctx: egui::Context,
    proxy: EventLoopProxy<UserEvent>,
    raster: CpuRasterizer,
    host: Option<WindowHost>,
    next_repaint: Option<Instant>,
    error: Option<fixtester_desktop::Error>,
    draw_ui: F,
}

impl<F: FnMut(&mut egui::Ui)> SoftwareRunner<F> {
    fn schedule_repaint(&mut self, when: Instant) {
        self.next_repaint = Some(
            self.next_repaint
                .map_or(when, |existing| existing.min(when)),
        );
    }

    fn apply_control_flow(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        if let Some(when) = self.next_repaint {
            if when <= now {
                self.next_repaint = None;
                if let Some(host) = &self.host {
                    host.window.request_redraw();
                }
                event_loop.set_control_flow(ControlFlow::Wait);
            } else {
                event_loop.set_control_flow(ControlFlow::WaitUntil(when));
            }
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }

    fn fail(&mut self, event_loop: &ActiveEventLoop, error: fixtester_desktop::Error) {
        self.error = Some(error);
        event_loop.exit();
    }

    fn render_frame(&mut self, event_loop: &ActiveEventLoop) {
        let Some(host) = self.host.as_mut() else {
            return;
        };

        let size = host.window.inner_size();
        egui_winit::update_viewport_info(
            &mut host.viewport_info,
            &self.egui_ctx,
            &host.window,
            false,
        );

        let mut raw_input = host.egui_winit.take_egui_input(&host.window);
        raw_input
            .viewports
            .insert(ViewportId::ROOT, host.viewport_info.clone());
        host.viewport_info.events.clear();

        let mut full_output = self.egui_ctx.run_ui(raw_input, &mut self.draw_ui);
        self.raster
            .apply_textures_delta(&mut full_output.textures_delta);

        let (should_close, mut repaint_delay) = process_root_viewport(
            &self.egui_ctx,
            host,
            full_output.viewport_output.get(&ViewportId::ROOT),
        );

        if should_close {
            self.raster.free_textures(&mut full_output.textures_delta);
            event_loop.exit();
            return;
        }

        let screenshots = drain_host_actions(host);

        let present_result = present_frame(
            host,
            &self.egui_ctx,
            &self.raster,
            size,
            full_output.shapes,
            full_output.pixels_per_point,
            screenshots,
            &mut repaint_delay,
        );

        self.raster.free_textures(&mut full_output.textures_delta);
        if let Err(err) = present_result {
            self.fail(event_loop, err);
            return;
        }
        host.egui_winit
            .handle_platform_output(&host.window, full_output.platform_output);

        if repaint_delay.is_zero() {
            self.schedule_repaint(Instant::now());
        } else if let Some(when) = Instant::now().checked_add(repaint_delay) {
            self.schedule_repaint(when);
        }
    }
}

fn process_root_viewport(
    egui_ctx: &egui::Context,
    host: &mut WindowHost,
    root_output: Option<&egui::ViewportOutput>,
) -> (bool, Duration) {
    let mut should_close = host.close_requested;
    let mut cancel_close = false;
    let mut repaint_delay = Duration::MAX;

    if let Some(root_output) = root_output {
        repaint_delay = root_output.repaint_delay;
        for cmd in &root_output.commands {
            match cmd {
                ViewportCommand::Close => should_close = true,
                ViewportCommand::CancelClose => cancel_close = true,
                _ => {}
            }
        }
        egui_winit::process_viewport_commands(
            egui_ctx,
            &mut host.viewport_info,
            root_output.commands.iter().cloned(),
            &host.window,
            &mut host.actions_requested,
        );
    }

    if cancel_close {
        should_close = false;
        host.close_requested = false;
    }

    (should_close, repaint_delay)
}

fn drain_host_actions(host: &mut WindowHost) -> Vec<egui::ScreenshotCallback> {
    let mut screenshots = Vec::new();
    for action in host.actions_requested.drain(..) {
        match action {
            ActionRequested::Screenshot(callback) => screenshots.push(callback),
            ActionRequested::PaintWhileHidden => {}
            ActionRequested::Cut => {
                host.egui_winit
                    .egui_input_mut()
                    .events
                    .push(egui::Event::Cut);
            }
            ActionRequested::Copy => {
                host.egui_winit
                    .egui_input_mut()
                    .events
                    .push(egui::Event::Copy);
            }
            ActionRequested::Paste => {
                if let Some(contents) = host.egui_winit.clipboard_text() {
                    let contents = contents.replace("\r\n", "\n");
                    if !contents.is_empty() {
                        host.egui_winit
                            .egui_input_mut()
                            .events
                            .push(egui::Event::Paste(contents));
                    }
                } else if let Some(image) = host.egui_winit.clipboard_image() {
                    host.egui_winit
                        .egui_input_mut()
                        .events
                        .push(egui::Event::PasteImage(Arc::new(image)));
                }
            }
        }
    }
    screenshots
}

#[allow(clippy::too_many_arguments)]
fn present_frame(
    host: &mut WindowHost,
    egui_ctx: &egui::Context,
    raster: &CpuRasterizer,
    size: winit::dpi::PhysicalSize<u32>,
    shapes: Vec<egui::epaint::ClippedShape>,
    pixels_per_point: f32,
    screenshots: Vec<egui::ScreenshotCallback>,
    repaint_delay: &mut Duration,
) -> Result<()> {
    let (Some(nz_w), Some(nz_h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
    else {
        if *repaint_delay < MINIMIZED_REPAINT_INTERVAL {
            *repaint_delay = MINIMIZED_REPAINT_INTERVAL;
        }
        return Ok(());
    };

    if host.surface_size != (size.width, size.height) {
        host.surface
            .resize(nz_w, nz_h)
            .map_err(|err| invalid(format!("Failed to resize framebuffer: {err}")))?;
        host.surface_size = (size.width, size.height);
    }

    let clipped_primitives = egui_ctx.tessellate(shapes, pixels_per_point);
    let clear_color = egui_ctx.global_style().visuals.panel_fill;

    let mut buffer = host
        .surface
        .buffer_mut()
        .map_err(|err| invalid(format!("Failed to acquire framebuffer: {err}")))?;

    raster.paint(
        &mut buffer,
        size.width as usize,
        size.height as usize,
        pixels_per_point,
        clear_color,
        &clipped_primitives,
    );

    if !screenshots.is_empty() {
        let shot = Arc::new(buffer_to_color_image(
            &buffer,
            size.width as usize,
            size.height as usize,
        ));
        for callback in screenshots {
            callback.complete(Arc::clone(&shot));
        }
        *repaint_delay = Duration::ZERO;
    }

    host.window.pre_present_notify();
    buffer
        .present()
        .map_err(|err| invalid(format!("Failed to present framebuffer: {err}")))
}

impl<F: FnMut(&mut egui::Ui)> ApplicationHandler<UserEvent> for SoftwareRunner<F> {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.host.is_some() {
            return;
        }

        let builder = ViewportBuilder::default()
            .with_title(self.options.title.clone())
            .with_inner_size(self.options.inner_size)
            .with_min_inner_size(self.options.min_inner_size);

        let window = match egui_winit::create_window(&self.egui_ctx, event_loop, &builder) {
            Ok(window) => Arc::new(window),
            Err(err) => {
                self.fail(
                    event_loop,
                    invalid(format!("Failed to create window: {err}")),
                );
                return;
            }
        };

        let context = match softbuffer::Context::new(Arc::clone(&window)) {
            Ok(context) => context,
            Err(err) => {
                self.fail(
                    event_loop,
                    invalid(format!("Failed to initialize software display: {err}")),
                );
                return;
            }
        };

        let surface = match softbuffer::Surface::new(&context, Arc::clone(&window)) {
            Ok(surface) => surface,
            Err(err) => {
                self.fail(
                    event_loop,
                    invalid(format!("Failed to initialize software surface: {err}")),
                );
                return;
            }
        };

        #[allow(clippy::cast_possible_truncation)]
        let native_ppp = window.scale_factor() as f32;
        let mut egui_winit = egui_winit::State::new(
            self.egui_ctx.clone(),
            ViewportId::ROOT,
            event_loop,
            Some(native_ppp),
            window.theme(),
            Some(MAX_TEXTURE_SIDE),
        );
        egui_winit.init_accesskit(event_loop, &window, self.proxy.clone());

        let mut viewport_info = ViewportInfo::default();
        egui_winit::update_viewport_info(&mut viewport_info, &self.egui_ctx, &window, true);

        window.request_redraw();
        self.host = Some(WindowHost {
            window,
            _context: context,
            surface,
            surface_size: (0, 0),
            egui_winit,
            viewport_info,
            actions_requested: Vec::new(),
            close_requested: false,
        });
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::RequestRepaint { when } => {
                self.schedule_repaint(when);
            }
            UserEvent::AccessKit(accesskit_event) => {
                if let Some(host) = self.host.as_mut() {
                    match accesskit_event.window_event {
                        egui_winit::accesskit_winit::WindowEvent::InitialTreeRequested => {
                            self.egui_ctx.enable_accesskit();
                            self.schedule_repaint(Instant::now());
                        }
                        egui_winit::accesskit_winit::WindowEvent::ActionRequested(request) => {
                            host.egui_winit.on_accesskit_action_request(request);
                            self.schedule_repaint(Instant::now());
                        }
                        egui_winit::accesskit_winit::WindowEvent::AccessibilityDeactivated => {
                            self.egui_ctx.disable_accesskit();
                        }
                    }
                }
            }
        }
        self.apply_control_flow(event_loop);
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        let Some(host) = self.host.as_mut() else {
            return;
        };
        if host.window.id() != window_id {
            return;
        }

        match event {
            WindowEvent::RedrawRequested => {
                self.render_frame(event_loop);
            }
            WindowEvent::CloseRequested => {
                host.close_requested = true;
                host.viewport_info.events.push(egui::ViewportEvent::Close);
                self.schedule_repaint(Instant::now());
            }
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                let _ = host.egui_winit.on_window_event(&host.window, &event);
                self.schedule_repaint(Instant::now());
            }
            WindowEvent::Occluded(occluded) => {
                host.viewport_info.occluded = Some(occluded);
                let _ = host.egui_winit.on_window_event(&host.window, &event);
            }
            other => {
                let response = host.egui_winit.on_window_event(&host.window, &other);
                if response.repaint {
                    self.schedule_repaint(Instant::now());
                }
            }
        }
        self.apply_control_flow(event_loop);
    }

    fn exiting(&mut self, _: &ActiveEventLoop) {
        // Join the clipboard worker while the event loop still owns the Wayland display.
        self.host = None;
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.apply_control_flow(event_loop);
    }
}

/// Run the native `egui` desktop app with pure CPU rendering via `softbuffer`.
pub fn run<I, F>(options: HostOptions, init: I, draw_ui: F) -> Result<()>
where
    I: FnOnce(&egui::Context),
    F: FnMut(&mut egui::Ui),
{
    use winit::platform::wayland::EventLoopBuilderExtWayland as _;
    use winit::platform::x11::EventLoopBuilderExtX11 as _;

    let mut builder = EventLoop::<UserEvent>::with_user_event();
    if let Some(selected) = options.backend {
        match selected {
            UnixBackend::X11 => {
                builder.with_x11();
            }
            UnixBackend::Wayland => {
                builder.with_wayland();
            }
        }
    }

    let event_loop = builder
        .build()
        .map_err(|error| invalid(format!("Failed to initialize event loop: {error}")))?;
    let proxy = event_loop.create_proxy();

    let egui_ctx = egui::Context::default();
    let repaint_proxy = proxy.clone();
    egui_ctx.set_request_repaint_callback(move |info| {
        if let Some(when) = Instant::now().checked_add(info.delay) {
            let _ = repaint_proxy.send_event(UserEvent::RequestRepaint { when });
        }
    });
    init(&egui_ctx);

    let mut runner = SoftwareRunner {
        options,
        egui_ctx,
        proxy,
        raster: CpuRasterizer::default(),
        host: None,
        next_repaint: None,
        error: None,
        draw_ui,
    };

    event_loop
        .run_app(&mut runner)
        .map_err(|error| invalid(format!("Event loop error: {error}")))?;

    if let Some(error) = runner.error {
        return Err(error);
    }
    Ok(())
}
