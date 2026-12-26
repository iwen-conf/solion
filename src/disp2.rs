//! Allwinner Sunxi Disp2 (`/dev/disp`) + ION (`/dev/ion`) DMA-BUF double-buffered display.
//!
//! Bypasses Linux framebuffer (`/dev/fb0` / `linuxfb`) completely by allocating two cached
//! DMA-BUF surfaces from `ion_system_heap`, mapping them for direct CPU writes, flushing CPU
//! caches via `DMA_BUF_IOCTL_SYNC`, and flipping DE2 hardware layer `ch=1, lyr=1, z=20`
//! via `DISP_LAYER_SET_CONFIG2` (`0x49`) in native `DISP_FORMAT_ARGB_8888`.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

use memmap2::{MmapMut, MmapOptions};

// Verified against Allwinner T113 Linux 5.4.61-dirty `/usr/lib/libsdk_disp.so` and `libawion.so`.
const DISP_GET_SCN_WIDTH: libc::c_ulong = 0x07;
const DISP_GET_SCN_HEIGHT: libc::c_ulong = 0x08;
const DISP_LAYER_SET_CONFIG2: libc::c_ulong = 0x49;

const DISP_FORMAT_ARGB_8888: u32 = 0;
const DISP_BT601_F: u32 = 0x104;
const LAYER_MODE_BUFFER: u32 = 0;
const ALPHA_MODE_GLOBAL: u8 = 1;

// Linux 5.4 ION ioctls (`_IOWR('I', 0, ion_allocation_data)` and `_IOWR('I', 8, ion_heap_query)`).
const ION_IOC_ALLOC: libc::c_ulong = 0xc018_4900;
const ION_IOC_HEAP_QUERY: libc::c_ulong = 0xc018_4908;
const ION_FLAG_CACHED: u32 = 1;

// Linux `DMA_BUF_IOCTL_SYNC` (`_IOW('b', 0, dma_buf_sync)`).
const DMA_BUF_IOCTL_SYNC: libc::c_ulong = 0x4008_6200;
const DMA_BUF_SYNC_WRITE: u64 = 1 << 1;
const DMA_BUF_SYNC_START: u64 = 0 << 2;
const DMA_BUF_SYNC_END: u64 = 1 << 2;

const DISP_LAYER_CONFIG2_SIZE: usize = 248;

