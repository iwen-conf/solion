//! Allwinner Sunxi Disp2 (`/dev/disp`) + ION (`/dev/ion`) / Linux 5.6+ `dma-heap` display backend.
//!
//! Zero `/dev/fb0` when `/dev/disp` is present; 8-byte aligned `disp_layer_config2`;
//! `DISP_SHADOW_PROTECT` atomic commits; demand-gated `DISP_VSYNC_EVENT_EN` + netlink VSync lock;
//! bidirectional `DMA_SYNC_RW` / `DMA_SYNC_READ` coherency with balanced 1:1 access bracketing
//! and non-fatal runtime error telemetry; live ION front-buffer readback; `EINTR` safe.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use memmap2::{MmapMut, MmapOptions};

use crate::damage::{self, DamageRegion, Rect, SavedCursorPatch};
use crate::flight_log::{LogLevel, record_log};
use crate::g2d::G2dEngine;
use crate::linux_backends::{DrmDumbDisplay, LinuxFbFallbackDisplay};
use crate::pixel::PixelArgb8888;

const DISP_GET_W: u32 = 0x07;
const DISP_GET_H: u32 = 0x08;
const DISP_VSYNC_EVENT_EN: u32 = 0x0b;
const DISP_SHADOW_PROTECT: u32 = 0x0d;
const DISP_SET_CFG2: u32 = 0x49;
const DISP_BT601_F: u32 = 0x104;
const ION_ALLOC: u32 = 0xc018_4900;
const ION_HEAP_QUERY: u32 = 0xc018_4908;
const DMA_HEAP_ALLOC: u32 = 0xc018_4800;
const DMA_SYNC: u32 = 0x4008_6200;

const DMA_SYNC_READ: u64 = 1;
const DMA_SYNC_RW: u64 = 3;
const DMA_SYNC_START: u64 = 0;
const DMA_SYNC_END: u64 = 4;

const NETLINK_KOBJECT_UEVENT: libc::c_int = 15;
const WARN_INTERVAL: Duration = Duration::from_secs(10);

/// Display backend selection (`SOLION_BACKEND` / `SLINT_DISP2_BACKEND=auto|disp2|drm|fbdev|headless`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DisplayBackend {
    /// Auto ladder: `Disp2` (T113) -> `DRM/KMS` (Linux 5.x) -> `fbdev` (unless `SOLION_BACKEND_NO_FB0=1`).
    #[default]
    Auto,
    Disp2,
    Drm,
    LinuxFb,
    Headless,
}

impl DisplayBackend {
    pub fn from_env() -> Self {
        let s = std::env::var("SOLION_BACKEND")
            .or_else(|_| std::env::var("SLINT_DISP2_BACKEND"))
            .unwrap_or_default()
            .to_ascii_lowercase();
        match s.as_str() {
            "disp2" | "sunxi" => Self::Disp2,
            "drm" | "kms" => Self::Drm,
            "fbdev" | "fb0" | "linuxfb" => Self::LinuxFb,
            "headless" | "memory" => Self::Headless,
            _ => Self::Auto,
        }
    }
}

/// Hardware VSync strategy (`SOLION_VSYNC=auto|on|off`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum VsyncMode {
    /// Demand-gated: enabled only during active motion/animation; disabled when idle (`0%` vsync CPU).
    #[default]
    Auto,
    /// Keep VSync enabled whenever supported by the display driver.
    On,
    /// Disable hardware VSync waiting (shadow-register protection still applies on Disp2).
    Off,
}

impl VsyncMode {
    pub fn from_env() -> Self {
        let s = std::env::var("SOLION_VSYNC")
            .unwrap_or_default()
            .to_ascii_lowercase();
        match s.as_str() {
            "on" | "1" | "true" | "always" => Self::On,
            "off" | "0" | "false" | "never" => Self::Off,
            _ => Self::Auto,
        }
    }
}

#[repr(C)]
#[derive(Default)]
struct IonAlloc {
    len: u64,
    heap_id_mask: u32,
    flags: u32,
    fd: u32,
    unused: u32,
}

