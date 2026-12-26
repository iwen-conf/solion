//! Allwinner Sunxi Disp2 (`/dev/disp`) + ION (`/dev/ion`) / Linux 5.6+ `dma-heap` display backend.
//! Zero `/dev/fb0` when `/dev/disp` is present; 8-byte aligned `disp_layer_config2`; `EINTR` safe.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use memmap2::{MmapMut, MmapOptions};

use crate::damage::{self, DamageRegion, SavedCursorPatch};
use crate::linux_backends::{DrmDumbDisplay, LinuxFbFallbackDisplay};
use crate::pixel::PixelArgb8888;

const DISP_GET_W: u32 = 0x07;
const DISP_GET_H: u32 = 0x08;
const DISP_SET_CFG2: u32 = 0x49;
const DISP_BT601_F: u32 = 0x104;
const ION_ALLOC: u32 = 0xc018_4900;
const ION_HEAP_QUERY: u32 = 0xc018_4908;
const DMA_HEAP_ALLOC: u32 = 0xc018_4800;
const DMA_SYNC: u32 = 0x4008_6200;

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
    pub disable_legacy_fb0_layer: Option<(u32, u32)>,
    pub size_override: Option<(u32, u32)>,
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
            disable_legacy_fb0_layer: Some((1, 0)),
            size_override: env_size("SOLION_SIZE").or_else(|| env_size("SLINT_DISP2_SIZE")),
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

struct IonBuffer {
    fd: OwnedFd,
    mmap: MmapMut,
    len: usize,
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
        Ok(Self { fd, mmap, len })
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
        let pref = std::env::var("SLINT_ION_HEAP")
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

    fn sync(&self, start: bool) {
        let mut s = DmaBufSync {
            flags: 2 | if start { 0 } else { 4 },
        };
        let _ = unsafe { ioctl_retry(self.fd.as_raw_fd(), DMA_SYNC, &mut s) };
    }
}

pub struct Disp2Display {
    _alloc_dev: Option<File>,
    disp: File,
    bufs: [IonBuffer; 2],
    back: usize,
    info: Disp2Info,
    flips: u64,
}

impl Disp2Display {
    pub fn open() -> io::Result<Self> {
        Self::open_with_config(Disp2Config::default())
    }

    pub fn open_with_config(c: Disp2Config) -> io::Result<Self> {
        let disp = open_rw(&c.disp_path)?;
        let (w, h) = match c.size_override {
            Some((w, h)) if w > 0 && h > 0 => (w, h),
            Some(_) => return Err(err_in("size_override must be > 0")),
            None => query_size(disp.as_raw_fd(), c.screen_id)?,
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
            b.sync(true);
            b.px().fill(PixelArgb8888(0xff00_0000));
            b.sync(false);
        }
        if let Some((ch, lyr)) = c.disable_legacy_fb0_layer {
            let _ = set_cfg(disp.as_raw_fd(), c.screen_id, ch, lyr, None);
        }
        let info = Disp2Info {
            width: w,
            height: h,
            screen_id: c.screen_id,
            channel: c.channel,
            layer_id: c.layer_id,
            zorder: c.zorder,
            heap_name,
            heap_id,
            dmabuf_fds: [bufs[0].fd.as_raw_fd(), bufs[1].fd.as_raw_fd()],
        };
        Ok(Self {
            _alloc_dev,
            disp,
            bufs,
            back: 0,
            info,
            flips: 0,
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
    fn abort_back_write(&mut self) {
        self.bufs[self.back].sync(false);
    }

    fn begin_back_write(&mut self) -> io::Result<&mut [PixelArgb8888]> {
        let b = &mut self.bufs[self.back];
        b.sync(true);
        Ok(b.px())
    }

    fn end_back_write_and_flip(&mut self) -> io::Result<()> {
        let (b, i) = (&self.bufs[self.back], &self.info);
        b.sync(false);
        set_cfg(
            self.disp.as_raw_fd(),
            i.screen_id,
            i.channel,
            i.layer_id,
            Some((i.zorder, i.width, i.height, b.fd.as_raw_fd())),
        )?;
        self.back ^= 1;
        self.flips += 1;
        Ok(())
    }

    fn mirror_back_to_other(&mut self) -> io::Result<()> {
        let [a, b] = &mut self.bufs;
        let (s, d) = if self.back == 0 { (&*a, b) } else { (&*b, a) };
        d.sync(true);
        d.mmap.copy_from_slice(&s.mmap);
        d.sync(false);
        Ok(())
    }

    fn sync_from_front(
        &mut self,
        region: &DamageRegion,
        front_patch: Option<&SavedCursorPatch>,
    ) -> io::Result<usize> {
        let w = self.info.width as usize;
        let [a, b] = &mut self.bufs;
        let (front, back) = if self.back == 0 { (b, a) } else { (a, b) };
        let bytes = region.copy_between_surfaces(front.px(), w, back.px(), w);
        if let Some(p) = front_patch {
            damage::restore_patch(back.px(), w, p);
        }
        Ok(bytes)
    }
}

impl Drop for Disp2Display {
    fn drop(&mut self) {
        let i = &self.info;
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
        self.syncs.1 += 1;
    }
    fn front_pixels(&self) -> Option<Vec<u32>> {
        Some(self.bufs[self.back ^ 1].iter().map(|p| p.0).collect())
    }
    fn begin_back_write(&mut self) -> io::Result<&mut [PixelArgb8888]> {
        self.syncs.0 += 1;
        Ok(&mut self.bufs[self.back])
    }
    fn end_back_write_and_flip(&mut self) -> io::Result<()> {
        self.syncs.1 += 1;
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
    let pref = std::env::var("SLINT_ION_HEAP")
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
    en: Option<(u8, u32, u32, RawFd)>,
) -> io::Result<()> {
    let mut c = AlignedLayerCfg([0u32; 62]);
    if let Some((z, w, h, dma)) = en {
        c.0[1] = u32::from_le_bytes([z, 1, 255, 0]);
        (c.0[4], c.0[5], c.0[8], c.0[9], c.0[10]) = (w, h, dma as u32, w, h);
        (c.0[19], c.0[27], c.0[29], c.0[58]) = (DISP_BT601_F, w, h, 1);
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
