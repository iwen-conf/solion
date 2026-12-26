//! Slint `Platform` implementation backed by Sunxi Disp2 + ION DMA-BUF (zero `/dev/fb0`).

use std::cell::RefCell;
use std::os::fd::RawFd;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use i_slint_core::api::{EventLoopError, LogicalSize, PlatformError};
use i_slint_core::platform::{EventLoopProxy, Platform, WindowAdapter, WindowEvent};
use i_slint_core::renderer::RendererSealed;

use crate::disp2::{Disp2Config, Disp2Display, DisplaySurface, HeadlessDisplay};
use crate::error::Error;
use crate::input::{InputConfig, InputManager};
use crate::scheduler::{
    FrameScheduler, calculate_poll_timeout_ms, duration_to_nanos, elapsed_nanos,
};
use crate::window::{FrameTelemetry, PresentMode, SolionWindowAdapter};

const EVENTFD_BUFFER_LEN: usize = 8;
const DEFAULT_POLL_TIMEOUT: Duration = Duration::from_millis(16);

#[derive(Clone)]
struct SolionProxy {
    quit_flag: Arc<AtomicBool>,
    sender: Sender<Box<dyn FnOnce() + Send>>,
    event_fd: RawFd,
}

impl SolionProxy {
    fn notify(&self) -> Result<(), EventLoopError> {
        let val: u64 = 1;
        // SAFETY: `self.event_fd` is a valid non-blocking eventfd accepting an 8-byte write.
        let rc = unsafe {
            libc::write(
                self.event_fd,
                (&val as *const u64).cast::<libc::c_void>(),
                EVENTFD_BUFFER_LEN,
            )
        };
        if rc < 0 {
            return Err(EventLoopError::EventLoopTerminated);
        }
        Ok(())
    }
}

impl EventLoopProxy for SolionProxy {
    fn quit_event_loop(&self) -> Result<(), EventLoopError> {
        self.quit_flag.store(true, Ordering::Relaxed);
        self.notify()
    }

    fn invoke_from_event_loop(
        &self,
        event: Box<dyn FnOnce() + Send>,
    ) -> Result<(), EventLoopError> {
        self.sender
            .send(event)
            .map_err(|_| EventLoopError::EventLoopTerminated)?;
        self.notify()
    }
}

enum FontSource {
    Memory(&'static [u8]),
    Path(PathBuf),
}

enum SurfaceFactory {
    Disp2(Disp2Config),
    Headless { width: u32, height: u32 },
}

type TelemetryCallback = Box<dyn FnMut(FrameTelemetry)>;

/// Builder for configuring and constructing a [`SolionPlatform`].
pub struct SolionPlatformBuilder {
    present_mode: PresentMode,
    disp2_config: Disp2Config,
    input_config: InputConfig,
    show_cursor: bool,
    target_fps: u32,
    design_size: Option<(f32, f32)>,
    fonts: Vec<FontSource>,
    telemetry_cb: Option<TelemetryCallback>,
    log_every: Option<u64>,
}

impl Default for SolionPlatformBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl SolionPlatformBuilder {
    /// Creates a builder with T113 defaults (`ShadowDirty`, `ch=1/lyr=1/z=20`, disable fb0 `ch=1/lyr=0`).
    pub fn new() -> Self {
        let log_every = std::env::var("SLINT_DISP2_LOG_EVERY")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&n| n > 0);
        Self {
            present_mode: PresentMode::from_env(),
            disp2_config: Disp2Config::default(),
            input_config: InputConfig::default(),
            show_cursor: std::env::var("SLINT_SHOW_CURSOR")
                .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
                .unwrap_or(true),
            target_fps: 60,
            design_size: None,
            fonts: Vec::new(),
            telemetry_cb: None,
            log_every,
        }
    }

    /// Selects between [`PresentMode::ShadowDirty`] and [`PresentMode::DirectDmaBuf`].
    pub fn with_present_mode(mut self, mode: PresentMode) -> Self {
        self.present_mode = mode;
        self
    }

    /// Replaces the Sunxi Disp2 + ION configuration.
    pub fn with_disp2_config(mut self, config: Disp2Config) -> Self {
        self.disp2_config = config;
        self
    }

    /// Sets the target DE2 hardware `(channel, layer_id, zorder)`.
    pub fn with_channel_layer(mut self, channel: u32, layer_id: u32, zorder: u8) -> Self {
        self.disp2_config.channel = channel;
        self.disp2_config.layer_id = layer_id;
        self.disp2_config.zorder = zorder;
        self
    }