#[repr(C)]
#[derive(Default)]
struct IonAllocationData {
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
    reserved0: u32,
    heaps: u64,
    reserved1: u32,
    reserved2: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct IonHeapData {
    name: [u8; 32],
    heap_type: u32,
    heap_id: u32,
    reserved0: u32,
    reserved1: u32,
    reserved2: u32,
}

#[repr(C)]
struct DmaBufSync {
    flags: u64,
}

/// Configuration for opening the Sunxi Disp2 + ION display surface.
#[derive(Debug, Clone)]
pub struct Disp2Config {
    /// Path to the ION character device (default: `/dev/ion`).
    pub ion_path: PathBuf,
    /// Path to the Sunxi Disp2 character device (default: `/dev/disp`).
    pub disp_path: PathBuf,
    /// Disp2 screen index (default: `0`).
    pub screen_id: u32,
    /// DE2 channel index for Solion's output layer (default: `1`).
    pub channel: u32,
    /// DE2 layer index inside `channel` (default: `1`).
    pub layer_id: u32,
    /// DE2 layer Z-order (default: `20`).
    pub zorder: u8,
    /// Legacy fb0 layer `(channel, layer_id)` to disable at startup (default: `Some((1, 0))`).
    pub disable_legacy_fb0_layer: Option<(u32, u32)>,
    /// Optional explicit `(width, height)` override instead of querying `/dev/disp`.
    pub size_override: Option<(u32, u32)>,
}

impl Default for Disp2Config {
    fn default() -> Self {
        Self {
            ion_path: PathBuf::from("/dev/ion"),
            disp_path: PathBuf::from("/dev/disp"),
            screen_id: 0,
            channel: 1,
            layer_id: 1,
            zorder: 20,
            disable_legacy_fb0_layer: Some((1, 0)),
            size_override: None,
        }
    }
}

/// Runtime telemetry describing the active Sunxi Disp2 + ION surface.
#[derive(Debug, Clone)]
pub struct Disp2Info {
    /// Surface width in pixels.
    pub width: u32,
    /// Surface height in pixels.
    pub height: u32,
    /// DE2 screen index.
    pub screen_id: u32,
    /// DE2 channel index.
    pub channel: u32,
    /// DE2 layer index.
    pub layer_id: u32,
    /// DE2 Z-order.
    pub zorder: u8,
    /// Selected ION heap name.
    pub heap_name: String,
    /// Selected ION heap ID.
    pub heap_id: u32,
    /// File descriptors for the two allocated DMA-BUF planes.
    pub dmabuf_fds: [RawFd; 2],
}

/// Abstract double-buffered ARGB8888 display surface.
pub trait DisplaySurface {
    /// Width in physical pixels.
    fn width(&self) -> u32;
    /// Height in physical pixels.
    fn height(&self) -> u32;
    /// Byte stride of each scanline (`>= width * 4`).
    fn stride_bytes(&self) -> usize;
    /// Index of the current back buffer (`0` or `1`).
    fn back_index(&self) -> usize;
    /// Begins CPU writes to the back buffer (calls `DMA_BUF_IOCTL_SYNC` START on hardware).
    fn begin_back_write(&mut self) -> io::Result<&mut [u8]>;
    /// Ends CPU writes, flips the back buffer onto screen, and advances `back_index`.
    fn end_back_write_and_flip(&mut self) -> io::Result<()>;
    /// Ends CPU writes without flipping or advancing `back_index`.
    fn abort_back_write(&mut self);
    /// Optional metadata when backed by real Sunxi Disp2 + ION hardware.
    fn disp2_info(&self) -> Option<&Disp2Info> {
        None
    }
    /// Copies the current front buffer into a `0xAARRGGBB` vector when readable (headless tests).
    fn front_pixels(&self) -> Option<Vec<u32>> {
        None
    }
    /// Number of successful buffer flips performed so far.
    fn flip_count(&self) -> u64;
    /// Initializes both pages with a copy of `initial_packed_bytes` (used by `DirectDmaBuf`).
    fn seed_both_buffers(&mut self, initial_packed_bytes: &[u8]) -> io::Result<()> {
        let len = initial_packed_bytes.len();
        {
            let buf = self.begin_back_write()?;
            if buf.len() < len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "display back buffer smaller than seed frame",
                ));
            }
            buf[..len].copy_from_slice(initial_packed_bytes);
        }
        self.end_back_write_and_flip()?;
        {
            let buf = self.begin_back_write()?;
            buf[..len].copy_from_slice(initial_packed_bytes);
        }
        self.abort_back_write();
        Ok(())
    }
    /// Copies `src_page` directly into the opposite buffer without flipping.
    fn mirror_back_to_other(&mut self) -> io::Result<()>;
}

struct IonBuffer {
    fd: OwnedFd,
    mmap: MmapMut,
}

