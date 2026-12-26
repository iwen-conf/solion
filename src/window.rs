//! Framework-agnostic double-buffered [`FrameComposer`], rolling P50/P95/Max telemetry,
//! atomic `/tmp/solion-stats.json` writer, PPM front-buffer capture, and optional Slint adapter.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::damage::{self, DamageRegion, Point, Rect, SavedCursorPatch};
use crate::disp2::DisplaySurface;
use crate::error::Error;
use crate::input::InputStats;
use crate::pixel::{Canvas2d, PixelArgb8888};

const RING_CAP: usize = 128;
const DEFAULT_STATS_PATH: &str = "/tmp/solion-stats.json";
const DEFAULT_STATS_INTERVAL_MS: u64 = 5000;
const DEFAULT_CAPTURE_TRIGGER: &str = "/tmp/solion-capture.req";

static TEL_SEQ: AtomicU64 = AtomicU64::new(0);
static TEL: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PresentMode {
    ShadowDirty,
    #[default]
    DirectDmaBuf,
}

impl PresentMode {
    pub fn from_env() -> Self {
        let s = std::env::var("SOLION_PRESENT_MODE")
            .or_else(|_| std::env::var("SLINT_DISP2_PRESENT_MODE"))
            .unwrap_or_default()
            .to_ascii_lowercase();
        if matches!(s.as_str(), "shadow" | "shadow_dirty") {
            Self::ShadowDirty
        } else {
            Self::DirectDmaBuf
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FrameTelemetry {
    pub frame_index: u64,
    pub mode: PresentMode,
    pub presented: bool,
    pub render_us: u64,
    pub present_us: u64,
    pub vsync_wait_us: u64,
    pub dma_sync_errors: u64,
    pub frame_interval_us: u64,
    pub dirty_rects: usize,
    pub dirty_bytes: usize,
}

impl FrameTelemetry {
    pub fn render_ms(&self) -> f32 {
        self.render_us as f32 / 1000.0
    }
    pub fn present_ms(&self) -> f32 {
        self.present_us as f32 / 1000.0
    }
    pub fn vsync_wait_ms(&self) -> f32 {
        self.vsync_wait_us as f32 / 1000.0
    }
    fn skip(frame_index: u64, mode: PresentMode, render_us: u64, dma_sync_errors: u64) -> Self {
        Self {
            frame_index,
            mode,
            render_us,
            dma_sync_errors,
            ..Default::default()
        }
    }
    fn done(i: u64, mode: PresentMode, r_us: u64, p_us: u64, dr: usize, db: usize) -> Self {
        Self {
            frame_index: i,
            mode,
            presented: true,
            render_us: r_us,
            present_us: p_us,
            dirty_rects: dr,
            dirty_bytes: db,
            ..Default::default()
        }
    }
    fn with_hw_stats(mut self, vsync_wait_us: u64, dma_sync_errors: u64) -> Self {
        self.vsync_wait_us = vsync_wait_us;
        self.dma_sync_errors = dma_sync_errors;
        self
    }
}

/// Summary percentiles computed from a rolling 128-frame window.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LatencyStats {
    pub min_us: u64,
    pub p50_us: u64,
    pub p95_us: u64,
    pub max_us: u64,
}

/// Overall health grade derived from rolling telemetry, slow-frame ratio, and DMA sync errors.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum HealthGrade {
    #[default]
    Healthy,
    Degraded,
    Critical,
}

impl HealthGrade {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::Degraded => "degraded",
            Self::Critical => "critical",
        }
    }
}

/// Field-diagnostics snapshot serialized atomically to `/tmp/solion-stats.json`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TelemetrySnapshot {
    pub version: &'static str,
    pub health: HealthGrade,
    pub backend: &'static str,
    pub mode: PresentMode,
    pub width: u32,
    pub height: u32,
    pub uptime_ms: u64,
    pub total_frames: u64,
    pub presented_frames: u64,
    pub skipped_frames: u64,
    pub skip_ratio_permille: u32,
    pub slow_frames_over_16ms: u64,
    pub flips: u64,
    pub dma_sync_errors: u64,
    pub vsync_waits: u64,
    pub vsync_active: bool,
    pub vsync_transitions: u64,
    pub panel_milli_hz: u32,
    pub delivered_fps_milli: u32,
    pub dirty_bytes_total: u64,
    pub avg_dirty_bytes: u64,
    pub samples: usize,
    pub render: LatencyStats,
    pub present: LatencyStats,
    pub vsync_wait: LatencyStats,
    pub frame_jitter: LatencyStats,
    pub input: InputStats,
    pub simd_tier: &'static str,
    pub worker_threads: usize,
    pub parallel_jobs: u64,
    pub g2d_available: bool,
    pub g2d_ops: u64,
    pub g2d_fallbacks: u64,
    pub log_seq: u64,
}

