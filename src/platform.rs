//! Framework-agnostic [`SolionConfig`], [`SolionWaker`], [`SolionRunner`], & optional Slint `Platform`.
//! Integrates demand-gated hardware VSync, [`CoalescingWaker`], and [`DataHub`] async pipes.

use std::os::fd::RawFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::damage::{Point, Rect};
use crate::disp2::{
    Disp2Config, DisplayBackend, DisplaySurface, HeadlessDisplay, VsyncMode, open_display,
};
use crate::error::Error;
use crate::input::{InputConfig, InputEvent, InputManager, pointer_held};
use crate::pipeline::{CoalescingWaker, DataHub};
use crate::pixel::Rotation;
use crate::scheduler::{FramePacer, VsyncHysteresis, wait_fds};
use crate::window::{FrameComposer, FrameTelemetry, PresentMode, TelemetrySnapshot};

fn elapsed_ns(c: &Instant) -> u64 {
    c.elapsed().as_nanos().min(u64::MAX as u128) as u64
}

/// Framework-agnostic configuration for [`SolionRunner`].
#[derive(Clone, Debug)]
pub struct SolionConfig {
    pub backend: DisplayBackend,
    pub present_mode: PresentMode,
    pub vsync_mode: VsyncMode,
    pub rotation: Rotation,
    pub disp2: Disp2Config,
    pub input: InputConfig,
    pub target_fps: u32,
    pub show_cursor: bool,
    pub stats_path: Option<PathBuf>,
    pub headless_size: Option<(u32, u32)>,
}

impl Default for SolionConfig {
    fn default() -> Self {
        let cursor = std::env::var("SOLION_SHOW_CURSOR")
            .or_else(|_| std::env::var("SLINT_SHOW_CURSOR"))
            .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
            .unwrap_or(true);
        Self {
            backend: DisplayBackend::from_env(),
            present_mode: PresentMode::from_env(),
            vsync_mode: VsyncMode::from_env(),
            rotation: Rotation::from_env(),
            disp2: Disp2Config::default(),
            input: InputConfig::default(),
            target_fps: 60,
            show_cursor: cursor,
            stats_path: None,
            headless_size: None,
        }
    }
}

/// Thread-safe `eventfd` wakeup and quit handle shared by `SolionRunner`, Slint, and C-ABI/Mygo.
#[derive(Clone)]
pub struct SolionWaker {
    quit: Arc<AtomicBool>,
    fd: RawFd,
}

impl SolionWaker {
    pub(crate) fn new(quit: Arc<AtomicBool>, fd: RawFd) -> Self {
        Self { quit, fd }
    }

    pub fn wake(&self) -> Result<(), Error> {
        let v: u64 = 1;
        if unsafe { libc::write(self.fd, (&v as *const u64).cast(), 8) } < 0 {
            Err(Error::Io(std::io::Error::last_os_error()))
        } else {
            Ok(())
        }
    }

    pub fn request_quit(&self) -> Result<(), Error> {
        self.quit.store(true, Ordering::Relaxed);
        self.wake()
    }

    pub fn quit_requested(&self) -> bool {
        self.quit.load(Ordering::Relaxed)
    }
}

fn min_deadline(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, y) => x.or(y),
    }
}

fn dur_to_deadline_ns(now_ns: u64, d: Option<std::time::Duration>) -> Option<u64> {
    d.map(|dur| now_ns.saturating_add(dur.as_nanos().min(u64::MAX as u128) as u64))
}

/// Framework-agnostic runtime combining [`FrameComposer`], [`InputManager`], [`FramePacer`],
/// [`VsyncHysteresis`], [`DataHub`], demand-gated hardware VSync, and zero-polling `eventfd` + `ppoll` waiting.
pub struct SolionRunner {
    pub composer: FrameComposer,
    pub input: InputManager,
    pub pacer: FramePacer,
    pub data_hub: DataHub,
    pub show_cursor: bool,
    vsync_hyst: VsyncHysteresis,
    event_fd: RawFd,
    quit: Arc<AtomicBool>,
    waker: SolionWaker,
    coalescer: CoalescingWaker,
    clock: Instant,
    poll_fds: Vec<libc::pollfd>,
}