impl IonBuffer {
    fn alloc(ion_fd: RawFd, size: usize, heap_id: u32) -> io::Result<Self> {
        let mut req = IonAllocationData {
            len: size as u64,
            heap_id_mask: 1u32 << heap_id,
            flags: ION_FLAG_CACHED,
            fd: 0,
            unused: 0,
        };
        // SAFETY: `ion_fd` is a valid `/dev/ion` descriptor and `req` matches Linux 5.4 ABI.
        let rc = unsafe { libc::ioctl(ion_fd, ION_IOC_ALLOC as _, &mut req) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: ION_IOC_ALLOC returned a newly owned DMA-BUF fd in `req.fd`.
        let fd = unsafe { OwnedFd::from_raw_fd(req.fd as RawFd) };
        // SAFETY: `fd` is a valid DMA-BUF backed by `size` bytes.
        let mmap = unsafe { MmapOptions::new().len(size).map_mut(&fd) }?;
        Ok(Self { fd, mmap })
    }

    fn sync_write_start(&self) {
        let sync = DmaBufSync {
            flags: DMA_BUF_SYNC_START | DMA_BUF_SYNC_WRITE,
        };
        // SAFETY: `self.fd` is a valid DMA-BUF descriptor and `sync` is valid for ioctl duration.
        let _ = unsafe { libc::ioctl(self.fd.as_raw_fd(), DMA_BUF_IOCTL_SYNC as _, &sync) };
    }

    fn sync_write_end(&self) {
        let sync = DmaBufSync {
            flags: DMA_BUF_SYNC_END | DMA_BUF_SYNC_WRITE,
        };
        // SAFETY: `self.fd` is a valid DMA-BUF descriptor and `sync` is valid for ioctl duration.
        let _ = unsafe { libc::ioctl(self.fd.as_raw_fd(), DMA_BUF_IOCTL_SYNC as _, &sync) };
    }
}

/// Hardware Sunxi Disp2 + ION DMA-BUF double-buffered display.
pub struct Disp2Display {
    _ion_file: File,
    disp_file: File,
    buffers: [IonBuffer; 2],
    back_index: usize,
    stride_bytes: usize,
    info: Disp2Info,
    flip_count: u64,
}

impl Disp2Display {
    /// Opens `/dev/ion` and `/dev/disp` with default Allwinner T113 configuration.
    pub fn open() -> io::Result<Self> {
        Self::open_with_config(Disp2Config::default())
    }

    /// Opens Disp2 + ION using the supplied [`Disp2Config`].
    pub fn open_with_config(config: Disp2Config) -> io::Result<Self> {
        #[cfg(not(target_pointer_width = "32"))]
        tracing::warn!(
            "Disp2 layer config offsets are verified for 32-bit ARMv7 (Allwinner T113 Linux 5.4); verify BSP struct layout on 64-bit targets"
        );

        let ion_file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC)
            .open(&config.ion_path)?;
        let disp_file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC)
            .open(&config.disp_path)?;