#[repr(C)]
#[derive(Default)]
struct IonHeapQuery {
    cnt: u32,
    r0: u32,
    heaps: u64,
    r1: u32,
    r2: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct IonHeapData {
    name: [u8; 32],
    heap_type: u32,
    heap_id: u32,
    reserved: [u32; 3],
}

#[repr(C)]
#[derive(Default)]
struct DmaHeapAlloc {
    len: u64,
    fd: u32,
    fd_flags: u32,
    heap_flags: u64,
}

#[repr(C)]
struct DmaBufSync {
    flags: u64,
}

#[repr(C, align(8))]
struct AlignedLayerCfg([u32; 62]);

#[derive(Debug, Clone)]
pub struct Disp2Config {
    pub ion_path: PathBuf,
    pub disp_path: PathBuf,
    pub screen_id: u32,
    pub channel: u32,
    pub layer_id: u32,
    pub zorder: u8,
    pub vsync_mode: VsyncMode,
    pub disable_legacy_fb0_layer: Option<(u32, u32)>,
    pub size_override: Option<(u32, u32)>,
    pub render_size: Option<(u32, u32)>,
}

fn env_u32(name: &str) -> Option<u32> {
    std::env::var(name).ok()?.parse().ok()
}

fn env_size(name: &str) -> Option<(u32, u32)> {
    let s = std::env::var(name).ok()?;
    let (w, h) = s.split_once('x').or_else(|| s.split_once('X'))?;
    let (w, h) = (w.trim().parse().ok()?, h.trim().parse().ok()?);
    (w > 0 && h > 0).then_some((w, h))
}

impl Default for Disp2Config {
    fn default() -> Self {
        Self {
            ion_path: "/dev/ion".into(),
            disp_path: "/dev/disp".into(),
            screen_id: env_u32("SOLION_SCREEN")
                .or_else(|| env_u32("SLINT_DISP2_SCREEN"))
                .unwrap_or(0),
            channel: env_u32("SOLION_CHANNEL")
                .or_else(|| env_u32("SLINT_DISP2_CHANNEL"))
                .unwrap_or(1),
            layer_id: env_u32("SOLION_LAYER")
                .or_else(|| env_u32("SLINT_DISP2_LAYER"))
                .unwrap_or(1),
            zorder: env_u32("SOLION_ZORDER")
                .or_else(|| env_u32("SLINT_DISP2_ZORDER"))
                .unwrap_or(20)
                .min(255) as u8,
            vsync_mode: VsyncMode::from_env(),
            disable_legacy_fb0_layer: Some((1, 0)),
            size_override: env_size("SOLION_SIZE").or_else(|| env_size("SLINT_DISP2_SIZE")),
            render_size: env_size("SOLION_RENDER_SIZE"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Disp2Info {
    pub width: u32,
    pub height: u32,
    pub screen_id: u32,
    pub channel: u32,
    pub layer_id: u32,
    pub zorder: u8,
    pub heap_name: String,
    pub heap_id: u32,
    pub dmabuf_fds: [RawFd; 2],
}

pub trait DisplaySurface {
    fn backend_name(&self) -> &'static str {
        "display"
    }
    fn width(&self) -> u32;
    fn height(&self) -> u32;
    fn stride_pixels(&self) -> usize;
    fn stride_bytes(&self) -> usize {
        self.stride_pixels() * 4
    }
    fn back_index(&self) -> usize;
    fn begin_back_write(&mut self) -> io::Result<&mut [PixelArgb8888]>;
    fn end_back_write_and_flip(&mut self) -> io::Result<()>;
    fn abort_back_write(&mut self);
    fn mirror_back_to_other(&mut self) -> io::Result<()>;
    fn sync_from_front(
        &mut self,
        region: &DamageRegion,
        front_patch: Option<&SavedCursorPatch>,
    ) -> io::Result<usize>;
    fn flip_count(&self) -> u64;
    fn disp2_info(&self) -> Option<&Disp2Info> {
        None
    }
    fn front_pixels(&self) -> Option<Vec<u32>> {
        None
    }
    fn vsync_fd(&self) -> Option<RawFd> {
        None
    }
    fn set_vsync_active(&mut self, _active: bool) {}
    fn handle_vsync_readable(&mut self) -> Option<u64> {
        None
    }
    fn poll_vsync_edge(&mut self) -> (bool, Option<u64>) {
        let p = self.handle_vsync_readable();
        (true, p)
    }
    fn dma_sync_errors(&self) -> u64 {
        0
    }
    fn last_vsync_wait_us(&self) -> u64 {
        0
    }
    fn panel_milli_hz(&self) -> u32 {
        0
    }
    fn g2d_stats(&self) -> (bool, u64, u64) {
        (false, 0, 0)
    }
}

pub(crate) unsafe fn ioctl_retry<T>(fd: RawFd, req: u32, arg: *mut T) -> libc::c_int {
    loop {
        let rc = unsafe { libc::ioctl(fd, req as _, arg) };
        if rc >= 0 || io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return rc;
        }
    }
}

pub(crate) fn open_rw(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC)
        .open(path)
}

fn err_in(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

/// Opens a display surface according to `backend`, never touching `/dev/fb0` on T113 Disp2 boards.
pub fn open_display(
    backend: DisplayBackend,
    cfg: &Disp2Config,
) -> io::Result<Box<dyn DisplaySurface>> {
    match backend {
        DisplayBackend::Disp2 => Ok(Box::new(Disp2Display::open_with_config(cfg.clone())?)),
        DisplayBackend::Drm => Ok(Box::new(DrmDumbDisplay::open_auto()?)),
        DisplayBackend::LinuxFb => Ok(Box::new(LinuxFbFallbackDisplay::open_auto()?)),
        DisplayBackend::Headless => {
            let (w, h) = env_size("SOLION_HEADLESS")
                .or_else(|| env_size("SLINT_HEADLESS"))
                .or(cfg.size_override)
                .unwrap_or((1024, 600));
            Ok(Box::new(HeadlessDisplay::new(w, h)?))
        }
        DisplayBackend::Auto => {
            if cfg.disp_path.exists() {
                return Ok(Box::new(Disp2Display::open_with_config(cfg.clone())?));
            }
            if let Ok(drm) = DrmDumbDisplay::open_auto() {
                return Ok(Box::new(drm));
            }
            let no_fb0 = std::env::var("SOLION_BACKEND_NO_FB0")
                .or_else(|_| std::env::var("SLINT_BACKEND_NO_FB0"))
                .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
            if !no_fb0 && let Ok(fb) = LinuxFbFallbackDisplay::open_auto() {
                return Ok(Box::new(fb));
            }
            if let Some((w, h)) = env_size("SOLION_HEADLESS").or_else(|| env_size("SLINT_HEADLESS"))
            {
                return Ok(Box::new(HeadlessDisplay::new(w, h)?));
            }
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no display backend (/dev/disp, /dev/dri/card*, /dev/fb0)",
            ))
        }
    }
}

/// Parses an Allwinner `kobject_uevent` payload like `VSYNC0=123456789012\0` for `screen_id`.
pub fn parse_sunxi_vsync_uevent(buf: &[u8], screen_id: u32) -> Option<u64> {
    let mut prefix = [0u8; 20];
    let head = format!("VSYNC{screen_id}=");
    let hbytes = head.as_bytes();
    if hbytes.len() > prefix.len() {
        return None;
    }
    prefix[..hbytes.len()].copy_from_slice(hbytes);
    let pat = &prefix[..hbytes.len()];
    for part in buf.split(|&b| b == 0 || b == b'\n') {
        if let Some(rest) = part.strip_prefix(pat)
            && let Ok(s) = core::str::from_utf8(rest)
            && let Ok(ts) = s.trim().parse::<u64>()
        {
            return Some(ts);
        }
    }
    None
}

fn normalize_vsync_delta_ns(delta: u64) -> Option<u64> {
    if (4_000_000..=30_000_000).contains(&delta) {
        Some(delta)
    } else if (4_000..=30_000).contains(&delta) {
        Some(delta.saturating_mul(1_000))
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
fn open_uevent_socket() -> Option<OwnedFd> {
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_DGRAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            NETLINK_KOBJECT_UEVENT,
        )
    };
    if fd < 0 {
        return None;
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
    addr.nl_pid = 0; // Let kernel assign unique port ID (safe if multiple processes listen).
    addr.nl_groups = 1;
    let rc = unsafe {
        libc::bind(
            owned.as_raw_fd(),
            (&addr as *const libc::sockaddr_nl).cast(),
            size_of::<libc::sockaddr_nl>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        return None;
    }
    Some(owned)
}

#[cfg(not(target_os = "linux"))]
fn open_uevent_socket() -> Option<OwnedFd> {
    None
}

struct VsyncListener {
    fd: Option<OwnedFd>,
    screen_id: u32,
    last_ts: Option<u64>,
    period_ns: u64,
    milli_hz: u32,
    consecutive_timeouts: u8,
    enabled: bool,
    supported: bool,
}

impl VsyncListener {
    fn open(screen_id: u32) -> Self {
        let fd = open_uevent_socket();
        let supported = fd.is_some();
        Self {
            fd,
            screen_id,
            last_ts: None,
            period_ns: 0,
            milli_hz: 0,
            consecutive_timeouts: 0,
            enabled: false,
            supported,
        }
    }

    fn set_enabled(&mut self, disp_fd: RawFd, want: bool) {
        if !self.supported || self.enabled == want {
            return;
        }
        let mut args = [
            self.screen_id as libc::c_ulong,
            u64::from(want) as libc::c_ulong,
            0,
            0,
        ];
        let rc = unsafe { ioctl_retry(disp_fd, DISP_VSYNC_EVENT_EN, args.as_mut_ptr()) };
        if rc < 0 {
            let errno = io::Error::last_os_error().raw_os_error();
            if matches!(errno, Some(libc::ENOTTY | libc::EINVAL | libc::ENOSYS)) {
                self.supported = false;
                tracing::info!("Disp2 DISP_VSYNC_EVENT_EN unsupported; using shadow protect only");
            }
            return;
        }
        self.enabled = want;
        if !want {
            self.last_ts = None;
            self.consecutive_timeouts = 0;
        }
    }

    /// Drains pending netlink uevents. Returns `(saw_matching_vsync_edge, smoothed_period_ns)`.
    /// Unrelated USB/battery/network uevents are safely discarded with `saw_edge = false`.
    fn drain_readable(&mut self) -> (bool, Option<u64>) {
        let Some(ref owned) = self.fd else {
            return (false, None);
        };
        let fd = owned.as_raw_fd();
        let mut buf = [0u8; 2048];
        let mut saw_edge = false;
        let mut updated = None;
        loop {
            let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
            if n <= 0 {
                break;
            }
            if let Some(ts) = parse_sunxi_vsync_uevent(&buf[..n as usize], self.screen_id) {
                saw_edge = true;
                if let Some(prev) = self.last_ts
                    && let Some(delta) = ts.checked_sub(prev)
                    && let Some(p_ns) = normalize_vsync_delta_ns(delta)
                {
                    let smoothed = if self.period_ns == 0 {
                        p_ns
                    } else {
                        (self.period_ns * 3 + p_ns) / 4
                    };
                    self.period_ns = smoothed;
                    self.milli_hz = (1_000_000_000_000u64 / smoothed).min(u32::MAX as u64) as u32;
                    updated = Some(smoothed);
                }
                self.last_ts = Some(ts);
            }
        }
        (saw_edge, updated)
    }

    /// Waits up to `max_wait` for a genuine `VSYNC<screen_id>` uevent, skipping unrelated packets.
    fn wait_next_edge(&mut self, max_wait: Duration) -> (bool, u64) {
        let Some(raw_fd) = self.fd.as_ref().map(|f| f.as_raw_fd()) else {
            return (false, 0);
        };
        let t0 = Instant::now();
        let deadline = t0 + max_wait.min(Duration::from_millis(18));
        loop {
            let now = Instant::now();
            if now >= deadline {
                return (false, t0.elapsed().as_micros().min(u64::MAX as u128) as u64);
            }
            let rem_ms = deadline
                .saturating_duration_since(now)
                .as_millis()
                .clamp(1, 18) as i32;
            let mut pfd = libc::pollfd {
                fd: raw_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, rem_ms) };
            if rc > 0 && (pfd.revents & libc::POLLIN != 0) {
                let (saw, _) = self.drain_readable();
                if saw {
                    return (true, t0.elapsed().as_micros().min(u64::MAX as u128) as u64);
                }
                continue;
            }
            if rc < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return (false, t0.elapsed().as_micros().min(u64::MAX as u128) as u64);
        }
    }
}

struct IonBuffer {
    fd: OwnedFd,
    mmap: MmapMut,
    len: usize,
    sync_supported: AtomicBool,
    sync_errors: AtomicU64,
    last_warn_ms: AtomicU64,
    epoch: Instant,
}

impl IonBuffer {
    fn map_dmabuf(fd: OwnedFd, len: usize, bytes: usize) -> io::Result<Self> {
        let mmap = unsafe { MmapOptions::new().len(bytes).map_mut(&fd) }?;
        let aligned = (mmap.as_ptr() as usize).is_multiple_of(align_of::<PixelArgb8888>());
        if !aligned || mmap.len() < bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "DMA-BUF align/size",
            ));
        }
        #[cfg(target_os = "linux")]
        unsafe {
            let _ = libc::posix_madvise(
                mmap.as_ptr() as *mut libc::c_void,
                bytes,
                libc::POSIX_MADV_WILLNEED,
            );
        }
        Ok(Self {
            fd,
            mmap,
            len,
            sync_supported: AtomicBool::new(true),
            sync_errors: AtomicU64::new(0),
            last_warn_ms: AtomicU64::new(0),
            epoch: Instant::now(),
        })
    }

    fn alloc_ion(ion_fd: RawFd, len: usize, heap_id: u32) -> io::Result<Self> {
        let bytes = len
            .checked_mul(4)
            .ok_or_else(|| err_in("ION size overflow"))?;
        let mut req = IonAlloc {
            len: bytes as u64,
            heap_id_mask: 1 << heap_id,
            flags: 1,
            ..Default::default()
        };
        if unsafe { ioctl_retry(ion_fd, ION_ALLOC, &mut req) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Self::map_dmabuf(unsafe { OwnedFd::from_raw_fd(req.fd as RawFd) }, len, bytes)
    }

    fn alloc_dma_heap(len: usize) -> io::Result<(Self, u32, String)> {
        let bytes = len
            .checked_mul(4)
            .ok_or_else(|| err_in("dma-heap overflow"))?;
        let pref = std::env::var("SOLION_ION_HEAP")
            .or_else(|_| std::env::var("SLINT_ION_HEAP"))
            .unwrap_or_default()
            .to_ascii_lowercase();
        let names: &[&str] = match pref.as_str() {
            "cma" | "dma" => &["linux,cma", "cma", "system", "reserved"],
            _ => &["system", "linux,cma", "cma", "reserved", "system-uncached"],
        };
        let mut last = io::Error::new(io::ErrorKind::NotFound, "no /dev/dma_heap node");
        for name in names {
            let path = format!("/dev/dma_heap/{name}");
            let Ok(file) = open_rw(Path::new(&path)) else {
                continue;
            };
            let mut req = DmaHeapAlloc {
                len: bytes as u64,
                fd: 0,
                fd_flags: (libc::O_RDWR | libc::O_CLOEXEC) as u32,
                heap_flags: 0,
            };
            if unsafe { ioctl_retry(file.as_raw_fd(), DMA_HEAP_ALLOC, &mut req) } >= 0 {
                let buf =
                    Self::map_dmabuf(unsafe { OwnedFd::from_raw_fd(req.fd as RawFd) }, len, bytes)?;
                return Ok((buf, 0, format!("dma_heap:{name}")));
            }
            last = io::Error::last_os_error();
        }
        Err(last)
    }

    fn px(&mut self) -> &mut [PixelArgb8888] {
        unsafe { std::slice::from_raw_parts_mut(self.mmap.as_mut_ptr().cast(), self.len) }
    }

    fn px_ref(&self) -> &[PixelArgb8888] {
        unsafe { std::slice::from_raw_parts(self.mmap.as_ptr().cast(), self.len) }
    }

    fn sync_checked(&self, start: bool, dir_flags: u64, startup: bool) -> io::Result<()> {
        if !self.sync_supported.load(Ordering::Relaxed) {
            return Ok(());
        }
        let phase = if start { DMA_SYNC_START } else { DMA_SYNC_END };
        let mut s = DmaBufSync {
            flags: dir_flags | phase,
        };
        if unsafe { ioctl_retry(self.fd.as_raw_fd(), DMA_SYNC, &mut s) } >= 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if startup
            && matches!(
                err.raw_os_error(),
                Some(libc::ENOTTY | libc::EINVAL | libc::ENOSYS)
            )
        {
            self.sync_supported.store(false, Ordering::Relaxed);
            tracing::warn!("DMA_BUF_IOCTL_SYNC unsupported on this kernel ({err}); skipping sync");
            return Ok(());
        }
        if startup {
            return Err(err);
        }
        let count = self.sync_errors.fetch_add(1, Ordering::Relaxed) + 1;
        let now_ms = self.epoch.elapsed().as_millis().min(u64::MAX as u128) as u64;
        let prev = self.last_warn_ms.load(Ordering::Relaxed);
        if count == 1 || now_ms.saturating_sub(prev) >= WARN_INTERVAL.as_millis() as u64 {
            self.last_warn_ms.store(now_ms, Ordering::Relaxed);
            record_log(
                LogLevel::Warn,
                "dma",
                format!("DMA_BUF_IOCTL_SYNC failed (total={count}): {err}"),
            );
        }
        Ok(())
    }

    fn sync_errors(&self) -> u64 {
        self.sync_errors.load(Ordering::Relaxed)
    }
}