impl TelemetrySnapshot {
    /// Serializes this snapshot to compact JSON with zero external JSON crate dependency.
    pub fn to_json(&self) -> String {
        let mode = match self.mode {
            PresentMode::DirectDmaBuf => "direct",
            PresentMode::ShadowDirty => "shadow",
        };
        format!(
            concat!(
                "{{\"version\":\"{}\",\"health\":\"{}\",\"backend\":\"{}\",\"mode\":\"{}\",",
                "\"width\":{},\"height\":{},\"uptime_ms\":{},",
                "\"total_frames\":{},\"presented_frames\":{},\"skipped_frames\":{},",
                "\"skip_ratio_permille\":{},\"slow_frames_over_16ms\":{},",
                "\"flips\":{},\"dma_sync_errors\":{},\"vsync_waits\":{},",
                "\"vsync_active\":{},\"vsync_transitions\":{},",
                "\"panel_hz\":{:.2},\"delivered_fps\":{:.2},",
                "\"dirty_bytes_total\":{},\"avg_dirty_bytes\":{},\"samples\":{},",
                "\"render_us\":{{\"min\":{},\"p50\":{},\"p95\":{},\"max\":{}}},",
                "\"present_us\":{{\"min\":{},\"p50\":{},\"p95\":{},\"max\":{}}},",
                "\"vsync_wait_us\":{{\"min\":{},\"p50\":{},\"p95\":{},\"max\":{}}},",
                "\"jitter_us\":{{\"min\":{},\"p50\":{},\"p95\":{},\"max\":{}}},",
                "\"input\":{{\"devices\":{},\"raw_events\":{},\"emitted_events\":{},",
                "\"touch_bounces\":{},\"touch_jitter\":{},\"key_bounces\":{},",
                "\"predicted_moves\":{},\"hotplug_rescans\":{}}},",
                "\"simd_tier\":\"{}\",\"worker_threads\":{},\"parallel_jobs\":{},",
                "\"g2d_available\":{},\"g2d_ops\":{},\"g2d_fallbacks\":{},\"log_seq\":{}}}\n"
            ),
            self.version,
            self.health.as_str(),
            self.backend,
            mode,
            self.width,
            self.height,
            self.uptime_ms,
            self.total_frames,
            self.presented_frames,
            self.skipped_frames,
            self.skip_ratio_permille,
            self.slow_frames_over_16ms,
            self.flips,
            self.dma_sync_errors,
            self.vsync_waits,
            self.vsync_active,
            self.vsync_transitions,
            self.panel_milli_hz as f64 / 1000.0,
            self.delivered_fps_milli as f64 / 1000.0,
            self.dirty_bytes_total,
            self.avg_dirty_bytes,
            self.samples,
            self.render.min_us,
            self.render.p50_us,
            self.render.p95_us,
            self.render.max_us,
            self.present.min_us,
            self.present.p50_us,
            self.present.p95_us,
            self.present.max_us,
            self.vsync_wait.min_us,
            self.vsync_wait.p50_us,
            self.vsync_wait.p95_us,
            self.vsync_wait.max_us,
            self.frame_jitter.min_us,
            self.frame_jitter.p50_us,
            self.frame_jitter.p95_us,
            self.frame_jitter.max_us,
            self.input.open_devices,
            self.input.raw_events,
            self.input.emitted_events,
            self.input.touch_bounces_suppressed,
            self.input.touch_jitter_filtered,
            self.input.switch_bounces_suppressed,
            self.input.predicted_touch_frames,
            self.input.hotplug_rescans,
            self.simd_tier,
            self.worker_threads,
            self.parallel_jobs,
            self.g2d_available,
            self.g2d_ops,
            self.g2d_fallbacks,
            self.log_seq,
        )
    }
}

struct LatencyRing {
    render: [u64; RING_CAP],
    present: [u64; RING_CAP],
    vsync: [u64; RING_CAP],
    jitter: [u64; RING_CAP],
    head: usize,
    len: usize,
    jitter_head: usize,
    jitter_len: usize,
}

impl LatencyRing {
    const fn new() -> Self {
        Self {
            render: [0; RING_CAP],
            present: [0; RING_CAP],
            vsync: [0; RING_CAP],
            jitter: [0; RING_CAP],
            head: 0,
            len: 0,
            jitter_head: 0,
            jitter_len: 0,
        }
    }

    fn push(&mut self, r: u64, p: u64, v: u64) {
        self.render[self.head] = r;
        self.present[self.head] = p;
        self.vsync[self.head] = v;
        self.head = (self.head + 1) % RING_CAP;
        if self.len < RING_CAP {
            self.len += 1;
        }
    }

    fn push_jitter(&mut self, j_us: u64) {
        self.jitter[self.jitter_head] = j_us;
        self.jitter_head = (self.jitter_head + 1) % RING_CAP;
        if self.jitter_len < RING_CAP {
            self.jitter_len += 1;
        }
    }

    fn stats(buf: &[u64; RING_CAP], len: usize) -> LatencyStats {
        if len == 0 {
            return LatencyStats::default();
        }
        let mut tmp = [0u64; RING_CAP];
        tmp[..len].copy_from_slice(&buf[..len]);
        let s = &mut tmp[..len];
        s.sort_unstable();
        let p95_idx = ((len - 1) * 95) / 100;
        LatencyStats {
            min_us: s[0],
            p50_us: s[len / 2],
            p95_us: s[p95_idx],
            max_us: s[len - 1],
        }
    }
}