        let (width, height) = match config.size_override {
            Some((w, h)) if w > 0 && h > 0 => (w, h),
            Some(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "size_override dimensions must be > 0",
                ));
            }
            None => query_screen_size(disp_file.as_raw_fd(), config.screen_id)?,
        };

        let (heap_id, heap_name) = pick_ion_heap(ion_file.as_raw_fd());
        let stride_bytes = (width as usize)
            .checked_mul(4)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "screen stride overflow"))?;
        let byte_size = stride_bytes
            .checked_mul(height as usize)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "screen size overflow"))?;

        let mut buf0 = IonBuffer::alloc(ion_file.as_raw_fd(), byte_size, heap_id)?;
        let mut buf1 = IonBuffer::alloc(ion_file.as_raw_fd(), byte_size, heap_id)?;

        // Clear both DMA-BUFs to opaque black so the very first flip never exposes uninitialized RAM.
        for buf in [&mut buf0, &mut buf1] {
            buf.sync_write_start();
            for chunk in buf.mmap[..byte_size].as_chunks_mut::<4>().0 {
                chunk.copy_from_slice(&0xff00_0000_u32.to_le_bytes());
            }
            buf.sync_write_end();
        }

        if let Some((fb_ch, fb_lyr)) = config.disable_legacy_fb0_layer {
            let _ = set_layer_disabled(disp_file.as_raw_fd(), config.screen_id, fb_ch, fb_lyr);
        }

        let info = Disp2Info {
            width,
            height,
            screen_id: config.screen_id,
            channel: config.channel,
            layer_id: config.layer_id,
            zorder: config.zorder,
            heap_name,
            heap_id,
            dmabuf_fds: [buf0.fd.as_raw_fd(), buf1.fd.as_raw_fd()],
        };

        Ok(Self {
            _ion_file: ion_file,
            disp_file,
            buffers: [buf0, buf1],
            back_index: 0,
            stride_bytes,
            info,
            flip_count: 0,
        })
    }

    /// Returns metadata for the active Disp2 layer and ION DMA-BUF planes.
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

    fn stride_bytes(&self) -> usize {
        self.stride_bytes
    }

    fn back_index(&self) -> usize {
        self.back_index
    }

    fn begin_back_write(&mut self) -> io::Result<&mut [u8]> {
        let buf = &mut self.buffers[self.back_index];
        buf.sync_write_start();
        Ok(&mut buf.mmap[..])
    }

    fn end_back_write_and_flip(&mut self) -> io::Result<()> {
        let buf = &self.buffers[self.back_index];
        buf.sync_write_end();
        let dmabuf_fd = buf.fd.as_raw_fd();
        set_layer_dmabuf(
            self.disp_file.as_raw_fd(),
            self.info.screen_id,
            self.info.channel,
            self.info.layer_id,
            self.info.zorder,
            self.info.width,
            self.info.height,
            dmabuf_fd,
        )?;
        self.back_index ^= 1;
        self.flip_count += 1;
        Ok(())
    }

    fn abort_back_write(&mut self) {
        self.buffers[self.back_index].sync_write_end();
    }

    fn disp2_info(&self) -> Option<&Disp2Info> {
        Some(&self.info)
    }

    fn flip_count(&self) -> u64 {
        self.flip_count
    }

    fn mirror_back_to_other(&mut self) -> io::Result<()> {
        let src_idx = self.back_index;
        let dst_idx = src_idx ^ 1;
        let (first, second) = self.buffers.split_at_mut(1);
        let (src, dst) = if src_idx == 0 {
            (&first[0], &mut second[0])
        } else {
            (&second[0], &mut first[0])
        };
        dst.sync_write_start();
        dst.mmap.copy_from_slice(&src.mmap[..]);
        dst.sync_write_end();
        let _ = dst_idx;
        Ok(())
    }
}

impl Drop for Disp2Display {
    fn drop(&mut self) {
        let _ = set_layer_disabled(
            self.disp_file.as_raw_fd(),
            self.info.screen_id,
            self.info.channel,
            self.info.layer_id,
        );
    }
}

/// In-memory double-buffered display used for unit tests, CI, and `--headless` benchmarks.
pub struct HeadlessDisplay {
    width: u32,
    height: u32,
    stride_bytes: usize,
    buffers: [Vec<u8>; 2],
    back_index: usize,
    flip_count: u64,
    sync_start_count: u64,
    sync_end_count: u64,
}

impl HeadlessDisplay {
    /// Creates a double-buffered opaque-black headless surface.
    pub fn new(width: u32, height: u32) -> io::Result<Self> {
        let stride_bytes = (width as usize)
            .checked_mul(4)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "width overflow"))?;
        let byte_size = stride_bytes
            .checked_mul(height as usize)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "height overflow"))?;
        let mut b0 = vec![0u8; byte_size];
        for chunk in b0.as_chunks_mut::<4>().0 {
            chunk.copy_from_slice(&0xff00_0000_u32.to_le_bytes());
        }
        let b1 = b0.clone();
        Ok(Self {
            width,
            height,
            stride_bytes,
            buffers: [b0, b1],
            back_index: 0,
            flip_count: 0,
            sync_start_count: 0,
            sync_end_count: 0,
        })
    }

    /// Number of `begin_back_write` calls observed.
    pub fn sync_start_count(&self) -> u64 {
        self.sync_start_count
    }

    /// Number of `end_back_write_and_flip` or `abort_back_write` calls observed.
    pub fn sync_end_count(&self) -> u64 {
        self.sync_end_count
    }

    /// Index of the currently presented front buffer.
    pub fn front_index(&self) -> usize {
        self.back_index ^ 1
    }
}

impl DisplaySurface for HeadlessDisplay {
    fn width(&self) -> u32 {
        self.width
    }