struct ShadowProtectGuard {
    disp_fd: RawFd,
    screen_id: u32,
    active: bool,
}

impl ShadowProtectGuard {
    fn lock(disp_fd: RawFd, screen_id: u32) -> Self {
        let mut args = [screen_id as libc::c_ulong, 1, 0, 0];
        let active = unsafe { ioctl_retry(disp_fd, DISP_SHADOW_PROTECT, args.as_mut_ptr()) } >= 0;
        Self {
            disp_fd,
            screen_id,
            active,
        }
    }
}

impl Drop for ShadowProtectGuard {
    fn drop(&mut self) {
        if self.active {
            let mut args = [self.screen_id as libc::c_ulong, 0, 0, 0];
            let _ = unsafe { ioctl_retry(self.disp_fd, DISP_SHADOW_PROTECT, args.as_mut_ptr()) };
        }
    }
}

pub struct Disp2Display {
    _alloc_dev: Option<File>,
    disp: File,
    bufs: [IonBuffer; 2],
    back: usize,
    back_cpu_active: bool,
    info: Disp2Info,
    panel_w: u32,
    panel_h: u32,
    g2d: Option<G2dEngine>,
    flips: u64,
    vsync_mode: VsyncMode,
    vsync: VsyncListener,
    pending_latch: bool,
    last_flip_at: Option<Instant>,
    last_vsync_wait_us: u64,
}