fn elapsed_us(t: Instant) -> u64 {
    t.elapsed().as_micros().min(u64::MAX as u128) as u64
}

pub fn last_telemetry() -> Option<FrameTelemetry> {
    for _ in 0..8 {
        let s = TEL_SEQ.load(Ordering::Acquire);
        if s == 0 || !s.is_multiple_of(2) {
            continue;
        }
        let v = [0, 1, 2, 3, 4, 5].map(|i| TEL[i].load(Ordering::Relaxed));
        std::sync::atomic::fence(Ordering::Acquire);
        if TEL_SEQ.load(Ordering::Relaxed) == s {
            let mode = if v[2] & (1 << 62) != 0 {
                PresentMode::DirectDmaBuf
            } else {
                PresentMode::ShadowDirty
            };
            return Some(FrameTelemetry {
                frame_index: v[0],
                mode,
                presented: v[2] & (1 << 63) != 0,
                render_us: v[1] >> 32,
                present_us: v[1] & 0xffff_ffff,
                vsync_wait_us: v[4],
                dma_sync_errors: v[5],
                frame_interval_us: v[2] & 0xffff_ffff,
                dirty_rects: (v[3] >> 32) as usize,
                dirty_bytes: (v[3] & 0xffff_ffff) as usize,
            });
        }
    }
    None
}

pub(crate) fn record_telemetry(t: FrameTelemetry) {
    let s = TEL_SEQ.load(Ordering::Relaxed).wrapping_add(1) | 1;
    let m = u32::MAX as u64;
    TEL_SEQ.store(s, Ordering::Release);
    TEL[0].store(t.frame_index, Ordering::Relaxed);
    TEL[1].store(
        (t.render_us.min(m) << 32) | t.present_us.min(m),
        Ordering::Relaxed,
    );
    let fl =
        (u64::from(t.presented) << 63) | (u64::from(t.mode == PresentMode::DirectDmaBuf) << 62);
    TEL[2].store(fl | t.frame_interval_us.min(m), Ordering::Relaxed);
    TEL[3].store(
        ((t.dirty_rects as u64).min(m) << 32) | (t.dirty_bytes as u64).min(m),
        Ordering::Relaxed,
    );
    TEL[4].store(t.vsync_wait_us, Ordering::Relaxed);
    TEL[5].store(t.dma_sync_errors, Ordering::Relaxed);
    TEL_SEQ.store(s.wrapping_add(1), Ordering::Release);
}

fn default_stats_path(backend_name: &str) -> Option<PathBuf> {
    if let Ok(v) = std::env::var("SOLION_STATS_PATH") {
        let t = v.trim();
        if t.is_empty() || t == "0" || t.eq_ignore_ascii_case("off") {
            return None;
        }
        return Some(PathBuf::from(t));
    }
    if backend_name == "headless" {
        None
    } else {
        Some(PathBuf::from(DEFAULT_STATS_PATH))
    }
}

fn default_log_path(backend_name: &str) -> Option<PathBuf> {
    if let Ok(v) = std::env::var("SOLION_LOG_PATH") {
        let t = v.trim();
        if t.is_empty() || t == "0" || t.eq_ignore_ascii_case("off") {
            return None;
        }
        return Some(PathBuf::from(t));
    }
    if backend_name == "headless" {
        None
    } else {
        Some(PathBuf::from("/tmp/solion-events.jsonl"))
    }
}

fn default_stats_interval() -> Duration {
    let ms = std::env::var("SOLION_STATS_INTERVAL_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&n| n >= 250)
        .unwrap_or(DEFAULT_STATS_INTERVAL_MS);
    Duration::from_millis(ms)
}

fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(bytes)?;
    drop(f);
    std::fs::rename(&tmp, path)
}

fn validate_external_frame(
    bytes_len: usize,
    byte_stride: usize,
    width: u32,
    height: u32,
    dst_w: u32,
    dst_h: u32,
    damage: Option<&[Rect]>,
) -> Result<DamageRegion, Error> {
    if width == 0 || height == 0 {
        return Err(Error::Other("frame dimensions must be non-zero".into()));
    }
    let min_stride = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| Error::Other("frame stride overflow".into()))?;
    if byte_stride < min_stride {
        return Err(Error::Other("byte_stride smaller than width * 4".into()));
    }
    let needed = (height as usize - 1)
        .checked_mul(byte_stride)
        .and_then(|v| v.checked_add(min_stride))
        .ok_or_else(|| Error::Other("frame buffer length overflow".into()))?;
    if bytes_len < needed {
        return Err(Error::Other("frame buffer too small".into()));
    }
    let (cw, ch) = (width.min(dst_w), height.min(dst_h));
    let mut reg = DamageRegion::EMPTY;
    match damage {
        None | Some([]) => return Ok(DamageRegion::full(cw, ch)),
        Some(rects) => {
            for r in rects {
                if let Some(clipped) =
                    Rect::clip_to_canvas(r.x as i32, r.y as i32, r.width, r.height, cw, ch)
                {
                    reg.add(clipped);
                }
            }
        }
    }
    Ok(reg)
}