    fn height(&self) -> u32 {
        self.height
    }

    fn stride_bytes(&self) -> usize {
        self.stride_bytes
    }

    fn back_index(&self) -> usize {
        self.back_index
    }

    fn begin_back_write(&mut self) -> io::Result<&mut [u8]> {
        self.sync_start_count += 1;
        Ok(&mut self.buffers[self.back_index][..])
    }

    fn end_back_write_and_flip(&mut self) -> io::Result<()> {
        self.sync_end_count += 1;
        self.back_index ^= 1;
        self.flip_count += 1;
        Ok(())
    }

    fn abort_back_write(&mut self) {
        self.sync_end_count += 1;
    }

    fn front_pixels(&self) -> Option<Vec<u32>> {
        let front = &self.buffers[self.front_index()];
        Some(
            front
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect(),
        )
    }

    fn flip_count(&self) -> u64 {
        self.flip_count
    }

    fn mirror_back_to_other(&mut self) -> io::Result<()> {
        let src_idx = self.back_index;
        let (first, second) = self.buffers.split_at_mut(1);
        if src_idx == 0 {
            second[0].copy_from_slice(&first[0]);
        } else {
            first[0].copy_from_slice(&second[0]);
        }
        Ok(())
    }
}

fn query_screen_size(disp_fd: RawFd, screen_id: u32) -> io::Result<(u32, u32)> {
    let mut args = [0 as libc::c_ulong; 4];
    args[0] = screen_id as libc::c_ulong;
    // SAFETY: `disp_fd` is a valid `/dev/disp` descriptor and `args` has 4 slots as expected.
    let w = unsafe { libc::ioctl(disp_fd, DISP_GET_SCN_WIDTH as _, args.as_mut_ptr()) };
    if w <= 0 {
        return Err(io::Error::other(format!("DISP_GET_SCN_WIDTH failed: {w}")));
    }
    // SAFETY: `disp_fd` is a valid `/dev/disp` descriptor and `args` has 4 slots as expected.
    let h = unsafe { libc::ioctl(disp_fd, DISP_GET_SCN_HEIGHT as _, args.as_mut_ptr()) };
    if h <= 0 {
        return Err(io::Error::other(format!("DISP_GET_SCN_HEIGHT failed: {h}")));
    }
    Ok((w as u32, h as u32))
}

fn pick_ion_heap(ion_fd: RawFd) -> (u32, String) {
    let mut q = IonHeapQuery::default();
    // SAFETY: `ion_fd` is a valid `/dev/ion` descriptor.
    let rc = unsafe { libc::ioctl(ion_fd, ION_IOC_HEAP_QUERY as _, &mut q) };
    if rc < 0 || q.cnt == 0 {
        return (0, "ion_system_heap(default)".to_string());
    }
    let mut heaps = vec![IonHeapData::default(); q.cnt as usize];
    q.heaps = heaps.as_mut_ptr() as usize as u64;
    // SAFETY: `heaps` stays alive and sized for `q.cnt` entries throughout the ioctl.
    let rc2 = unsafe { libc::ioctl(ion_fd, ION_IOC_HEAP_QUERY as _, &mut q) };
    if rc2 < 0 {
        return (0, "ion_system_heap(default)".to_string());
    }
    for heap in &heaps {
        if heap.heap_type == 0 {
            return (heap.heap_id, c_str_from_bytes(&heap.name));
        }
    }
    let first = heaps[0];
    (first.heap_id, c_str_from_bytes(&first.name))
}