impl Disp2Display {
    pub fn open() -> io::Result<Self> {
        Self::open_with_config(Disp2Config::default())
    }

    pub fn open_with_config(c: Disp2Config) -> io::Result<Self> {
        let disp = open_rw(&c.disp_path)?;
        let (panel_w, panel_h) = match c.size_override {
            Some((w, h)) if w > 0 && h > 0 => (w, h),
            Some(_) => return Err(err_in("size_override must be > 0")),
            None => query_size(disp.as_raw_fd(), c.screen_id)?,
        };
        let (w, h) = match c.render_size {
            Some((rw, rh)) if rw > 0 && rh > 0 => (rw.min(panel_w), rh.min(panel_h)),
            _ => (panel_w, panel_h),
        };
        let n = (w as usize)
            .checked_mul(h as usize)
            .ok_or_else(|| err_in("size overflow"))?;
        let (_alloc_dev, mut bufs, heap_id, heap_name) = if let Ok(ion) = open_rw(&c.ion_path) {
            let candidates = ion_heap_candidates(ion.as_raw_fd());
            let mut allocated = None;
            for (hid, hname) in candidates {
                if let (Ok(b0), Ok(b1)) = (
                    IonBuffer::alloc_ion(ion.as_raw_fd(), n, hid),
                    IonBuffer::alloc_ion(ion.as_raw_fd(), n, hid),
                ) {
                    allocated = Some(([b0, b1], hid, hname));
                    break;
                }
            }
            match allocated {
                Some((pair, hid, hname)) => (Some(ion), pair, hid, hname),
                None => {
                    let (b0, hid, hname) = IonBuffer::alloc_dma_heap(n)?;
                    let (b1, _, _) = IonBuffer::alloc_dma_heap(n)?;
                    (None, [b0, b1], hid, hname)
                }
            }
        } else {
            let (b0, hid, hname) = IonBuffer::alloc_dma_heap(n)?;
            let (b1, _, _) = IonBuffer::alloc_dma_heap(n)?;
            (None, [b0, b1], hid, hname)
        };
        for b in &mut bufs {
            b.sync_checked(true, DMA_SYNC_RW, true)?;
            b.px().fill(PixelArgb8888(0xff00_0000));
            b.sync_checked(false, DMA_SYNC_RW, true)?;
        }
        if let Some((ch, lyr)) = c.disable_legacy_fb0_layer {
            let _guard = ShadowProtectGuard::lock(disp.as_raw_fd(), c.screen_id);
            let _ = set_cfg(disp.as_raw_fd(), c.screen_id, ch, lyr, None);
        }
        let mut vsync = VsyncListener::open(c.screen_id);
        if c.vsync_mode == VsyncMode::On {
            vsync.set_enabled(disp.as_raw_fd(), true);
        }
        let g2d = G2dEngine::probe_from_env();
        let info = Disp2Info {
            width: w,
            height: h,
            screen_id: c.screen_id,
            channel: c.channel,
            layer_id: c.layer_id,
            zorder: c.zorder,
            heap_name: heap_name.clone(),
            heap_id,
            dmabuf_fds: [bufs[0].fd.as_raw_fd(), bufs[1].fd.as_raw_fd()],
        };
        record_log(
            LogLevel::Info,
            "disp2",
            format!(
                "opened render={w}x{h} panel={panel_w}x{panel_h} heap={heap_name} ch={} lyr={} z={} g2d={}",
                c.channel,
                c.layer_id,
                c.zorder,
                g2d.as_ref().is_some_and(|g| g.is_available()),
            ),
        );
        Ok(Self {
            _alloc_dev,
            disp,
            bufs,
            back: 0,
            back_cpu_active: false,
            info,
            panel_w,
            panel_h,
            g2d,
            flips: 0,
            vsync_mode: c.vsync_mode,
            vsync,
            pending_latch: false,
            last_flip_at: None,
            last_vsync_wait_us: 0,
        })
    }