/// Framework-agnostic double-buffered compositor supporting zero-copy `DirectDmaBuf` delta sync,
/// `ShadowDirty` prefix/suffix trimmed uploads, rolling P50/P95/Max telemetry, and front capture.
pub struct FrameComposer {
    surface: Box<dyn DisplaySurface>,
    present_mode: PresentMode,
    render_buf: Vec<PixelArgb8888>,
    page_damage: [DamageRegion; 2],
    page_cursor: [Option<Rect>; 2],
    direct_unsynced: DamageRegion,
    cursor_patches: [Option<SavedCursorPatch>; 2],
    last_cursor: Option<Point>,
    last_at: Option<Instant>,
    init: bool,
    frames: u64,
    presented_frames: u64,
    skipped_frames: u64,
    slow_frames_over_16ms: u64,
    vsync_waits: u64,
    vsync_active: bool,
    vsync_transitions: u64,
    input_stats: InputStats,
    dirty_bytes_total: u64,
    ring: LatencyRing,
    created_at: Instant,
    stats_path: Option<PathBuf>,
    log_path: Option<PathBuf>,
    capture_trigger_path: Option<PathBuf>,
    stats_interval: Duration,
    last_stats_flush: Instant,
    last_slow_log_at: Option<Instant>,
    last_flushed_frame: u64,
    last_flushed_presented: u64,
    last_flushed_log_seq: u64,
}

impl FrameComposer {
    pub fn new(surface: Box<dyn DisplaySurface>, present_mode: PresentMode) -> Self {
        let (w, h) = (surface.width(), surface.height());
        let stats_path = default_stats_path(surface.backend_name());
        let log_path = default_log_path(surface.backend_name());
        let capture_trigger_path = {
            let v = std::env::var("SOLION_CAPTURE_TRIGGER")
                .unwrap_or_else(|_| DEFAULT_CAPTURE_TRIGGER.to_string());
            let t = v.trim();
            (!t.is_empty() && t != "0").then(|| PathBuf::from(t))
        };
        let now = Instant::now();
        Self {
            surface,
            present_mode,
            render_buf: Vec::new(),
            page_damage: [DamageRegion::full(w, h); 2],
            page_cursor: [None; 2],
            direct_unsynced: DamageRegion::EMPTY,
            cursor_patches: [None, None],
            last_cursor: None,
            last_at: None,
            init: false,
            frames: 0,
            presented_frames: 0,
            skipped_frames: 0,
            slow_frames_over_16ms: 0,
            vsync_waits: 0,
            vsync_active: false,
            vsync_transitions: 0,
            input_stats: InputStats::default(),
            dirty_bytes_total: 0,
            ring: LatencyRing::new(),
            created_at: now,
            stats_path,
            log_path,
            capture_trigger_path,
            stats_interval: default_stats_interval(),
            last_stats_flush: now,
            last_slow_log_at: None,
            last_flushed_frame: 0,
            last_flushed_presented: 0,
            last_flushed_log_seq: 0,
        }
    }

    /// Attaches live VSync hysteresis and `evdev` anti-bounce counters for telemetry snapshots.
    pub fn attach_runtime_stats(
        &mut self,
        vsync_active: bool,
        vsync_transitions: u64,
        input: InputStats,
    ) {
        self.vsync_active = vsync_active;
        self.vsync_transitions = vsync_transitions;
        self.input_stats = input;
    }