impl SolionRunner {
    pub fn open(mut cfg: SolionConfig) -> Result<Self, Error> {
        cfg.disp2.vsync_mode = cfg.vsync_mode;
        let surface: Box<dyn DisplaySurface> = match cfg.headless_size {
            Some((w, h)) => Box::new(HeadlessDisplay::new(w, h)?),
            None => open_display(cfg.backend, &cfg.disp2)?,
        };
        let (pw, ph) = (surface.width(), surface.height());
        let mut inp_cfg = cfg.input;
        inp_cfg.rotation_deg = cfg.rotation.degrees();
        let input = if cfg.headless_size.is_some() || cfg.backend == DisplayBackend::Headless {
            InputManager::empty(pw, ph, 1.0)
        } else {
            InputManager::new(pw, ph, 1.0, inp_cfg)
        };
        let event_fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if event_fd == -1 {
            return Err(Error::Io(std::io::Error::last_os_error()));
        }
        let quit = Arc::new(AtomicBool::new(false));
        let waker = SolionWaker::new(quit.clone(), event_fd);
        let coalescer = CoalescingWaker::from_raw_fd(event_fd);
        let mut composer = FrameComposer::new(surface, cfg.present_mode);
        if cfg.stats_path.is_some() {
            composer.set_stats_path(cfg.stats_path);
        }
        Ok(Self {
            composer,
            input,
            pacer: FramePacer::with_fps(cfg.target_fps),
            data_hub: DataHub::new(coalescer.clone()),
            show_cursor: cfg.show_cursor,
            vsync_hyst: VsyncHysteresis::new(),
            event_fd,
            quit,
            waker,
            coalescer,
            clock: Instant::now(),
            poll_fds: Vec::with_capacity(10),
        })
    }