    pub fn info(&self) -> &Disp2Info {
        &self.info
    }
}

impl DisplaySurface for Disp2Display {
    fn backend_name(&self) -> &'static str {
        "disp2"
    }
    fn width(&self) -> u32 {
        self.info.width
    }
    fn height(&self) -> u32 {
        self.info.height
    }
    fn stride_pixels(&self) -> usize {
        self.info.width as usize
    }
    fn back_index(&self) -> usize {
        self.back
    }
    fn flip_count(&self) -> u64 {
        self.flips
    }
    fn disp2_info(&self) -> Option<&Disp2Info> {
        Some(&self.info)
    }
    fn vsync_fd(&self) -> Option<RawFd> {
        self.vsync
            .enabled
            .then(|| self.vsync.fd.as_ref().map(|f| f.as_raw_fd()))
            .flatten()
    }
    fn set_vsync_active(&mut self, active: bool) {
        let want = match self.vsync_mode {
            VsyncMode::Off => false,
            VsyncMode::On => true,
            VsyncMode::Auto => active,
        };
        self.vsync.set_enabled(self.disp.as_raw_fd(), want);
    }
    fn handle_vsync_readable(&mut self) -> Option<u64> {
        self.poll_vsync_edge().1
    }
    fn poll_vsync_edge(&mut self) -> (bool, Option<u64>) {
        let (saw, period) = self.vsync.drain_readable();
        if saw {
            self.pending_latch = false;
            self.vsync.consecutive_timeouts = 0;
        }
        (saw, period)
    }
    fn dma_sync_errors(&self) -> u64 {
        self.bufs[0].sync_errors() + self.bufs[1].sync_errors()
    }
    fn last_vsync_wait_us(&self) -> u64 {
        self.last_vsync_wait_us
    }
    fn panel_milli_hz(&self) -> u32 {
        self.vsync.milli_hz
    }
    fn g2d_stats(&self) -> (bool, u64, u64) {
        match self.g2d {
            Some(ref g) => {
                let st = g.stats();
                (
                    st.available,
                    st.blits.saturating_add(st.fills),
                    st.fallbacks,
                )
            }
            None => (false, 0, 0),
        }
    }

    fn front_pixels(&self) -> Option<Vec<u32>> {
        let front = &self.bufs[self.back ^ 1];
        let _ = front.sync_checked(true, DMA_SYNC_READ, false);
        let out = front.px_ref().iter().map(|p| p.0).collect();
        let _ = front.sync_checked(false, DMA_SYNC_READ, false);
        Some(out)
    }

    fn abort_back_write(&mut self) {
        if self.back_cpu_active {
            let _ = self.bufs[self.back].sync_checked(false, DMA_SYNC_RW, false);
            self.back_cpu_active = false;
        }
    }

    fn begin_back_write(&mut self) -> io::Result<&mut [PixelArgb8888]> {
        if !self.back_cpu_active {
            if self.vsync.enabled && self.pending_latch {
                let (saw_now, _) = self.vsync.drain_readable();
                if saw_now {
                    self.pending_latch = false;
                    self.vsync.consecutive_timeouts = 0;
                    self.last_vsync_wait_us = 0;
                } else {
                    let period_ns = if self.vsync.period_ns > 0 {
                        self.vsync.period_ns
                    } else {
                        17_100_000
                    };
                    let period = Duration::from_nanos(period_ns);
                    let elapsed = self.last_flip_at.map_or(period, |t| t.elapsed());
                    if elapsed >= period {
                        self.pending_latch = false;
                        self.last_vsync_wait_us = 0;
                    } else {
                        let rem = period.saturating_sub(elapsed);
                        let (saw, wait_us) = self.vsync.wait_next_edge(rem);
                        self.last_vsync_wait_us = wait_us;
                        self.pending_latch = false;
                        if saw {
                            self.vsync.consecutive_timeouts = 0;
                        } else {
                            self.vsync.consecutive_timeouts =
                                self.vsync.consecutive_timeouts.saturating_add(1);
                            if self.vsync.consecutive_timeouts >= 3 {
                                self.vsync.set_enabled(self.disp.as_raw_fd(), false);
                                self.vsync.supported = false;
                                record_log(
                                    LogLevel::Warn,
                                    "vsync",
                                    "Disp2 VSync uevents silent after 3 waits; disabling to avoid stalls",
                                );
                            }
                        }
                    }
                }
            } else {
                self.last_vsync_wait_us = 0;
            }
            let _ = self.bufs[self.back].sync_checked(true, DMA_SYNC_RW, false);
            self.back_cpu_active = true;
        }
        Ok(self.bufs[self.back].px())
    }

    fn end_back_write_and_flip(&mut self) -> io::Result<()> {
        let i = &self.info;
        if self.back_cpu_active {
            let _ = self.bufs[self.back].sync_checked(false, DMA_SYNC_RW, false);
            self.back_cpu_active = false;
        }
        let dma_fd = self.bufs[self.back].fd.as_raw_fd();
        {
            let _guard = ShadowProtectGuard::lock(self.disp.as_raw_fd(), i.screen_id);
            set_cfg(
                self.disp.as_raw_fd(),
                i.screen_id,
                i.channel,
                i.layer_id,
                Some((
                    i.zorder,
                    i.width,
                    i.height,
                    self.panel_w,
                    self.panel_h,
                    dma_fd,
                )),
            )?;
        }
        self.back ^= 1;
        self.flips += 1;
        self.last_flip_at = Some(Instant::now());
        self.pending_latch = self.vsync.enabled;
        Ok(())
    }

    fn mirror_back_to_other(&mut self) -> io::Result<()> {
        let [a, b] = &mut self.bufs;
        let (s, d) = if self.back == 0 { (&*a, b) } else { (&*b, a) };
        let full = Rect::new(0, 0, self.info.width, self.info.height);
        if let Some(ref g2d) = self.g2d
            && matches!(
                g2d.blit_dmabuf_rect(
                    s.fd.as_raw_fd(),
                    d.fd.as_raw_fd(),
                    self.info.width,
                    self.info.height,
                    full,
                ),
                Ok(true)
            )
        {
            return Ok(());
        }
        let _ = s.sync_checked(true, DMA_SYNC_READ, false);
        let _ = d.sync_checked(true, DMA_SYNC_RW, false);
        d.mmap.copy_from_slice(&s.mmap);
        let _ = d.sync_checked(false, DMA_SYNC_RW, false);
        let _ = s.sync_checked(false, DMA_SYNC_READ, false);
        Ok(())
    }

    fn sync_from_front(
        &mut self,
        region: &DamageRegion,
        front_patch: Option<&SavedCursorPatch>,
    ) -> io::Result<usize> {
        let (w, h) = (self.info.width, self.info.height);
        let [a, b] = &mut self.bufs;
        let (front, back) = if self.back == 0 { (b, a) } else { (a, b) };
        let mut bytes = 0usize;
        let mut cpu_pending = DamageRegion::EMPTY;
        if let Some(ref g2d) = self.g2d {
            for &rect in region.as_slice() {
                if matches!(
                    g2d.blit_dmabuf_rect(front.fd.as_raw_fd(), back.fd.as_raw_fd(), w, h, rect),
                    Ok(true)
                ) {
                    bytes = bytes.saturating_add(rect.area() as usize * 4);
                } else {
                    cpu_pending.add(rect);
                }
            }
        } else {
            cpu_pending = *region;
        }
        if !cpu_pending.is_empty() {
            let _ = front.sync_checked(true, DMA_SYNC_READ, false);
            bytes = bytes.saturating_add(cpu_pending.copy_between_surfaces(
                front.px_ref(),
                w as usize,
                back.px(),
                w as usize,
            ));
            let _ = front.sync_checked(false, DMA_SYNC_READ, false);
        }
        if let Some(p) = front_patch {
            damage::restore_patch(back.px(), w as usize, p);
        }
        Ok(bytes)
    }
}