    /// Configures which legacy fb0 DE2 layer to turn off at startup (`None` keeps it enabled).
    pub fn with_disable_legacy_fb0(mut self, layer: Option<(u32, u32)>) -> Self {
        self.disp2_config.disable_legacy_fb0_layer = layer;
        self
    }

    /// Replaces the evdev input configuration.
    pub fn with_input_config(mut self, config: InputConfig) -> Self {
        self.input_config = config;
        self
    }

    /// Enables or disables automatic `/dev/input/event*` discovery.
    pub fn with_input_autodiscovery(mut self, enable: bool) -> Self {
        self.input_config.autodiscovery = enable;
        self
    }

    /// Sets an input device name whitelist.
    pub fn with_input_whitelist(mut self, list: Vec<String>) -> Self {
        self.input_config.whitelist = list;
        self
    }

    /// Sets an input device name blacklist.
    pub fn with_input_blacklist(mut self, list: Vec<String>) -> Self {
        self.input_config.blacklist = list;
        self
    }

    /// Controls whether a software cursor is drawn when a relative mouse is present.
    pub fn with_show_cursor(mut self, enable: bool) -> Self {
        self.show_cursor = enable;
        self
    }

    /// Sets the target frame rate used by the scheduler (default: `60`).
    pub fn with_target_fps(mut self, fps: u32) -> Self {
        self.target_fps = fps;
        self
    }

    /// Sets a logical design size scaled to fit the physical display.
    pub fn with_design_size(mut self, width: f32, height: f32) -> Self {
        self.design_size = Some((width, height));
        self
    }

    /// Registers a static font slice with Slint's software renderer during initialization.
    pub fn with_font_bytes(mut self, data: &'static [u8]) -> Self {
        self.fonts.push(FontSource::Memory(data));
        self
    }

    /// Registers a font file path with Slint's software renderer during initialization.
    pub fn with_font_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.fonts.push(FontSource::Path(path.into()));
        self
    }

    /// Attaches a callback receiving [`FrameTelemetry`] after every render attempt.
    pub fn with_telemetry_callback(mut self, cb: impl FnMut(FrameTelemetry) + 'static) -> Self {
        self.telemetry_cb = Some(Box::new(cb));
        self
    }

    /// Builds a hardware Sunxi Disp2 + ION platform.
    pub fn build(self) -> Result<SolionPlatform, Error> {
        let surface_factory = SurfaceFactory::Disp2(self.disp2_config.clone());
        SolionPlatform::new_internal(self, surface_factory)
    }

    /// Builds a headless in-memory platform for tests, CI, and `--headless` benchmarks.
    pub fn build_headless(self, width: u32, height: u32) -> Result<SolionPlatform, Error> {
        let surface_factory = SurfaceFactory::Headless { width, height };
        SolionPlatform::new_internal(self, surface_factory)
    }
}

/// Slint `Platform` backed by Sunxi Disp2 + ION DMA-BUF (or [`HeadlessDisplay`]).
///
/// Opens zero `/dev/fb0`, opens zero `/dev/tty*`, and installs zero `ctrlc` signal handlers.
pub struct SolionPlatform {
    present_mode: PresentMode,
    surface_factory: RefCell<SurfaceFactory>,
    input_config: InputConfig,
    show_cursor: bool,
    target_fps: u32,
    design_size: Option<(f32, f32)>,
    fonts: Vec<FontSource>,
    telemetry_cb: RefCell<Option<TelemetryCallback>>,
    log_every: Option<u64>,

    adapter: RefCell<Option<Rc<SolionWindowAdapter>>>,
    input_manager: RefCell<Option<InputManager>>,
    event_fd: RawFd,
    quit_flag: Arc<AtomicBool>,
    event_receiver: Receiver<Box<dyn FnOnce() + Send>>,
    proxy: SolionProxy,
}

impl SolionPlatform {
    /// Creates a platform with default Allwinner T113 configuration.
    pub fn new() -> Result<Self, Error> {
        SolionPlatformBuilder::new().build()
    }

    fn new_internal(
        builder: SolionPlatformBuilder,
        surface_factory: SurfaceFactory,
    ) -> Result<Self, Error> {
        // SAFETY: `eventfd` returns a new fd or -1 on error.
        let event_fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if event_fd == -1 {
            return Err(Error::Io(std::io::Error::last_os_error()));
        }
        let (sender, event_receiver) = channel();
        let quit_flag = Arc::new(AtomicBool::new(false));
        let proxy = SolionProxy {
            quit_flag: quit_flag.clone(),
            sender,
            event_fd,
        };

        Ok(Self {
            present_mode: builder.present_mode,
            surface_factory: RefCell::new(surface_factory),
            input_config: builder.input_config,
            show_cursor: builder.show_cursor,
            target_fps: builder.target_fps,
            design_size: builder.design_size,
            fonts: builder.fonts,
            telemetry_cb: RefCell::new(builder.telemetry_cb),
            log_every: builder.log_every,
            adapter: RefCell::new(None),
            input_manager: RefCell::new(None),
            event_fd,
            quit_flag,
            event_receiver,
            proxy,
        })
    }