    pub fn waker(&self) -> SolionWaker {
        self.waker.clone()
    }
    pub fn coalescing_waker(&self) -> CoalescingWaker {
        self.coalescer.clone()
    }
    pub fn width(&self) -> u32 {
        self.composer.width()
    }
    pub fn height(&self) -> u32 {
        self.composer.height()
    }
    pub fn stride_pixels(&self) -> usize {
        self.composer.stride_pixels()
    }
    pub fn backend_name(&self) -> &'static str {
        self.composer.backend_name()
    }
    pub fn cursor_position(&self) -> Option<Point> {
        (self.show_cursor && self.input.has_pointer_device()).then(|| self.input.pointer_position())
    }
    pub fn quit_requested(&self) -> bool {
        self.quit.load(Ordering::Relaxed)
    }

    pub fn poll_events(&mut self, out: &mut Vec<InputEvent>) {
        self.input.poll_events_into(out);
    }

    /// Synchronizes VSync hysteresis and `evdev` anti-bounce counters into the composer telemetry.
    pub fn sync_runtime_telemetry(&mut self) {
        self.composer.attach_runtime_stats(
            self.vsync_hyst.is_active(),
            self.vsync_hyst.transitions(),
            self.input.stats(),
        );
    }

    /// Returns a fresh [`TelemetrySnapshot`] enriched with live VSync and input counters.
    pub fn telemetry_snapshot(&mut self) -> TelemetrySnapshot {
        self.sync_runtime_telemetry();
        self.composer.telemetry_snapshot()
    }

    /// Blocks via `ppoll` until input, coalesced async pipe data, hardware VSync, or `timeout_ns`
    /// fires, then drains pending input events into `out` and bound pipes via `data_hub`.
    pub fn wait_and_poll(&mut self, timeout_ns: Option<u64>, out: &mut Vec<InputEvent>) -> bool {
        self.input.fill_poll_fds(&mut self.poll_fds, self.event_fd);
        let vsync_fd = self.composer.surface().vsync_fd();
        if let Some(vfd) = vsync_fd {
            self.poll_fds.push(libc::pollfd {
                fd: vfd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let now_inst = Instant::now();
        let now = elapsed_ns(&self.clock);
        let vsync_on = self.vsync_hyst.update(now, false, pointer_held());
        self.composer.surface_mut().set_vsync_active(vsync_on);
        let mut timer_dl = timeout_ns.map(|d| now.saturating_add(d));
        timer_dl = min_deadline(
            timer_dl,
            dur_to_deadline_ns(now, self.input.next_deadline_offset(now_inst)),
        );
        timer_dl = min_deadline(
            timer_dl,
            dur_to_deadline_ns(now, self.data_hub.next_deadline_offset(now_inst)),
        );
        timer_dl = min_deadline(timer_dl, self.vsync_hyst.poll_deadline_ns());
        let wait_ns = self.pacer.poll_timeout_ns(now, timer_dl);
        let rc = wait_fds(&mut self.poll_fds, wait_ns);
        if rc > 0 {
            self.input.handle_poll_revents(&self.poll_fds);
            if let Some(p) = self.poll_fds.iter().find(|p| p.fd == self.event_fd)
                && p.revents & libc::POLLIN != 0
            {
                let mut v = 0u64;
                while unsafe { libc::read(self.event_fd, (&mut v as *mut u64).cast(), 8) } < 0
                    && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
                {
                }
            }
            if let Some(vfd) = vsync_fd
                && let Some(p) = self.poll_fds.iter().find(|p| p.fd == vfd)
                && p.revents & libc::POLLIN != 0
            {
                let (saw_edge, measured) = self.composer.surface_mut().poll_vsync_edge();
                if saw_edge {
                    self.pacer
                        .on_vsync_signal(elapsed_ns(&self.clock), measured);
                }
            }
        }
        let _ = self.data_hub.drain_all();
        self.sync_runtime_telemetry();
        self.composer.maybe_flush_stats();
        self.input.poll_events_into(out);
        !self.quit.load(Ordering::Relaxed)
    }

    pub fn present_rgba(
        &mut self,
        rgba: &[u8],
        byte_stride: usize,
        width: u32,
        height: u32,
        damage: Option<&[Rect]>,
    ) -> Result<FrameTelemetry, Error> {
        let cur = self.cursor_position();
        let tel = self
            .composer
            .present_rgba(rgba, byte_stride, width, height, damage, cur)?;
        if tel.presented {
            let on = self
                .vsync_hyst
                .update(elapsed_ns(&self.clock), true, pointer_held());
            self.composer.surface_mut().set_vsync_active(on);
        }
        Ok(tel)
    }

    pub fn present_bgra(
        &mut self,
        bgra: &[u8],
        byte_stride: usize,
        width: u32,
        height: u32,
        damage: Option<&[Rect]>,
    ) -> Result<FrameTelemetry, Error> {
        let cur = self.cursor_position();
        let tel = self
            .composer
            .present_bgra(bgra, byte_stride, width, height, damage, cur)?;
        if tel.presented {
            let on = self
                .vsync_hyst
                .update(elapsed_ns(&self.clock), true, pointer_held());
            self.composer.surface_mut().set_vsync_active(on);
        }
        Ok(tel)
    }
}

impl Drop for SolionRunner {
    fn drop(&mut self) {
        if self.event_fd != -1 {
            unsafe { libc::close(self.event_fd) };
        }
    }
}

#[cfg(feature = "slint")]
mod slint_platform {
    use std::cell::RefCell;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use std::sync::mpsc::{Receiver, Sender, channel};

    use i_slint_core::api::{EventLoopError, LogicalSize, PlatformError};
    use i_slint_core::platform::{Clipboard, EventLoopProxy, Platform, WindowAdapter, WindowEvent};
    use i_slint_core::renderer::RendererSealed;
    use i_slint_renderer_software::RenderingRotation;

    use super::*;
    use crate::input::pointer_held;
    use crate::pipeline::{
        AsyncResult, AsyncWorkerRx, FetcherClient, PipeReader, PipeWriter, async_request_channel,
        data_pipe,
    };
    use crate::window::SolionWindowAdapter;

    #[derive(Clone)]
    struct SolionProxy {
        waker: SolionWaker,
        coalescer: CoalescingWaker,
        tx: Sender<Box<dyn FnOnce() + Send>>,
    }

    impl EventLoopProxy for SolionProxy {
        fn quit_event_loop(&self) -> Result<(), EventLoopError> {
            self.waker
                .request_quit()
                .map_err(|_| EventLoopError::EventLoopTerminated)
        }
        fn invoke_from_event_loop(
            &self,
            f: Box<dyn FnOnce() + Send>,
        ) -> Result<(), EventLoopError> {
            self.tx
                .send(f)
                .map_err(|_| EventLoopError::EventLoopTerminated)?;
            self.coalescer.wake();
            Ok(())
        }
    }

    enum FontSrc {
        Mem(&'static [u8]),
        File(PathBuf),
    }
    type TelCb = Box<dyn FnMut(FrameTelemetry)>;

    macro_rules! setter {
        ($f:ident, $k:ident : $t:ty) => {
            pub fn $f(mut self, v: $t) -> Self {
                self.$k = v;
                self
            }
        };
        ($f:ident, $a:ident . $b:ident : $t:ty) => {
            pub fn $f(mut self, v: $t) -> Self {
                self.$a.$b = v;
                self
            }
        };
    }

    pub struct SolionPlatformBuilder {
        present_mode: PresentMode,
        backend: DisplayBackend,
        vsync_mode: VsyncMode,
        rotation: RenderingRotation,
        disp2_config: Disp2Config,
        input_config: InputConfig,
        show_cursor: bool,
        target_fps: u32,
        stats_path: Option<PathBuf>,
        design_size: Option<(f32, f32)>,
        fonts: Vec<FontSrc>,
        tel_cb: RefCell<Option<TelCb>>,
        log_every: Option<u64>,
    }

    impl Default for SolionPlatformBuilder {
        fn default() -> Self {
            Self::new()
        }
    }

    impl SolionPlatformBuilder {
        pub fn new() -> Self {
            let cursor = std::env::var("SOLION_SHOW_CURSOR")
                .or_else(|_| std::env::var("SLINT_SHOW_CURSOR"))
                .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
                .unwrap_or(true);
            let log_every = std::env::var("SOLION_LOG_EVERY")
                .or_else(|_| std::env::var("SLINT_DISP2_LOG_EVERY"))
                .ok()
                .and_then(|s| s.parse().ok())
                .filter(|&n| n > 0);
            Self {
                present_mode: PresentMode::from_env(),
                backend: DisplayBackend::from_env(),
                vsync_mode: VsyncMode::from_env(),
                rotation: Rotation::from_env().into(),
                disp2_config: Disp2Config::default(),
                input_config: InputConfig::default(),
                show_cursor: cursor,
                target_fps: 60,
                stats_path: None,
                design_size: None,
                fonts: Vec::new(),
                tel_cb: RefCell::new(None),
                log_every,
            }
        }
        setter!(with_present_mode, present_mode: PresentMode);
        setter!(with_display_backend, backend: DisplayBackend);
        setter!(with_vsync_mode, vsync_mode: VsyncMode);
        setter!(with_rotation, rotation: RenderingRotation);
        setter!(with_disp2_config, disp2_config: Disp2Config);
        setter!(with_disable_legacy_fb0, disp2_config.disable_legacy_fb0_layer: Option<(u32, u32)>);
        setter!(with_input_config, input_config: InputConfig);
        setter!(with_input_autodiscovery, input_config.autodiscovery: bool);
        setter!(with_touch_swap_xy, input_config.swap_xy: bool);
        setter!(with_input_whitelist, input_config.whitelist: Vec<String>);
        setter!(with_input_blacklist, input_config.blacklist: Vec<String>);
        setter!(with_touch_tap_debounce_ms, input_config.touch_tap_debounce_ms: u32);
        setter!(with_touch_bounce_px, input_config.touch_bounce_px: i32);
        setter!(with_touch_jitter_px, input_config.touch_jitter_px: i32);
        setter!(with_key_debounce_ms, input_config.key_debounce_ms: u32);
        setter!(with_hotplug_debounce_ms, input_config.hotplug_debounce_ms: u32);
        setter!(with_show_cursor, show_cursor: bool);
        setter!(with_target_fps, target_fps: u32);
        setter!(with_stats_path, stats_path: Option<PathBuf>);
        pub fn with_channel_layer(mut self, ch: u32, lyr: u32, z: u8) -> Self {
            (
                self.disp2_config.channel,
                self.disp2_config.layer_id,
                self.disp2_config.zorder,
            ) = (ch, lyr, z);
            self
        }
        pub fn with_design_size(mut self, w: f32, h: f32) -> Self {
            self.design_size = Some((w, h));
            self
        }
        pub fn with_font_bytes(mut self, d: &'static [u8]) -> Self {
            self.fonts.push(FontSrc::Mem(d));
            self
        }
        pub fn with_font_path(mut self, p: impl Into<PathBuf>) -> Self {
            self.fonts.push(FontSrc::File(p.into()));
            self
        }
        pub fn with_telemetry_callback(self, cb: impl FnMut(FrameTelemetry) + 'static) -> Self {
            *self.tel_cb.borrow_mut() = Some(Box::new(cb));
            self
        }
        pub fn build(self) -> Result<SolionPlatform, Error> {
            SolionPlatform::make(self, None)
        }
        pub fn build_headless(self, w: u32, h: u32) -> Result<SolionPlatform, Error> {
            SolionPlatform::make(self, Some((w, h)))
        }
    }

    pub struct SolionPlatform {
        b: SolionPlatformBuilder,
        headless: Option<(u32, u32)>,
        adapter: RefCell<Option<Rc<SolionWindowAdapter>>>,
        input: RefCell<Option<InputManager>>,
        clipboard: RefCell<[Option<String>; 2]>,
        event_fd: RawFd,
        quit: Arc<AtomicBool>,
        rx: Receiver<Box<dyn FnOnce() + Send>>,
        coalescer: CoalescingWaker,
        hub: RefCell<DataHub>,
        proxy: SolionProxy,
    }

    impl SolionPlatform {
        pub fn new() -> Result<Self, Error> {
            SolionPlatformBuilder::new().build()
        }
        pub fn adapter(&self) -> Option<Rc<SolionWindowAdapter>> {
            self.adapter.borrow().clone()
        }
        /// Returns the current Slint adapter telemetry snapshot enriched with live input counters.
        pub fn telemetry_snapshot(&self) -> Option<TelemetrySnapshot> {
            let a = self.adapter.borrow().clone()?;
            let mut snap = a.telemetry_snapshot();
            if let Some(inp) = self.input.borrow().as_ref() {
                snap.input = inp.stats();
            }
            Some(snap)
        }
        pub fn coalescing_waker(&self) -> CoalescingWaker {
            self.coalescer.clone()
        }
        pub fn create_pipe<T: Clone + Send + 'static>(
            &self,
            initial: T,
        ) -> (PipeWriter<T>, PipeReader<T>) {
            data_pipe(initial, Some(self.coalescer.clone()))
        }
        pub fn bind_pipe<T, F>(&self, reader: PipeReader<T>, on_update: F)
        where
            T: Send + 'static,
            F: FnMut(&T) + 'static,
        {
            self.hub.borrow_mut().bind_pipe(reader, on_update);
        }
        pub fn bind_pipe_debounced<T, F>(
            &self,
            reader: PipeReader<T>,
            min_interval: std::time::Duration,
            on_update: F,
        ) where
            T: Send + 'static,
            F: FnMut(&T) + 'static,
        {
            self.hub
                .borrow_mut()
                .bind_pipe_debounced(reader, min_interval, on_update);
        }
        pub fn create_async_channel<Req: Send + 'static, Resp: Clone + Send + 'static>(
            &self,
        ) -> (
            FetcherClient<Req>,
            AsyncWorkerRx<Req, Resp>,
            PipeReader<AsyncResult<Resp>>,
        ) {
            async_request_channel(Some(self.coalescer.clone()))
        }

        fn make(b: SolionPlatformBuilder, headless: Option<(u32, u32)>) -> Result<Self, Error> {
            let event_fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
            if event_fd == -1 {
                return Err(Error::Io(std::io::Error::last_os_error()));
            }
            let (tx, rx) = channel();
            let quit = Arc::new(AtomicBool::new(false));
            let coalescer = CoalescingWaker::from_raw_fd(event_fd);
            let proxy = SolionProxy {
                waker: SolionWaker::new(quit.clone(), event_fd),
                coalescer: coalescer.clone(),
                tx,
            };
            Ok(Self {
                b,
                headless,
                adapter: RefCell::new(None),
                input: RefCell::new(None),
                clipboard: RefCell::new([None, None]),
                event_fd,
                quit,
                rx,
                hub: RefCell::new(DataHub::new(coalescer.clone())),
                coalescer,
                proxy,
            })
        }

        fn step_render(
            &self,
            a: &SolionWindowAdapter,
            inp: &InputManager,
            cur: bool,
            clk: &Instant,
            pacer: &mut FramePacer,
        ) {
            if !pacer.should_render(elapsed_ns(clk)) {
                return;
            }
            a.needs_redraw.set(false);
            let tel = a
                .render_frame(cur.then(|| inp.pointer_position().into()))
                .map_err(|e| {
                    tracing::error!("Render error: {e}");
                    a.needs_redraw.set(true);
                    e
                })
                .ok();
            pacer.on_rendered(
                elapsed_ns(clk),
                a.needs_redraw.get() || a.window.has_active_animations(),
            );
            if let Some(t) = tel {
                if let Some(n) = self.b.log_every
                    && t.frame_index.is_multiple_of(n)
                {
                    tracing::info!(
                        "f={} {:?} ok={} r={:.2}ms p={:.2}ms v={:.2}ms d={}B dma_err={}",
                        t.frame_index,
                        t.mode,
                        t.presented,
                        t.render_ms(),
                        t.present_ms(),
                        t.vsync_wait_ms(),
                        t.dirty_bytes,
                        t.dma_sync_errors
                    );
                }
                if let Some(cb) = self.b.tel_cb.borrow_mut().as_mut() {
                    cb(t);
                }
            }
        }
    }

    impl Drop for SolionPlatform {
        fn drop(&mut self) {
            if self.event_fd != -1 {
                unsafe { libc::close(self.event_fd) };
            }
        }
    }

    impl Platform for SolionPlatform {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
            let mut disp_cfg = self.b.disp2_config.clone();
            disp_cfg.vsync_mode = self.b.vsync_mode;
            let surface: Box<dyn DisplaySurface> = match self.headless {
                Some((w, h)) => Box::new(
                    HeadlessDisplay::new(w, h).map_err(|e| PlatformError::Other(e.to_string()))?,
                ),
                None => open_display(self.b.backend, &disp_cfg)
                    .map_err(|e| PlatformError::Other(format!("display open failed: {e}")))?,
            };
            let (pw, ph) = (surface.width(), surface.height());
            let (w, h) = if matches!(
                self.b.rotation,
                RenderingRotation::Rotate90 | RenderingRotation::Rotate270
            ) {
                (ph, pw)
            } else {
                (pw, ph)
            };
            let env_sz = || {
                Some((
                    std::env::var("SLINT_DESIGN_WIDTH").ok()?.parse().ok()?,
                    std::env::var("SLINT_DESIGN_HEIGHT").ok()?.parse().ok()?,
                ))
            };
            let (dw, dh) = self
                .b
                .design_size
                .or_else(env_sz)
                .unwrap_or((w as f32, h as f32));
            let (dw, dh) = if dw.is_finite() && dh.is_finite() && dw > 0.0 && dh > 0.0 {
                (dw, dh)
            } else {
                (w as f32, h as f32)
            };
            let scale =
                if (dw - w as f32).abs() > f32::EPSILON || (dh - h as f32).abs() > f32::EPSILON {
                    (w as f32 / dw).min(h as f32 / dh).max(0.01)
                } else {
                    1.0
                };
            let mut inp_cfg = self.b.input_config.clone();
            inp_cfg.rotation_deg = Rotation::from(self.b.rotation).degrees();
            let mgr = if self.headless.is_some() {
                InputManager::empty(pw, ph, scale)
            } else {
                InputManager::new(pw, ph, scale, inp_cfg)
            };
            *self.input.borrow_mut() = Some(mgr);
            let a = SolionWindowAdapter::new(surface, self.b.present_mode)
                .map_err(PlatformError::from)?;
            if self.b.stats_path.is_some() {
                a.composer
                    .borrow_mut()
                    .set_stats_path(self.b.stats_path.clone());
            }
            a.renderer.set_rendering_rotation(self.b.rotation);
            for f in &self.b.fonts {
                let r = match f {
                    FontSrc::Mem(d) => a.renderer.register_font_from_memory(d),
                    FontSrc::File(p) => a.renderer.register_font_from_path(p),
                };
                if let Err(e) = r {
                    tracing::warn!("Font register failed: {e}");
                }
            }
            let env_font = std::env::var("SLINT_FONT_PATH")
                .ok()
                .filter(|p| !p.is_empty());
            if let Some(p) = env_font.as_deref() {
                if let Err(e) = a.renderer.register_font_from_path(Path::new(p)) {
                    tracing::warn!("SLINT_FONT_PATH ({p}): {e}");
                }
            } else if self.b.fonts.is_empty() && self.headless.is_none() {
                for p in discover_system_fonts() {
                    if let Err(e) = a.renderer.register_font_from_path(&p) {
                        tracing::warn!("System font ({}): {e}", p.display());
                    }
                }
            }
            a.window.dispatch_event(WindowEvent::Resized {
                size: LogicalSize::new(dw, dh),
            });
            a.window.dispatch_event(WindowEvent::ScaleFactorChanged {
                scale_factor: scale,
            });
            *self.adapter.borrow_mut() = Some(a.clone());
            Ok(a)
        }

        fn run_event_loop(&self) -> Result<(), PlatformError> {
            let a = self
                .adapter
                .borrow()
                .clone()
                .ok_or_else(|| PlatformError::Other("no adapter".into()))?;
            let mut inp_g = self.input.borrow_mut();
            let inp = inp_g
                .as_mut()
                .ok_or_else(|| PlatformError::Other("no input".into()))?;
            let (clk, mut pacer, mut vsync_hyst, mut cur_pos) = (
                Instant::now(),
                FramePacer::with_fps(self.b.target_fps),
                VsyncHysteresis::new(),
                None,
            );
            let (mut fds, mut evs) = (Vec::with_capacity(10), Vec::with_capacity(32));
            while !self.quit.load(Ordering::Relaxed) {
                self.coalescer.mark_drained();
                while let Ok(f) = self.rx.try_recv() {
                    f();
                }
                if self.hub.borrow_mut().drain_all() {
                    a.needs_redraw.set(true);
                }
                i_slint_core::platform::update_timers_and_animations();
                inp.poll_into(&mut evs);
                for ev in evs.drain(..) {
                    a.window.dispatch_event(ev);
                }
                let next_cur = (self.b.show_cursor && inp.has_pointer_device())
                    .then(|| inp.pointer_position());
                if next_cur != cur_pos {
                    cur_pos = next_cur;
                    a.needs_redraw.set(true);
                }
                let now_ns = elapsed_ns(&clk);
                let continuous = a.window.has_active_animations() || pointer_held();
                if pointer_held()
                    && (a.needs_redraw.get() || a.window.has_active_animations())
                    && let Some(pred) = inp.sample_predicted_touch_move(None)
                {
                    a.window.dispatch_event(pred.into_slint());
                }
                let vsync_on = vsync_hyst.update(now_ns, a.needs_redraw.get(), continuous);
                a.composer
                    .borrow_mut()
                    .surface_mut()
                    .set_vsync_active(vsync_on);
                pacer.mark_pending(a.needs_redraw.get() || a.window.has_active_animations());
                self.step_render(&a, inp, cur_pos.is_some(), &clk, &mut pacer);
                if self.quit.load(Ordering::Relaxed) {
                    break;
                }
                let now_inst = Instant::now();
                let now = elapsed_ns(&clk);
                let mut t_ns = i_slint_core::platform::duration_until_next_timer_update()
                    .map(|d| now.saturating_add(d.as_nanos().min(u64::MAX as u128) as u64));
                t_ns = min_deadline(
                    t_ns,
                    dur_to_deadline_ns(now, inp.next_deadline_offset(now_inst)),
                );
                t_ns = min_deadline(
                    t_ns,
                    dur_to_deadline_ns(now, self.hub.borrow().next_deadline_offset(now_inst)),
                );
                t_ns = min_deadline(t_ns, vsync_hyst.poll_deadline_ns());
                inp.fill_poll_fds(&mut fds, self.event_fd);
                let vsync_fd = a.composer.borrow().surface().vsync_fd();
                if let Some(vfd) = vsync_fd {
                    fds.push(libc::pollfd {
                        fd: vfd,
                        events: libc::POLLIN,
                        revents: 0,
                    });
                }
                let rc = wait_fds(&mut fds, pacer.poll_timeout_ns(now, t_ns));
                if rc > 0 {
                    inp.handle_poll_revents(&fds);
                    if let Some(p) = fds.iter().find(|p| p.fd == self.event_fd)
                        && p.revents & libc::POLLIN != 0
                    {
                        let mut v = 0u64;
                        while unsafe { libc::read(self.event_fd, (&mut v as *mut u64).cast(), 8) }
                            < 0
                            && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
                        {
                        }
                    }
                    if let Some(vfd) = vsync_fd
                        && let Some(p) = fds.iter().find(|p| p.fd == vfd)
                        && p.revents & libc::POLLIN != 0
                    {
                        let (saw_edge, measured) =
                            a.composer.borrow_mut().surface_mut().poll_vsync_edge();
                        if saw_edge {
                            pacer.on_vsync_signal(elapsed_ns(&clk), measured);
                        }
                    }
                }
                {
                    let mut comp = a.composer.borrow_mut();
                    comp.attach_runtime_stats(
                        vsync_hyst.is_active(),
                        vsync_hyst.transitions(),
                        inp.stats(),
                    );
                    comp.maybe_flush_stats();
                }
            }
            a.composer
                .borrow_mut()
                .surface_mut()
                .set_vsync_active(false);
            self.quit.store(false, Ordering::Relaxed);
            Ok(())
        }

        fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
            Some(Box::new(self.proxy.clone()))
        }

        fn set_clipboard_text(&self, text: &str, clipboard: Clipboard) {
            let idx = usize::from(clipboard == Clipboard::SelectionClipboard);
            self.clipboard.borrow_mut()[idx] = Some(text.to_string());
        }

        fn clipboard_text(&self, clipboard: Clipboard) -> Option<String> {
            let idx = usize::from(clipboard == Clipboard::SelectionClipboard);
            self.clipboard.borrow()[idx].clone()
        }
    }

    fn discover_system_fonts() -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut stack: Vec<(PathBuf, u8)> = [
            "/usr/share/fonts",
            "/usr/local/share/fonts",
            "/oem",
            "/userdata",
        ]
        .into_iter()
        .map(|p| (PathBuf::from(p), 0))
        .collect();
        while let Some((dir, depth)) = stack.pop() {
            if depth > 3 || found.len() >= 2 {
                break;
            }
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in rd.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push((path, depth + 1));
                } else if path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                    matches!(e.to_ascii_lowercase().as_str(), "ttf" | "ttc" | "otf")
                }) {
                    found.push(path);
                    if found.len() >= 2 {
                        break;
                    }
                }
            }
        }
        found
    }
}

#[cfg(feature = "slint")]
pub use slint_platform::{SolionPlatform, SolionPlatformBuilder};