    pub fn set_stats_path(&mut self, path: Option<PathBuf>) {
        self.stats_path = path;
    }
    pub fn width(&self) -> u32 {
        self.surface.width()
    }
    pub fn height(&self) -> u32 {
        self.surface.height()
    }
    pub fn stride_pixels(&self) -> usize {
        self.surface.stride_pixels()
    }
    pub fn backend_name(&self) -> &'static str {
        self.surface.backend_name()
    }
    pub fn present_mode(&self) -> PresentMode {
        self.present_mode
    }
    pub fn front_pixels(&self) -> Option<Vec<u32>> {
        self.surface.front_pixels()
    }
    pub fn flip_count(&self) -> u64 {
        self.surface.flip_count()
    }
    pub fn surface(&self) -> &dyn DisplaySurface {
        self.surface.as_ref()
    }
    pub fn surface_mut(&mut self) -> &mut dyn DisplaySurface {
        self.surface.as_mut()
    }

    /// Computes a rolling P50/P95/Max diagnostics snapshot over the last 128 presented frames.
    pub fn telemetry_snapshot(&self) -> TelemetrySnapshot {
        let elapsed_ms = self.last_stats_flush.elapsed().as_millis().max(1) as u64;
        let dp = self
            .presented_frames
            .saturating_sub(self.last_flushed_presented);
        let delivered_fps_milli = (dp.saturating_mul(1_000_000) / elapsed_ms).min(u32::MAX as u64);
        let flips = self.surface.flip_count();
        let dma_sync_errors = self.surface.dma_sync_errors();
        let render = LatencyRing::stats(&self.ring.render, self.ring.len);
        let present = LatencyRing::stats(&self.ring.present, self.ring.len);
        let vsync_wait = LatencyRing::stats(&self.ring.vsync, self.ring.len);
        let frame_jitter = LatencyRing::stats(&self.ring.jitter, self.ring.jitter_len);
        let skip_ratio_permille = self
            .skipped_frames
            .saturating_mul(1000)
            .checked_div(self.frames)
            .unwrap_or(0) as u32;
        let avg_dirty_bytes = self
            .dirty_bytes_total
            .checked_div(self.presented_frames)
            .unwrap_or(0);
        let health = if dma_sync_errors > 0 && self.presented_frames > 0 && flips == 0 {
            HealthGrade::Critical
        } else if dma_sync_errors > 0
            || (self.presented_frames >= 10
                && self.slow_frames_over_16ms.saturating_mul(20) > self.presented_frames)
            || (self.ring.jitter_len >= 10 && frame_jitter.p95_us > 8_000)
        {
            HealthGrade::Degraded
        } else {
            HealthGrade::Healthy
        };
        TelemetrySnapshot {
            version: env!("CARGO_PKG_VERSION"),
            health,
            backend: self.surface.backend_name(),
            mode: self.present_mode,
            width: self.surface.width(),
            height: self.surface.height(),
            uptime_ms: self.created_at.elapsed().as_millis().min(u64::MAX as u128) as u64,
            total_frames: self.frames,
            presented_frames: self.presented_frames,
            skipped_frames: self.skipped_frames,
            skip_ratio_permille,
            slow_frames_over_16ms: self.slow_frames_over_16ms,
            flips,
            dma_sync_errors,
            vsync_waits: self.vsync_waits,
            vsync_active: self.vsync_active,
            vsync_transitions: self.vsync_transitions,
            panel_milli_hz: self.surface.panel_milli_hz(),
            delivered_fps_milli: delivered_fps_milli as u32,
            dirty_bytes_total: self.dirty_bytes_total,
            avg_dirty_bytes,
            samples: self.ring.len,
            render,
            present,
            vsync_wait,
            frame_jitter,
            input: self.input_stats,
            simd_tier: crate::diagnostics::detected_simd_tier(),
            worker_threads: crate::parallel::worker_count(),
            parallel_jobs: crate::parallel::parallel_job_count(),
            g2d_available: self.surface.g2d_stats().0,
            g2d_ops: self.surface.g2d_stats().1,
            g2d_fallbacks: self.surface.g2d_stats().2,
            log_seq: crate::flight_log::log_sequence(),
        }
    }

    /// Atomically writes the current [`TelemetrySnapshot`] JSON to `path`.
    pub fn write_stats_json(&self, path: &Path) -> Result<(), Error> {
        let json = self.telemetry_snapshot().to_json();
        atomic_write_bytes(path, json.as_bytes())?;
        Ok(())
    }

    /// Captures the live active front buffer (after `DMA_SYNC_READ` on Disp2) as a binary PPM (`P6`).
    pub fn capture_front_ppm(&self, path: &Path) -> Result<(), Error> {
        let px = self
            .surface
            .front_pixels()
            .ok_or_else(|| Error::Other("front buffer readback unsupported".into()))?;
        let (w, h) = (
            self.surface.width() as usize,
            self.surface.height() as usize,
        );
        let header = format!("P6\n{w} {h}\n255\n");
        let mut out = Vec::with_capacity(header.len() + w * h * 3);
        out.extend_from_slice(header.as_bytes());
        for &argb in px.iter().take(w * h) {
            out.push((argb >> 16) as u8);
            out.push((argb >> 8) as u8);
            out.push(argb as u8);
        }
        atomic_write_bytes(path, &out)?;
        Ok(())
    }

    /// Periodically flushes `/tmp/solion-stats.json` (only if new frames ran) and services an
    /// optional `/tmp/solion-capture.req` front-buffer capture request.
    pub fn maybe_flush_stats(&mut self) {
        if self.last_stats_flush.elapsed() < self.stats_interval {
            return;
        }
        if let Some(ref path) = self.stats_path
            && self.frames > self.last_flushed_frame
            && self.write_stats_json(path).is_ok()
        {
            self.last_flushed_frame = self.frames;
            self.last_flushed_presented = self.presented_frames;
        }
        if let Some(ref lpath) = self.log_path {
            let cur_seq = crate::flight_log::log_sequence();
            if cur_seq > self.last_flushed_log_seq
                && crate::flight_log::flush_logs_jsonl_bounded(
                    lpath,
                    crate::flight_log::DEFAULT_LOG_MAX_BYTES,
                )
                .is_ok()
            {
                self.last_flushed_log_seq = cur_seq;
            }
        }
        if let Some(ref trigger) = self.capture_trigger_path
            && trigger.exists()
        {
            if let Ok(target) = std::fs::read_to_string(trigger) {
                let dest = target.trim();
                let out_path = if dest.is_empty() {
                    PathBuf::from("/tmp/solion-front.ppm")
                } else {
                    PathBuf::from(dest)
                };
                if let Err(e) = self.capture_front_ppm(&out_path) {
                    tracing::warn!("front capture failed ({}): {e}", out_path.display());
                }
            }
            let _ = std::fs::remove_file(trigger);
        }
        self.last_stats_flush = Instant::now();
    }

    fn next_interval(&mut self) -> u64 {
        let now = Instant::now();
        self.last_at.replace(now).map_or(0, |p| {
            now.duration_since(p).as_micros().min(u64::MAX as u128) as u64
        })
    }

    fn next_frame(&mut self) -> u64 {
        self.frames = self.frames.saturating_add(1);
        self.frames
    }

    fn observe(&mut self, t: FrameTelemetry) {
        if t.presented {
            self.presented_frames = self.presented_frames.saturating_add(1);
            self.dirty_bytes_total = self.dirty_bytes_total.saturating_add(t.dirty_bytes as u64);
            if t.render_us.saturating_add(t.present_us) > 16_667 {
                self.slow_frames_over_16ms = self.slow_frames_over_16ms.saturating_add(1);
                let now = Instant::now();
                let should_log = self
                    .last_slow_log_at
                    .is_none_or(|prev| now.duration_since(prev) >= Duration::from_secs(1));
                if should_log {
                    self.last_slow_log_at = Some(now);
                    crate::flight_log::record_log(
                        crate::flight_log::LogLevel::Warn,
                        "frame",
                        format!(
                            "slow frame #{} render={}us present={}us vsync={}us dirty={}B",
                            t.frame_index,
                            t.render_us,
                            t.present_us,
                            t.vsync_wait_us,
                            t.dirty_bytes
                        ),
                    );
                }
            }
            if t.vsync_wait_us > 0 {
                self.vsync_waits = self.vsync_waits.saturating_add(1);
            }
            self.ring.push(t.render_us, t.present_us, t.vsync_wait_us);
            if t.frame_interval_us > 0 && t.frame_interval_us < 100_000 {
                let pmhz = self.surface.panel_milli_hz();
                let ideal_us = if pmhz > 0 {
                    1_000_000_000 / u64::from(pmhz)
                } else {
                    16_667
                };
                self.ring
                    .push_jitter(t.frame_interval_us.abs_diff(ideal_us));
            }
        } else {
            self.skipped_frames = self.skipped_frames.saturating_add(1);
        }
        record_telemetry(t);
        // Defer telemetry disk writes mid-motion to avoid I/O frame spikes; still flush at 3x interval.
        let in_motion = t.frame_interval_us > 0 && t.frame_interval_us < 80_000;
        if !in_motion || self.last_stats_flush.elapsed() >= self.stats_interval.saturating_mul(3) {
            self.maybe_flush_stats();
        }
    }

    /// Renders a frame via a user callback returning `(damage_region, reported_dirty_count, reported_bytes)`.
    pub fn render_with<F>(&mut self, cur: Option<Point>, draw: F) -> Result<FrameTelemetry, Error>
    where
        F: FnOnce(&mut [PixelArgb8888], usize, u32, u32) -> (DamageRegion, usize, usize),
    {
        let iv = self.next_interval();
        let mut t = match self.present_mode {
            PresentMode::ShadowDirty => self.render_shadow_with(cur, draw)?,
            PresentMode::DirectDmaBuf => self.render_direct_with(cur, draw)?,
        };
        t.frame_interval_us = iv;
        self.observe(t);
        Ok(t)
    }

    /// Renders a frame using the built-in SWAR/AVX2 [`Canvas2d`] immediate 2D rasterizer.
    pub fn render_canvas<F>(&mut self, cur: Option<Point>, draw: F) -> Result<FrameTelemetry, Error>
    where
        F: FnOnce(&mut Canvas2d<'_>) -> DamageRegion,
    {
        self.render_with(cur, |pixels, stride, w, h| {
            let mut cv = Canvas2d::new(pixels, stride, w as i32, h as i32);
            let reg = draw(&mut cv);
            let cnt = reg.rect_count();
            let bytes = reg
                .as_slice()
                .iter()
                .fold(0usize, |acc, r| acc.saturating_add(r.area() as usize * 4));
            (reg, cnt, bytes)
        })
    }

    /// Diff-presents an external RGBA (`[R, G, B, A]`, Mygo `*image.RGBA`) buffer.
    pub fn present_rgba(
        &mut self,
        rgba: &[u8],
        byte_stride: usize,
        width: u32,
        height: u32,
        damage: Option<&[Rect]>,
        cur: Option<Point>,
    ) -> Result<FrameTelemetry, Error> {
        self.present_packed(rgba, byte_stride, width, height, damage, cur, true)
    }

    /// Diff-presents an external premultiplied BGRA (`[B, G, R, A]`, Mygo `DamageSurface`) buffer.
    pub fn present_bgra(
        &mut self,
        bgra: &[u8],
        byte_stride: usize,
        width: u32,
        height: u32,
        damage: Option<&[Rect]>,
        cur: Option<Point>,
    ) -> Result<FrameTelemetry, Error> {
        self.present_packed(bgra, byte_stride, width, height, damage, cur, false)
    }

    #[allow(clippy::too_many_arguments)]
    fn present_packed(
        &mut self,
        src: &[u8],
        byte_stride: usize,
        width: u32,
        height: u32,
        damage: Option<&[Rect]>,
        cur: Option<Point>,
        is_rgba: bool,
    ) -> Result<FrameTelemetry, Error> {
        let (w, h) = (self.surface.width(), self.surface.height());
        let is_init = self.init;
        let req = validate_external_frame(src.len(), byte_stride, width, height, w, h, damage)?;
        self.render_with(cur, |dst, stride, dw, dh| {
            let region = if !is_init {
                DamageRegion::full(width.min(dw), height.min(dh))
            } else {
                req
            };
            let (actual, bytes) = if is_rgba {
                region.diff_copy_rgba_bytes(src, byte_stride, dst, stride)
            } else {
                region.diff_copy_bgra_bytes(src, byte_stride, dst, stride)
            };
            let cnt = actual.rect_count();
            (actual, cnt, bytes)
        })
    }

    fn render_shadow_with<F>(
        &mut self,
        cur: Option<Point>,
        draw: F,
    ) -> Result<FrameTelemetry, Error>
    where
        F: FnOnce(&mut [PixelArgb8888], usize, u32, u32) -> (DamageRegion, usize, usize),
    {
        let (w, h, stride) = (
            self.surface.width(),
            self.surface.height(),
            self.surface.stride_pixels(),
        );
        let px = (w as usize)
            .checked_mul(h as usize)
            .ok_or_else(|| Error::Other("size overflow".into()))?;
        let full = !self.init || self.render_buf.len() != px;
        let t_r = Instant::now();
        if self.render_buf.len() != px {
            let need = px.saturating_sub(self.render_buf.len());
            self.render_buf
                .try_reserve_exact(need)
                .map_err(|_| Error::Other("OOM".into()))?;
            self.render_buf.resize(px, PixelArgb8888::default());
        }
        let (dirty_reg, _, _) = draw(&mut self.render_buf, w as usize, w, h);
        let scene = if full {
            DamageRegion::full(w, h)
        } else {
            dirty_reg
        };
        let r_us = elapsed_us(t_r);
        if full {
            self.page_damage = [DamageRegion::full(w, h); 2];
            self.page_cursor = [None; 2];
        } else {
            for p in &mut self.page_damage {
                for &r in scene.as_slice() {
                    p.add(r);
                }
            }
        }
        let (pg, crect) = (
            self.surface.back_index() & 1,
            damage::cursor_rect(cur, w, h),
        );
        let cur_chg = self.page_cursor[pg] != crect || self.last_cursor != cur;
        let fi = self.next_frame();
        if !full && scene.is_empty() && !cur_chg {
            self.init = true;
            return Ok(FrameTelemetry::skip(
                fi,
                PresentMode::ShadowDirty,
                r_us,
                self.surface.dma_sync_errors(),
            ));
        }
        if cur_chg {
            if let Some(o) = self.page_cursor[pg] {
                self.page_damage[pg].add(o);
            }
            if let Some(n) = crect {
                self.page_damage[pg].add(n);
            }
            self.page_cursor[pg] = crect;
        }
        let t_p = Instant::now();
        let bytes = {
            let back = self.surface.begin_back_write()?;
            let b = self.page_damage[pg].diff_copy_to_surface(&self.render_buf, w, back, stride);
            if !full && !cur_chg && b == 0 {
                self.page_damage[pg].clear();
                self.surface.abort_back_write();
                return Ok(FrameTelemetry::skip(
                    fi,
                    PresentMode::ShadowDirty,
                    r_us,
                    self.surface.dma_sync_errors(),
                ));
            }
            if let Some(pos) = cur {
                let _ = damage::save_patch_and_draw(back, stride, w, h, pos);
            }
            b
        };
        let v_us = self.surface.last_vsync_wait_us();
        self.surface.end_back_write_and_flip()?;
        let dr = self.page_damage[pg].rect_count();
        self.page_damage[pg].clear();
        self.last_cursor = cur;
        self.init = true;
        Ok(FrameTelemetry::done(
            fi,
            PresentMode::ShadowDirty,
            r_us,
            elapsed_us(t_p),
            dr,
            bytes,
        )
        .with_hw_stats(v_us, self.surface.dma_sync_errors()))
    }

    fn render_direct_with<F>(
        &mut self,
        cur: Option<Point>,
        draw: F,
    ) -> Result<FrameTelemetry, Error>
    where
        F: FnOnce(&mut [PixelArgb8888], usize, u32, u32) -> (DamageRegion, usize, usize),
    {
        let (w, h, stride) = (
            self.surface.width(),
            self.surface.height(),
            self.surface.stride_pixels(),
        );
        let (full, pg, fi) = (!self.init, self.surface.back_index() & 1, self.next_frame());
        let t_r = Instant::now();
        let mut old_patch = self.cursor_patches[pg].take();
        let had = old_patch.is_some();
        if full {
            self.cursor_patches = [None, None];
            old_patch = None;
        }
        let unsynced = if full {
            DamageRegion::EMPTY
        } else {
            self.direct_unsynced
        };
        if !unsynced.is_empty() {
            let _ = self.surface.begin_back_write()?;
            let front_p = self.cursor_patches[pg ^ 1].clone();
            if let Err(e) = self.surface.sync_from_front(&unsynced, front_p.as_ref()) {
                self.surface.abort_back_write();
                return Err(e.into());
            }
            self.direct_unsynced = DamageRegion::EMPTY;
        }
        let (scene, dr, db) = {
            let back = self.surface.begin_back_write()?;
            if let Some(ref p) = old_patch {
                damage::restore_patch(back, stride, p);
            }
            let (reg, c, b) = draw(back, stride, w, h);
            if full {
                (DamageRegion::full(w, h), 1, (w as usize) * (h as usize) * 4)
            } else {
                (reg, c, b)
            }
        };
        let v_us = self.surface.last_vsync_wait_us();
        let r_us = elapsed_us(t_r);
        let cur_chg = self.last_cursor != cur || (had && cur.is_none());
        if !full && dr == 0 && !cur_chg {
            self.surface.abort_back_write();
            return Ok(FrameTelemetry::skip(
                fi,
                PresentMode::DirectDmaBuf,
                r_us,
                self.surface.dma_sync_errors(),
            ));
        }
        let t_p = Instant::now();
        if let Some(pos) = cur {
            let back = self.surface.begin_back_write()?;
            self.cursor_patches[pg] = damage::save_patch_and_draw(back, stride, w, h, pos);
        }
        self.surface.end_back_write_and_flip()?;
        self.direct_unsynced = scene;
        self.last_cursor = cur;
        self.init = true;
        Ok(
            FrameTelemetry::done(fi, PresentMode::DirectDmaBuf, r_us, elapsed_us(t_p), dr, db)
                .with_hw_stats(v_us, self.surface.dma_sync_errors()),
        )
    }
}