impl Drop for Disp2Display {
    fn drop(&mut self) {
        if self.back_cpu_active {
            let _ = self.bufs[self.back].sync_checked(false, DMA_SYNC_RW, false);
            self.back_cpu_active = false;
        }
        self.vsync.set_enabled(self.disp.as_raw_fd(), false);
        let i = &self.info;
        let _guard = ShadowProtectGuard::lock(self.disp.as_raw_fd(), i.screen_id);
        let _ = set_cfg(
            self.disp.as_raw_fd(),
            i.screen_id,
            i.channel,
            i.layer_id,
            None,
        );
    }
}

pub struct HeadlessDisplay {
    w: u32,
    h: u32,
    bufs: [Vec<PixelArgb8888>; 2],
    back: usize,
    back_cpu_active: bool,
    flips: u64,
    syncs: (u64, u64),
}

impl HeadlessDisplay {
    pub fn new(w: u32, h: u32) -> io::Result<Self> {
        let n = (w as usize)
            .checked_mul(h as usize)
            .ok_or_else(|| err_in("size overflow"))?;
        let mut b0 = Vec::new();
        b0.try_reserve_exact(n)
            .map_err(|_| io::Error::new(io::ErrorKind::OutOfMemory, "headless OOM"))?;
        b0.resize(n, PixelArgb8888(0xff00_0000));
        let mut b1 = Vec::new();
        b1.try_reserve_exact(n)
            .map_err(|_| io::Error::new(io::ErrorKind::OutOfMemory, "headless OOM"))?;
        b1.resize(n, PixelArgb8888(0xff00_0000));
        Ok(Self {
            w,
            h,
            bufs: [b0, b1],
            back: 0,
            back_cpu_active: false,
            flips: 0,
            syncs: (0, 0),
        })
    }
    pub fn sync_start_count(&self) -> u64 {
        self.syncs.0
    }
    pub fn sync_end_count(&self) -> u64 {
        self.syncs.1
    }
    pub fn front_index(&self) -> usize {
        self.back ^ 1
    }
}