    /// Returns the created window adapter, if `create_window_adapter` has run.
    pub fn adapter(&self) -> Option<Rc<SolionWindowAdapter>> {
        self.adapter.borrow().clone()
    }
}

impl Drop for SolionPlatform {
    fn drop(&mut self) {
        if self.event_fd != -1 {
            // SAFETY: `self.event_fd` is owned by this platform instance.
            unsafe {
                libc::close(self.event_fd);
            }
        }
    }
}

impl Platform for SolionPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        let (surface, is_headless): (Box<dyn DisplaySurface>, bool) = match &*self
            .surface_factory
            .borrow()
        {
            SurfaceFactory::Disp2(cfg) => {
                let disp = Disp2Display::open_with_config(cfg.clone())
                    .map_err(|e| PlatformError::Other(format!("Disp2 open failed: {e}")))?;
                let info = disp.info();
                tracing::info!(
                    "Solion Disp2+ION ready: {}x{} ch={} lyr={} z={} heap={} (id={}) fds={:?} mode={:?}",
                    info.width,
                    info.height,
                    info.channel,
                    info.layer_id,
                    info.zorder,
                    info.heap_name,
                    info.heap_id,
                    info.dmabuf_fds,
                    self.present_mode,
                );
                (Box::new(disp), false)
            }
            SurfaceFactory::Headless { width, height } => {
                let disp = HeadlessDisplay::new(*width, *height)
                    .map_err(|e| PlatformError::Other(format!("Headless init failed: {e}")))?;
                (Box::new(disp), true)
            }
        };

        let width = surface.width();
        let height = surface.height();
        let (design_width, design_height) = self
            .design_size
            .or_else(|| {
                let w = std::env::var("SLINT_DESIGN_WIDTH")
                    .ok()?
                    .parse::<f32>()
                    .ok()?;
                let h = std::env::var("SLINT_DESIGN_HEIGHT")
                    .ok()?
                    .parse::<f32>()
                    .ok()?;
                Some((w, h))
            })
            .unwrap_or((width as f32, height as f32));
        let scale_factor = if (design_width - width as f32).abs() > f32::EPSILON
            || (design_height - height as f32).abs() > f32::EPSILON
        {
            (width as f32 / design_width).min(height as f32 / design_height)
        } else {
            1.0
        };

        let input_manager = if is_headless {
            InputManager::empty(width, height, scale_factor)
        } else {
            InputManager::new(width, height, scale_factor, self.input_config.clone())
        };
        *self.input_manager.borrow_mut() = Some(input_manager);

        let adapter =
            SolionWindowAdapter::new(surface, self.present_mode).map_err(PlatformError::from)?;

        for font in &self.fonts {
            match font {
                FontSource::Memory(bytes) => {
                    if let Err(err) = adapter.renderer.register_font_from_memory(bytes) {
                        tracing::warn!("Failed to register memory font: {err}");
                    }
                }
                FontSource::Path(path) => {
                    if let Err(err) = adapter.renderer.register_font_from_path(path) {
                        tracing::warn!("Failed to register font {:?}: {err}", path);
                    }
                }
            }
        }
        if let Ok(env_font) = std::env::var("SLINT_FONT_PATH")
            && !env_font.is_empty()
            && let Err(err) = adapter
                .renderer
                .register_font_from_path(std::path::Path::new(&env_font))
        {
            tracing::warn!("Failed to register SLINT_FONT_PATH {env_font}: {err}");
        }

        adapter.window.dispatch_event(WindowEvent::Resized {
            size: LogicalSize::new(design_width, design_height),
        });
        adapter
            .window
            .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });

        *self.adapter.borrow_mut() = Some(adapter.clone());
        Ok(adapter)
    }

    fn run_event_loop(&self) -> Result<(), PlatformError> {
        let adapter = self
            .adapter
            .borrow()
            .clone()
            .ok_or_else(|| PlatformError::Other("Window adapter not created".into()))?;
        let window = adapter.window.clone();
        let mut input_guard = self.input_manager.borrow_mut();
        let input_manager = input_guard
            .as_mut()
            .ok_or_else(|| PlatformError::Other("Input manager not initialized".into()))?;

        let clock = Instant::now();
        let mut scheduler = FrameScheduler::with_target_fps(self.target_fps);
        let mut cursor_visible = false;

        loop {
            if self.quit_flag.load(Ordering::Relaxed) {
                break;
            }
            while let Ok(task) = self.event_receiver.try_recv() {
                task();
            }

            let now_ns = elapsed_nanos(clock);
            i_slint_core::platform::update_timers_and_animations();
            scheduler.observe_animation(now_ns, window.has_active_animations());

            let mut has_pointer_move = false;
            for event in input_manager.poll() {
                if matches!(event, WindowEvent::PointerMoved { .. }) {
                    has_pointer_move = true;
                }
                window.dispatch_event(event);
                adapter.needs_redraw.set(true);
            }

            let should_show_cursor = self.show_cursor && input_manager.has_pointer_device();
            if should_show_cursor != cursor_visible {
                cursor_visible = should_show_cursor;
                adapter.needs_redraw.set(true);
            }
            if has_pointer_move && cursor_visible {
                adapter.needs_redraw.set(true);
            }

            let after_input_ns = elapsed_nanos(clock);
            if adapter.needs_redraw.get() {
                scheduler.request_redraw(after_input_ns);
            }
            scheduler.observe_animation(after_input_ns, window.has_active_animations());

            if scheduler.should_render(after_input_ns)
                && let Some(token) = scheduler.begin_frame(after_input_ns)
            {
                adapter.needs_redraw.set(false);
                let cursor_pos = cursor_visible.then(|| input_manager.pointer_position());
                let telemetry = match adapter.render_frame(cursor_pos) {
                    Ok(t) => Some(t),
                    Err(err) => {
                        tracing::error!("Frame render error: {err}");
                        adapter.needs_redraw.set(true);
                        None
                    }
                };
                let after_render_ns = elapsed_nanos(clock);
                scheduler
                    .finish_frame(
                        token,
                        after_render_ns,
                        window.has_active_animations(),
                        adapter.needs_redraw.get(),
                    )
                    .map_err(|e| PlatformError::Other(format!("Scheduler error: {e}")))?;

                if let Some(t) = telemetry {
                    if let Some(every) = self.log_every
                        && t.frame_index.is_multiple_of(every)
                    {
                        tracing::info!(
                            "frame={} mode={:?} presented={} render={:.2}ms present={:.2}ms dirty_rects={} dirty_bytes={}",
                            t.frame_index,
                            t.mode,
                            t.presented,
                            t.render_ms(),
                            t.present_ms(),
                            t.dirty_rects,
                            t.dirty_bytes
                        );
                    }
                    if let Some(cb) = self.telemetry_cb.borrow_mut().as_mut() {
                        cb(t);
                    }
                }
            }

            if self.quit_flag.load(Ordering::Relaxed) {
                break;
            }

            let poll_now_ns = elapsed_nanos(clock);
            scheduler.clear_deadline_if_idle();
            let next_timer_ns = i_slint_core::platform::duration_until_next_timer_update()
                .map(|d| poll_now_ns.saturating_add(duration_to_nanos(d)));
            let timeout_ms = calculate_poll_timeout_ms(
                poll_now_ns,
                next_timer_ns,
                scheduler.next_frame_deadline_ns(),
                DEFAULT_POLL_TIMEOUT,
            );

            let input_fds = input_manager.poll_fds();
            let mut poll_fds = Vec::with_capacity(input_fds.len() + 1);
            for fd in input_fds {
                poll_fds.push(libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
            poll_fds.push(libc::pollfd {
                fd: self.event_fd,
                events: libc::POLLIN,
                revents: 0,
            });

            // SAFETY: `poll_fds` is valid for `poll_fds.len()` entries.
            let ret = unsafe {
                libc::poll(
                    poll_fds.as_mut_ptr(),
                    poll_fds.len() as libc::nfds_t,
                    timeout_ms,
                )
            };
            if ret > 0
                && let Some(last) = poll_fds.last()
                && (last.revents & libc::POLLIN) != 0
            {
                let mut val: u64 = 0;
                // SAFETY: `event_fd` is readable and `val` holds 8 bytes.
                let _ = unsafe {
                    libc::read(
                        self.event_fd,
                        (&mut val as *mut u64).cast::<libc::c_void>(),
                        EVENTFD_BUFFER_LEN,
                    )
                };
            }
        }
        Ok(())
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(self.proxy.clone()))
    }
}