#[cfg(feature = "slint")]
mod slint_adapter {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use i_slint_core::api::{PhysicalPosition, PhysicalSize, Window};
    use i_slint_core::platform::WindowAdapter;
    use i_slint_core::renderer::{Renderer, RendererSealed};
    use i_slint_renderer_software::{PhysicalRegion, RepaintBufferType, SoftwareRenderer};

    use super::*;
    use crate::pixel::SolionPixelBuffer;

    fn collect_dirty(dirty: &PhysicalRegion, w: u32, h: u32) -> (DamageRegion, usize, usize) {
        let (mut reg, mut cnt, mut px) = (DamageRegion::EMPTY, 0usize, 0usize);
        for (p, s) in dirty.iter() {
            if let Some(r) = Rect::clip_to_canvas(p.x, p.y, s.width, s.height, w, h) {
                reg.add(r);
                cnt += 1;
                px = px.saturating_add(r.width as usize * r.height as usize);
            }
        }
        (reg, cnt, px * 4)
    }

    pub struct SolionWindowAdapter {
        pub window: Rc<Window>,
        pub renderer: SoftwareRenderer,
        pub composer: RefCell<FrameComposer>,
        pub present_mode: PresentMode,
        pub needs_redraw: Cell<bool>,
    }

    impl SolionWindowAdapter {
        pub fn new(
            surface: Box<dyn DisplaySurface>,
            present_mode: PresentMode,
        ) -> Result<Rc<Self>, Error> {
            let a = Rc::<Self>::new_cyclic(|wk| Self {
                window: Rc::new(Window::new(wk.clone())),
                renderer: SoftwareRenderer::new_with_repaint_buffer_type(
                    RepaintBufferType::ReusedBuffer,
                ),
                composer: RefCell::new(FrameComposer::new(surface, present_mode)),
                present_mode,
                needs_redraw: Cell::new(true),
            });
            a.renderer
                .set_window_adapter(&(a.clone() as Rc<dyn WindowAdapter>));
            Ok(a)
        }