fn c_str_from_bytes(buf: &[u8]) -> String {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

fn put_u32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn put_i32(buf: &mut [u8], off: usize, v: i32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn put_i64(buf: &mut [u8], off: usize, v: i64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

#[allow(clippy::too_many_arguments)]
fn set_layer_dmabuf(
    disp_fd: RawFd,
    screen_id: u32,
    channel: u32,
    layer_id: u32,
    zorder: u8,
    width: u32,
    height: u32,
    dmabuf_fd: RawFd,
) -> io::Result<()> {
    let mut cfg = [0u8; DISP_LAYER_CONFIG2_SIZE];

    // Exact 32-bit ARMv7 EABI offsets verified from T113 `/usr/lib/libsdk_disp.so`.
    put_u32(&mut cfg, 0x00, LAYER_MODE_BUFFER);
    cfg[0x04] = zorder;
    cfg[0x05] = ALPHA_MODE_GLOBAL;
    cfg[0x06] = 255;

    // info.screen_win = { x=0, y=0, width, height }
    put_i32(&mut cfg, 0x08, 0);
    put_i32(&mut cfg, 0x0c, 0);
    put_u32(&mut cfg, 0x10, width);
    put_u32(&mut cfg, 0x14, height);

    // info.fb.fd & size[0]
    put_i32(&mut cfg, 0x20, dmabuf_fd);
    put_u32(&mut cfg, 0x24, width);
    put_u32(&mut cfg, 0x28, height);
    // info.fb.format & color_space
    put_u32(&mut cfg, 0x48, DISP_FORMAT_ARGB_8888);
    put_u32(&mut cfg, 0x4c, DISP_BT601_F);

    // info.fb.crop (32.32 fixed-point)
    put_i64(&mut cfg, 0x58, 0);
    put_i64(&mut cfg, 0x60, 0);
    put_i64(&mut cfg, 0x68, (width as i64) << 32);
    put_i64(&mut cfg, 0x70, (height as i64) << 32);

    // enable, channel, layer_id
    cfg[0xe8] = 1;
    put_u32(&mut cfg, 0xec, channel);
    put_u32(&mut cfg, 0xf0, layer_id);

    let mut args = [0 as libc::c_ulong; 4];
    args[0] = screen_id as libc::c_ulong;
    args[1] = cfg.as_mut_ptr() as usize as libc::c_ulong;
    args[2] = 1;
    args[3] = 0;

    // SAFETY: `disp_fd` is a valid `/dev/disp` descriptor and `cfg` lives for the ioctl call.
    let rc = unsafe { libc::ioctl(disp_fd, DISP_LAYER_SET_CONFIG2 as _, args.as_mut_ptr()) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_layer_disabled(
    disp_fd: RawFd,
    screen_id: u32,
    channel: u32,
    layer_id: u32,
) -> io::Result<()> {
    let mut cfg = [0u8; DISP_LAYER_CONFIG2_SIZE];
    cfg[0xe8] = 0;
    put_u32(&mut cfg, 0xec, channel);
    put_u32(&mut cfg, 0xf0, layer_id);

    let mut args = [0 as libc::c_ulong; 4];
    args[0] = screen_id as libc::c_ulong;
    args[1] = cfg.as_mut_ptr() as usize as libc::c_ulong;
    args[2] = 1;
    args[3] = 0;

    // SAFETY: `disp_fd` is a valid `/dev/disp` descriptor and `cfg` lives for the ioctl call.
    let rc = unsafe { libc::ioctl(disp_fd, DISP_LAYER_SET_CONFIG2 as _, args.as_mut_ptr()) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_double_buffer_flips_and_seeds_cleanly() {
        let mut disp = HeadlessDisplay::new(4, 2).expect("headless init");
        assert_eq!(disp.back_index(), 0);
        assert_eq!(disp.flip_count(), 0);

        let seed: Vec<u8> = (0..8u32)
            .flat_map(|i| (0xff00_0000 | i).to_le_bytes())
            .collect();
        disp.seed_both_buffers(&seed).expect("seed both");
        assert_eq!(disp.flip_count(), 1);
        assert_eq!(disp.back_index(), 1);
        assert_eq!(disp.sync_start_count(), disp.sync_end_count());
        let front = disp.front_pixels().expect("front pixels");
        assert_eq!(front[0], 0xff00_0000);
        assert_eq!(front[7], 0xff00_0007);
    }
}