impl DisplaySurface for HeadlessDisplay {
    fn backend_name(&self) -> &'static str {
        "headless"
    }
    fn width(&self) -> u32 {
        self.w
    }
    fn height(&self) -> u32 {
        self.h
    }
    fn stride_pixels(&self) -> usize {
        self.w as usize
    }
    fn back_index(&self) -> usize {
        self.back
    }
    fn flip_count(&self) -> u64 {
        self.flips
    }
    fn abort_back_write(&mut self) {
        if self.back_cpu_active {
            self.syncs.1 += 1;
            self.back_cpu_active = false;
        }
    }
    fn front_pixels(&self) -> Option<Vec<u32>> {
        Some(self.bufs[self.back ^ 1].iter().map(|p| p.0).collect())
    }
    fn begin_back_write(&mut self) -> io::Result<&mut [PixelArgb8888]> {
        if !self.back_cpu_active {
            self.syncs.0 += 1;
            self.back_cpu_active = true;
        }
        Ok(&mut self.bufs[self.back])
    }
    fn end_back_write_and_flip(&mut self) -> io::Result<()> {
        if self.back_cpu_active {
            self.syncs.1 += 1;
            self.back_cpu_active = false;
        }
        self.back ^= 1;
        self.flips += 1;
        Ok(())
    }
    fn mirror_back_to_other(&mut self) -> io::Result<()> {
        let [a, b] = &mut self.bufs;
        if self.back == 0 {
            b.copy_from_slice(a);
        } else {
            a.copy_from_slice(b);
        }
        Ok(())
    }
    fn sync_from_front(
        &mut self,
        region: &DamageRegion,
        front_patch: Option<&SavedCursorPatch>,
    ) -> io::Result<usize> {
        let w = self.w as usize;
        let [a, b] = &mut self.bufs;
        let (front, back) = if self.back == 0 { (&*b, a) } else { (&*a, b) };
        let bytes = region.copy_between_surfaces(front, w, back, w);
        if let Some(p) = front_patch {
            damage::restore_patch(back, w, p);
        }
        Ok(bytes)
    }
}