        pub fn render_frame(&self, cur: Option<PhysicalPosition>) -> Result<FrameTelemetry, Error> {
            let renderer = &self.renderer;
            self.composer
                .borrow_mut()
                .render_with(cur.map(Point::from), |pixels, stride, w, h| {
                    let mut tgt = SolionPixelBuffer {
                        pixels,
                        stride,
                        width: w as i32,
                        height: h as i32,
                    };
                    let dirty = renderer.render_into_buffer(&mut tgt);
                    collect_dirty(&dirty, w, h)
                })
        }

        pub fn telemetry_snapshot(&self) -> TelemetrySnapshot {
            self.composer.borrow().telemetry_snapshot()
        }
        pub fn front_pixels(&self) -> Option<Vec<u32>> {
            self.composer.borrow().front_pixels()
        }
        pub fn flip_count(&self) -> u64 {
            self.composer.borrow().flip_count()
        }
    }

    impl WindowAdapter for SolionWindowAdapter {
        fn window(&self) -> &Window {
            &self.window
        }
        fn renderer(&self) -> &dyn Renderer {
            &self.renderer
        }
        fn request_redraw(&self) {
            self.needs_redraw.set(true);
        }
        fn size(&self) -> PhysicalSize {
            let c = self.composer.borrow();
            PhysicalSize::new(c.width(), c.height())
        }
    }
}

#[cfg(feature = "slint")]
pub use slint_adapter::SolionWindowAdapter;
