//! Allwinner Sunxi Disp2 (`/dev/disp`) + ION (`/dev/ion`) DMA-BUF double-buffered display.
//! Bypasses `/dev/fb0`, verifies 4-byte pixel alignment, and retries `EINTR`.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use memmap2::{MmapMut, MmapOptions};

use crate::damage::{self, DamageRegion, SavedCursorPatch};
use crate::pixel::PixelArgb8888;

const DISP_GET_W: libc::c_ulong = 0x07;
const DISP_GET_H: libc::c_ulong = 0x08;
const DISP_SET_CFG2: libc::c_ulong = 0x49;
const DISP_BT601_F: u32 = 0x104;
const ION_ALLOC: libc::c_ulong = 0xc018_4900;
const ION_HEAP_QUERY: libc::c_ulong = 0xc018_4908;
const DMA_SYNC: libc::c_ulong = 0x4008_6200;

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
struct DmaBufSync {
    flags: u64,
}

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

impl Default for Disp2Config {
    fn default() -> Self {
        Self {
            ion_path: "/dev/ion".into(),
            disp_path: "/dev/disp".into(),
            screen_id: 0,
            channel: 1,
            layer_id: 1,
            zorder: 20,
            disable_legacy_fb0_layer: Some((1, 0)),
            size_override: None,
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

unsafe fn ioctl_retry<T>(fd: RawFd, req: libc::c_ulong, arg: *mut T) -> libc::c_int {
    loop {
        let rc = unsafe { libc::ioctl(fd, req as _, arg) };
        if rc >= 0 || io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return rc;
        }
    }
}

fn open_rw(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC)
        .open(path)
}

fn err_in(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

struct IonBuffer {
    fd: OwnedFd,
    mmap: MmapMut,
    len: usize,
}

impl IonBuffer {
    fn alloc(ion_fd: RawFd, len: usize, heap_id: u32) -> io::Result<Self> {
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
        let fd = unsafe { OwnedFd::from_raw_fd(req.fd as RawFd) };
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

    fn px(&mut self) -> &mut [PixelArgb8888] {
        let ptr = self.mmap.as_mut_ptr().cast::<PixelArgb8888>();
        unsafe { std::slice::from_raw_parts_mut(ptr, self.len) }
    }

    fn sync(&self, start: bool) {
        let mut s = DmaBufSync {
            flags: 2 | if start { 0 } else { 4 },
        };
        let _ = unsafe { ioctl_retry(self.fd.as_raw_fd(), DMA_SYNC, &mut s) };
    }
}

pub struct Disp2Display {
    _ion: File,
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
        let (_ion, disp) = (open_rw(&c.ion_path)?, open_rw(&c.disp_path)?);
        let (w, h) = match c.size_override {
            Some((w, h)) if w > 0 && h > 0 => (w, h),
            Some(_) => return Err(err_in("size_override must be > 0")),
            None => query_size(disp.as_raw_fd(), c.screen_id)?,
        };
        let (heap_id, heap_name) = pick_heap(_ion.as_raw_fd());
        let n = (w as usize)
            .checked_mul(h as usize)
            .ok_or_else(|| err_in("size overflow"))?;
        let mut bufs = [
            IonBuffer::alloc(_ion.as_raw_fd(), n, heap_id)?,
            IonBuffer::alloc(_ion.as_raw_fd(), n, heap_id)?,
        ];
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
            _ion,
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
        let w = self.info.width;
        let [a, b] = &mut self.bufs;
        let (front, back) = if self.back == 0 { (b, a) } else { (a, b) };
        let bytes = region.copy_to_surface(front.px(), w, back.px(), w as usize);
        if let Some(p) = front_patch {
            damage::restore_patch(back.px(), w as usize, p);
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
        let w = self.w;
        let [a, b] = &mut self.bufs;
        let (front, back) = if self.back == 0 { (&*b, a) } else { (&*a, b) };
        let bytes = region.copy_to_surface(front, w, back, w as usize);
        if let Some(p) = front_patch {
            damage::restore_patch(back, w as usize, p);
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

fn pick_heap(fd: RawFd) -> (u32, String) {
    let mut q = IonHeapQuery::default();
    if unsafe { ioctl_retry(fd, ION_HEAP_QUERY, &mut q) } < 0 || q.cnt == 0 {
        return (0, "ion_system_heap(default)".into());
    }
    let mut hs = vec![IonHeapData::default(); q.cnt as usize];
    q.heaps = hs.as_mut_ptr() as usize as u64;
    if unsafe { ioctl_retry(fd, ION_HEAP_QUERY, &mut q) } < 0 {
        return (0, "ion_system_heap(default)".into());
    }
    let c = hs.iter().find(|h| h.heap_type == 0).unwrap_or(&hs[0]);
    let end = c.name.iter().position(|&b| b == 0).unwrap_or(c.name.len());
    (
        c.heap_id,
        String::from_utf8_lossy(&c.name[..end]).into_owned(),
    )
}

fn set_cfg(
    fd: RawFd,
    scn: u32,
    ch: u32,
    lyr: u32,
    en: Option<(u8, u32, u32, RawFd)>,
) -> io::Result<()> {
    let mut c = [0u32; 62];
    if let Some((z, w, h, dma)) = en {
        c[1] = u32::from_le_bytes([z, 1, 255, 0]);
        (c[4], c[5], c[8], c[9], c[10]) = (w, h, dma as u32, w, h);
        (c[19], c[27], c[29], c[58]) = (DISP_BT601_F, w, h, 1);
    }
    (c[59], c[60]) = (ch, lyr);
    let mut args = [
        scn as libc::c_ulong,
        c.as_mut_ptr() as usize as libc::c_ulong,
        1,
        0,
    ];
    if unsafe { ioctl_retry(fd, DISP_SET_CFG2, args.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