fn query_size(fd: RawFd, scn: u32) -> io::Result<(u32, u32)> {
    let mut args = [scn as libc::c_ulong, 0, 0, 0];
    let w = unsafe { ioctl_retry(fd, DISP_GET_W, args.as_mut_ptr()) };
    let h = unsafe { ioctl_retry(fd, DISP_GET_H, args.as_mut_ptr()) };
    if w <= 0 || h <= 0 {
        return Err(io::Error::other(format!("DISP_GET_SCN failed: {w}x{h}")));
    }
    Ok((w as u32, h as u32))
}

fn ion_heap_candidates(fd: RawFd) -> Vec<(u32, String)> {
    let pref = std::env::var("SOLION_ION_HEAP")
        .or_else(|_| std::env::var("SLINT_ION_HEAP"))
        .unwrap_or_default()
        .to_ascii_lowercase();
    let order: &[u32] = match pref.as_str() {
        "cma" | "dma" => &[4, 0, 2, 1],
        "carveout" => &[2, 4, 0, 1],
        _ => &[0, 4, 2, 1],
    };
    let mut q = IonHeapQuery::default();
    if unsafe { ioctl_retry(fd, ION_HEAP_QUERY, &mut q) } >= 0 && q.cnt > 0 {
        let mut hs = vec![IonHeapData::default(); q.cnt as usize];
        q.heaps = hs.as_mut_ptr() as usize as u64;
        if unsafe { ioctl_retry(fd, ION_HEAP_QUERY, &mut q) } >= 0 {
            let mut out = Vec::with_capacity(hs.len());
            for &want in order {
                for h in hs.iter().filter(|h| h.heap_type == want) {
                    let end = h.name.iter().position(|&b| b == 0).unwrap_or(h.name.len());
                    out.push((
                        h.heap_id,
                        String::from_utf8_lossy(&h.name[..end]).into_owned(),
                    ));
                }
            }
            for h in &hs {
                if !out.iter().any(|(id, _)| *id == h.heap_id) {
                    let end = h.name.iter().position(|&b| b == 0).unwrap_or(h.name.len());
                    out.push((
                        h.heap_id,
                        String::from_utf8_lossy(&h.name[..end]).into_owned(),
                    ));
                }
            }
            if !out.is_empty() {
                return out;
            }
        }
    }
    order
        .iter()
        .map(|&id| (id, format!("ion_heap_{id}")))
        .collect()
}

fn set_cfg(
    fd: RawFd,
    scn: u32,
    ch: u32,
    lyr: u32,
    en: Option<(u8, u32, u32, u32, u32, RawFd)>,
) -> io::Result<()> {
    let mut c = AlignedLayerCfg([0u32; 62]);
    if let Some((z, src_w, src_h, dst_w, dst_h, dma)) = en {
        c.0[1] = u32::from_le_bytes([z, 1, 255, 0]);
        // Source crop window matches render size; screen_win (27, 29) uses panel size for DE2 VSU/GSU scaling.
        (c.0[4], c.0[5], c.0[8], c.0[9], c.0[10]) = (src_w, src_h, dma as u32, src_w, src_h);
        (c.0[19], c.0[27], c.0[29], c.0[58]) = (DISP_BT601_F, dst_w, dst_h, 1);
    }
    (c.0[59], c.0[60]) = (ch, lyr);
    let mut args = [
        scn as libc::c_ulong,
        c.0.as_mut_ptr() as usize as libc::c_ulong,
        1,
        0,
    ];
    if unsafe { ioctl_retry(fd, DISP_SET_CFG2, args.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_sunxi_vsync_uevent_and_58_6hz_normalization() {
        let pkt = b"change@/devices/platform/disp\0ACTION=change\0VSYNC0=17064846\0\0";
        assert_eq!(parse_sunxi_vsync_uevent(pkt, 0), Some(17_064_846));
        assert_eq!(parse_sunxi_vsync_uevent(pkt, 1), None);
        assert_eq!(normalize_vsync_delta_ns(17_064_846), Some(17_064_846));
        assert_eq!(normalize_vsync_delta_ns(17_065), Some(17_065_000));
        assert_eq!(normalize_vsync_delta_ns(100), None);
        assert_eq!(parse_sunxi_vsync_uevent(b"VSYNC0=notanumber\0", 0), None);
    }

    #[test]
    fn headless_sync_brackets_balance_one_to_one() {
        let mut h = HeadlessDisplay::new(16, 16).expect("h");
        let _ = h.begin_back_write().expect("b1");
        let _ = h.begin_back_write().expect("b2");
        assert_eq!((h.sync_start_count(), h.sync_end_count()), (1, 0));
        h.end_back_write_and_flip().expect("flip");
        assert_eq!((h.sync_start_count(), h.sync_end_count()), (1, 1));
        let _ = h.begin_back_write().expect("b3");
        h.abort_back_write();
        h.abort_back_write();
        assert_eq!((h.sync_start_count(), h.sync_end_count()), (2, 2));
    }
}
