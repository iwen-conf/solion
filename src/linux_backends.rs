//! Generic Linux 5.x fallback display surfaces: pure-`libc` DRM/KMS dumb buffers & `/dev/fb*`.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;

use memmap2::{MmapMut, MmapOptions};

use crate::damage::{self, DamageRegion, SavedCursorPatch};
use crate::disp2::{DisplaySurface, ioctl_retry, open_rw};
use crate::pixel::PixelArgb8888;

const DRM_IOCTL_SET_MASTER: u32 = 0x641e;
const DRM_IOCTL_MODE_GETRESOURCES: u32 = 0xc040_64a0;
const DRM_IOCTL_MODE_GETCONNECTOR: u32 = 0xc050_64a7;
const DRM_IOCTL_MODE_GETENCODER: u32 = 0xc014_64a6;
const DRM_IOCTL_MODE_SETCRTC: u32 = 0xc068_64a2;
const DRM_IOCTL_MODE_CREATE_DUMB: u32 = 0xc020_64b2;
const DRM_IOCTL_MODE_MAP_DUMB: u32 = 0xc010_64b3;
const DRM_IOCTL_MODE_DESTROY_DUMB: u32 = 0xc004_64b4;
const DRM_IOCTL_MODE_ADDFB: u32 = 0xc01c_64ae;
const DRM_IOCTL_MODE_RMFB: u32 = 0xc004_64af;
const DRM_IOCTL_WAIT_VBLANK: u32 = 0xc018_643a;

const FBIOGET_VSCREENINFO: u32 = 0x4600;
const FBIO_WAITFORVSYNC: u32 = 0x4004_4620;

#[repr(C)]
#[derive(Default)]
struct DrmWaitVblank {
    request_type: u32,
    request_seq: u32,
    request_signal: u64,
    reply_sec: u32,
    reply_usec: u32,
    reply_seq: u32,
}
const FBIOGET_FSCREENINFO: u32 = 0x4602;
const FBIOPAN_DISPLAY: u32 = 0x4606;

#[repr(C)]
#[derive(Default)]
struct DrmCardRes {
    fb_id_ptr: u64,
    crtc_id_ptr: u64,
    conn_id_ptr: u64,
    enc_id_ptr: u64,
    count_fbs: u32,
    count_crtcs: u32,
    count_conns: u32,
    count_encs: u32,
    min_w: u32,
    max_w: u32,
    min_h: u32,
    max_h: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DrmModeInfo {
    clock: u32,
    hdisplay: u16,
    hsync_start: u16,
    hsync_end: u16,
    htotal: u16,
    hskew: u16,
    vdisplay: u16,
    vsync_start: u16,
    vsync_end: u16,
    vtotal: u16,
    vscan: u16,
    vrefresh: u32,
    flags: u32,
    mtype: u32,
    name: [u8; 32],
}

#[repr(C)]
#[derive(Default)]
struct DrmConnector {
    encoders_ptr: u64,
    modes_ptr: u64,
    props_ptr: u64,
    prop_values_ptr: u64,
    count_modes: u32,
    count_props: u32,
    count_encoders: u32,
    encoder_id: u32,
    connector_id: u32,
    connector_type: u32,
    connector_type_id: u32,
    connection: u32,
    mm_width: u32,
    mm_height: u32,
    subpixel: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Default)]
struct DrmEncoder {
    encoder_id: u32,
    encoder_type: u32,
    crtc_id: u32,
    possible_crtcs: u32,
    possible_clones: u32,
}

#[repr(C)]
#[derive(Default)]
struct DrmCrtc {
    set_connectors_ptr: u64,
    count_connectors: u32,
    crtc_id: u32,
    fb_id: u32,
    x: u32,
    y: u32,
    gamma_size: u32,
    mode_valid: u32,
    mode: DrmModeInfo,
}

#[repr(C)]
#[derive(Default)]
struct DrmCreateDumb {
    height: u32,
    width: u32,
    bpp: u32,
    flags: u32,
    handle: u32,
    pitch: u32,
    size: u64,
}

#[repr(C)]
#[derive(Default)]
struct DrmMapDumb {
    handle: u32,
    pad: u32,
    offset: u64,
}

#[repr(C)]
#[derive(Default)]
struct DrmFbCmd {
    fb_id: u32,
    width: u32,
    height: u32,
    pitch: u32,
    bpp: u32,
    depth: u32,
    handle: u32,
}

struct DumbBuf {
    fb_id: u32,
    handle: u32,
    mmap: MmapMut,
    len_px: usize,
}

impl DumbBuf {
    fn alloc(drm: &File, w: u32, h: u32) -> io::Result<(Self, usize)> {
        let fd = drm.as_raw_fd();
        let mut cd = DrmCreateDumb {
            height: h,
            width: w,
            bpp: 32,
            ..Default::default()
        };
        if unsafe { ioctl_retry(fd, DRM_IOCTL_MODE_CREATE_DUMB, &mut cd) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut fb = DrmFbCmd {
            width: w,
            height: h,
            pitch: cd.pitch,
            bpp: 32,
            depth: 24,
            handle: cd.handle,
            fb_id: 0,
        };
        if unsafe { ioctl_retry(fd, DRM_IOCTL_MODE_ADDFB, &mut fb) } < 0 {
            let err = io::Error::last_os_error();
            let mut hdl = cd.handle;
            let _ = unsafe { ioctl_retry(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut hdl) };
            return Err(err);
        }
        let mut mp = DrmMapDumb {
            handle: cd.handle,
            ..Default::default()
        };
        if unsafe { ioctl_retry(fd, DRM_IOCTL_MODE_MAP_DUMB, &mut mp) } < 0 {
            let err = io::Error::last_os_error();
            let (mut fid, mut hdl) = (fb.fb_id, cd.handle);
            let _ = unsafe { ioctl_retry(fd, DRM_IOCTL_MODE_RMFB, &mut fid) };
            let _ = unsafe { ioctl_retry(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut hdl) };
            return Err(err);
        }
        let map_len = cd.size as usize;
        let mmap = unsafe {
            MmapOptions::new()
                .offset(mp.offset)
                .len(map_len)
                .map_mut(drm)
        }?;
        if !(mmap.as_ptr() as usize).is_multiple_of(align_of::<PixelArgb8888>())
            || !cd.pitch.is_multiple_of(4)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "DRM dumb buffer alignment/pitch",
            ));
        }
        let stride_px = (cd.pitch / 4) as usize;
        let len_px = stride_px
            .checked_mul(h as usize)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "DRM size overflow"))?;
        Ok((
            Self {
                fb_id: fb.fb_id,
                handle: cd.handle,
                mmap,
                len_px,
            },
            stride_px,
        ))
    }

    fn px(&mut self) -> &mut [PixelArgb8888] {
        unsafe { std::slice::from_raw_parts_mut(self.mmap.as_mut_ptr().cast(), self.len_px) }
    }
}

/// Pure-`libc` Linux DRM/KMS dumb-buffer double-buffered display (zero `libdrm`, zero `/dev/fb0`).
pub struct DrmDumbDisplay {
    file: File,
    bufs: [DumbBuf; 2],
    back: usize,
    width: u32,
    height: u32,
    stride_px: usize,
    crtc_id: u32,
    conn_id: u32,
    mode: DrmModeInfo,
    flips: u64,
}

impl DrmDumbDisplay {
    pub fn open_auto() -> io::Result<Self> {
        if let Ok(p) = std::env::var("SLINT_DRM_CARD")
            && !p.is_empty()
        {
            return Self::open_path(Path::new(&p));
        }
        let mut last_err = io::Error::new(io::ErrorKind::NotFound, "no DRM card found");
        for idx in 0..4u8 {
            let p = format!("/dev/dri/card{idx}");
            match Self::open_path(Path::new(&p)) {
                Ok(d) => return Ok(d),
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    pub fn open_path(path: &Path) -> io::Result<Self> {
        let file = open_rw(path)?;
        let fd = file.as_raw_fd();
        let _ = unsafe { ioctl_retry::<u8>(fd, DRM_IOCTL_SET_MASTER, std::ptr::null_mut()) };
        let (crtc_id, conn_id, mode) = find_drm_output(fd)?;
        let (w, h) = (u32::from(mode.hdisplay), u32::from(mode.vdisplay));
        if w == 0 || h == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "DRM mode 0x0"));
        }
        let (mut b0, s0) = DumbBuf::alloc(&file, w, h)?;
        let (mut b1, s1) = DumbBuf::alloc(&file, w, h)?;
        if s0 != s1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "DRM stride mismatch",
            ));
        }
        b0.px().fill(PixelArgb8888(0xff00_0000));
        b1.px().fill(PixelArgb8888(0xff00_0000));
        Ok(Self {
            file,
            bufs: [b0, b1],
            back: 0,
            width: w,
            height: h,
            stride_px: s0,
            crtc_id,
            conn_id,
            mode,
            flips: 0,
        })
    }
}

fn find_drm_output(fd: std::os::fd::RawFd) -> io::Result<(u32, u32, DrmModeInfo)> {
    let mut res = DrmCardRes::default();
    if unsafe { ioctl_retry(fd, DRM_IOCTL_MODE_GETRESOURCES, &mut res) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut crtcs = vec![0u32; res.count_crtcs as usize];
    let mut conns = vec![0u32; res.count_conns as usize];
    let mut encs = vec![0u32; res.count_encs as usize];
    let mut fbs = vec![0u32; res.count_fbs as usize];
    res.crtc_id_ptr = crtcs.as_mut_ptr() as usize as u64;
    res.conn_id_ptr = conns.as_mut_ptr() as usize as u64;
    res.enc_id_ptr = encs.as_mut_ptr() as usize as u64;
    res.fb_id_ptr = fbs.as_mut_ptr() as usize as u64;
    if unsafe { ioctl_retry(fd, DRM_IOCTL_MODE_GETRESOURCES, &mut res) } < 0 {
        return Err(io::Error::last_os_error());
    }
    for &cid in &conns {
        let mut c = DrmConnector {
            connector_id: cid,
            ..Default::default()
        };
        if unsafe { ioctl_retry(fd, DRM_IOCTL_MODE_GETCONNECTOR, &mut c) } < 0 {
            continue;
        }
        if c.connection != 1 || c.count_modes == 0 {
            continue;
        }
        let mut modes = vec![DrmModeInfo::default(); c.count_modes as usize];
        let mut c_encs = vec![0u32; c.count_encoders as usize];
        c.modes_ptr = modes.as_mut_ptr() as usize as u64;
        c.encoders_ptr = c_encs.as_mut_ptr() as usize as u64;
        if unsafe { ioctl_retry(fd, DRM_IOCTL_MODE_GETCONNECTOR, &mut c) } < 0 {
            continue;
        }
        let mode = modes
            .iter()
            .copied()
            .find(|m| (m.mtype & 0x08) != 0)
            .unwrap_or(modes[0]);
        let mut crtc_id = 0u32;
        if c.encoder_id != 0 {
            let mut e = DrmEncoder {
                encoder_id: c.encoder_id,
                ..Default::default()
            };
            if unsafe { ioctl_retry(fd, DRM_IOCTL_MODE_GETENCODER, &mut e) } >= 0 {
                crtc_id = e.crtc_id;
            }
        }
        if crtc_id == 0 {
            for &eid in &c_encs {
                let mut e = DrmEncoder {
                    encoder_id: eid,
                    ..Default::default()
                };
                if unsafe { ioctl_retry(fd, DRM_IOCTL_MODE_GETENCODER, &mut e) } >= 0
                    && let Some((_, &id)) = crtcs
                        .iter()
                        .enumerate()
                        .find(|(i, _)| (e.possible_crtcs & (1 << i)) != 0)
                {
                    crtc_id = id;
                    break;
                }
            }
        }
        if crtc_id != 0 {
            return Ok((crtc_id, cid, mode));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "no connected DRM connector/CRTC",
    ))
}

impl DisplaySurface for DrmDumbDisplay {
    fn backend_name(&self) -> &'static str {
        "drm"
    }
    fn width(&self) -> u32 {
        self.width
    }
    fn height(&self) -> u32 {
        self.height
    }
    fn stride_pixels(&self) -> usize {
        self.stride_px
    }
    fn back_index(&self) -> usize {
        self.back
    }
    fn flip_count(&self) -> u64 {
        self.flips
    }
    fn front_pixels(&self) -> Option<Vec<u32>> {
        let front = &self.bufs[self.back ^ 1];
        let (w, h, s) = (self.width as usize, self.height as usize, self.stride_px);
        let src = unsafe {
            std::slice::from_raw_parts(front.mmap.as_ptr().cast::<PixelArgb8888>(), s * h)
        };
        let mut out = Vec::with_capacity(w * h);
        for y in 0..h {
            out.extend(src[y * s..y * s + w].iter().map(|p| p.0));
        }
        Some(out)
    }
    fn set_vsync_active(&mut self, active: bool) {
        if active {
            let mut vbl = DrmWaitVblank {
                request_type: 1, // _DRM_VBLANK_RELATIVE
                request_seq: 1,
                ..Default::default()
            };
            let _ = unsafe { ioctl_retry(self.file.as_raw_fd(), DRM_IOCTL_WAIT_VBLANK, &mut vbl) };
        }
    }
    fn abort_back_write(&mut self) {}
    fn begin_back_write(&mut self) -> io::Result<&mut [PixelArgb8888]> {
        Ok(self.bufs[self.back].px())
    }

    fn end_back_write_and_flip(&mut self) -> io::Result<()> {
        let conn = [self.conn_id];
        let mut crtc = DrmCrtc {
            set_connectors_ptr: conn.as_ptr() as usize as u64,
            count_connectors: 1,
            crtc_id: self.crtc_id,
            fb_id: self.bufs[self.back].fb_id,
            mode_valid: 1,
            mode: self.mode,
            ..Default::default()
        };
        if unsafe { ioctl_retry(self.file.as_raw_fd(), DRM_IOCTL_MODE_SETCRTC, &mut crtc) } < 0 {
            return Err(io::Error::last_os_error());
        }
        self.back ^= 1;
        self.flips += 1;
        Ok(())
    }

    fn mirror_back_to_other(&mut self) -> io::Result<()> {
        let [a, b] = &mut self.bufs;
        if self.back == 0 {
            b.mmap.copy_from_slice(&a.mmap);
        } else {
            a.mmap.copy_from_slice(&b.mmap);
        }
        Ok(())
    }

    fn sync_from_front(
        &mut self,
        region: &DamageRegion,
        front_patch: Option<&SavedCursorPatch>,
    ) -> io::Result<usize> {
        let s = self.stride_px;
        let [a, b] = &mut self.bufs;
        let (front, back) = if self.back == 0 { (b, a) } else { (a, b) };
        let bytes = region.copy_between_surfaces(front.px(), s, back.px(), s);
        if let Some(p) = front_patch {
            damage::restore_patch(back.px(), s, p);
        }
        Ok(bytes)
    }
}

impl Drop for DrmDumbDisplay {
    fn drop(&mut self) {
        let fd = self.file.as_raw_fd();
        for b in &self.bufs {
            let (mut fid, mut hdl) = (b.fb_id, b.handle);
            let _ = unsafe { ioctl_retry(fd, DRM_IOCTL_MODE_RMFB, &mut fid) };
            let _ = unsafe { ioctl_retry(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut hdl) };
        }
    }
}

#[repr(C)]
#[derive(Default)]
struct FbBitfield {
    offset: u32,
    length: u32,
    msb_right: u32,
}

#[repr(C)]
struct FbFixInfo {
    id: [u8; 16],
    smem_start: libc::c_ulong,
    smem_len: u32,
    fb_type: u32,
    type_aux: u32,
    visual: u32,
    xpanstep: u16,
    ypanstep: u16,
    ywrapstep: u16,
    line_length: u32,
    mmio_start: libc::c_ulong,
    mmio_len: u32,
    accel: u32,
    capabilities: u16,
    reserved: [u16; 2],
}

#[repr(C)]
#[derive(Default)]
struct FbVarInfo {
    xres: u32,
    yres: u32,
    xres_virtual: u32,
    yres_virtual: u32,
    xoffset: u32,
    yoffset: u32,
    bits_per_pixel: u32,
    grayscale: u32,
    red: FbBitfield,
    green: FbBitfield,
    blue: FbBitfield,
    transp: FbBitfield,
    rest: [u32; 22],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FbFormat {
    Argb8888,
    Abgr8888,
    Rgb888,
    Bgr888,
    Rgb565,
    Bgr565,
    Bitfields {
        bpp: u8,
        r: (u32, u32),
        g: (u32, u32),
        b: (u32, u32),
    },
}

impl FbFormat {
    fn detect(bpp: u32, r: &FbBitfield, g: &FbBitfield, b: &FbBitfield) -> io::Result<Self> {
        Ok(match (bpp, r.offset, g.offset, b.offset) {
            (32, 16, 8, 0) => Self::Argb8888,
            (32, 0, 8, 16) => Self::Abgr8888,
            (24, 16, 8, 0) => Self::Rgb888,
            (24, 0, 8, 16) => Self::Bgr888,
            (16, 11, 5, 0) => Self::Rgb565,
            (16, 0, 5, 11) => Self::Bgr565,
            (16 | 24 | 32, _, _, _) => Self::Bitfields {
                bpp: bpp as u8,
                r: (r.offset, r.length),
                g: (g.offset, g.length),
                b: (b.offset, b.length),
            },
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!("unsupported fbdev bpp={bpp}"),
                ));
            }
        })
    }

    pub fn write_pixel(self, px: u32, dst: &mut [u8]) {
        let (r, g, b) = (((px >> 16) & 0xff), ((px >> 8) & 0xff), px & 0xff);
        match self {
            Self::Argb8888 if dst.len() >= 4 => dst[..4].copy_from_slice(&px.to_le_bytes()),
            Self::Abgr8888 if dst.len() >= 4 => {
                dst[..4].copy_from_slice(&[r as u8, g as u8, b as u8, 0xff])
            }
            Self::Rgb888 if dst.len() >= 3 => {
                dst[..3].copy_from_slice(&[b as u8, g as u8, r as u8])
            }
            Self::Bgr888 if dst.len() >= 3 => {
                dst[..3].copy_from_slice(&[r as u8, g as u8, b as u8])
            }
            Self::Rgb565 if dst.len() >= 2 => {
                let v = (((r >> 3) << 11) | ((g >> 2) << 5) | (b >> 3)) as u16;
                dst[..2].copy_from_slice(&v.to_le_bytes());
            }
            Self::Bgr565 if dst.len() >= 2 => {
                let v = (((b >> 3) << 11) | ((g >> 2) << 5) | (r >> 3)) as u16;
                dst[..2].copy_from_slice(&v.to_le_bytes());
            }
            Self::Bitfields {
                bpp,
                r: rf,
                g: gf,
                b: bf,
            } => {
                let ch = |v: u32, (off, len): (u32, u32)| {
                    if len == 0 {
                        0
                    } else {
                        (v >> (8 - len.min(8))) << off
                    }
                };
                let packed = ch(r, rf) | ch(g, gf) | ch(b, bf);
                let n = (bpp / 8) as usize;
                if dst.len() >= n {
                    dst[..n].copy_from_slice(&packed.to_le_bytes()[..n]);
                }
            }
            _ => {}
        }
    }

    fn bpp_bytes(self) -> usize {
        match self {
            Self::Argb8888 | Self::Abgr8888 => 4,
            Self::Rgb888 | Self::Bgr888 => 3,
            Self::Rgb565 | Self::Bgr565 => 2,
            Self::Bitfields { bpp, .. } => (bpp / 8) as usize,
        }
    }
}

/// Generic `/dev/fb*` fallback supporting 32/24/16-bpp (RGB565/BGR/ABGR) and `FBIOPAN_DISPLAY`.
pub struct LinuxFbFallbackDisplay {
    file: File,
    mmap: MmapMut,
    var: FbVarInfo,
    width: u32,
    height: u32,
    line_bytes: usize,
    fmt: FbFormat,
    double_paged: bool,
    shadow: Vec<PixelArgb8888>,
    back: usize,
    flips: u64,
}

impl LinuxFbFallbackDisplay {
    pub fn open_auto() -> io::Result<Self> {
        let p = std::env::var("SLINT_FBDEV_PATH").unwrap_or_else(|_| "/dev/fb0".into());
        Self::open_path(Path::new(&p))
    }

    pub fn open_path(path: &Path) -> io::Result<Self> {
        let file = open_rw(path)?;
        let fd = file.as_raw_fd();
        let mut fix: FbFixInfo = unsafe { std::mem::zeroed() };
        let mut var = FbVarInfo::default();
        if unsafe { ioctl_retry(fd, FBIOGET_FSCREENINFO, &mut fix) } < 0
            || unsafe { ioctl_retry(fd, FBIOGET_VSCREENINFO, &mut var) } < 0
        {
            return Err(io::Error::last_os_error());
        }
        let fmt = FbFormat::detect(var.bits_per_pixel, &var.red, &var.green, &var.blue)?;
        let (w, h, line_bytes) = (var.xres, var.yres, fix.line_length as usize);
        let mmap = unsafe { MmapOptions::new().len(fix.smem_len as usize).map_mut(&file) }?;
        let double_paged = fmt == FbFormat::Argb8888
            && var.yres_virtual >= h.saturating_mul(2)
            && line_bytes.is_multiple_of(4)
            && (mmap.as_ptr() as usize).is_multiple_of(4);
        let shadow = if double_paged {
            Vec::new()
        } else {
            vec![PixelArgb8888(0xff00_0000); (w as usize) * (h as usize)]
        };
        Ok(Self {
            file,
            mmap,
            var,
            width: w,
            height: h,
            line_bytes,
            fmt,
            double_paged,
            shadow,
            back: 0,
            flips: 0,
        })
    }

    fn page_offset(&self, page: usize) -> usize {
        if self.double_paged && page == 1 {
            self.height as usize * self.line_bytes
        } else {
            0
        }
    }
}

impl DisplaySurface for LinuxFbFallbackDisplay {
    fn backend_name(&self) -> &'static str {
        "fbdev"
    }
    fn width(&self) -> u32 {
        self.width
    }
    fn height(&self) -> u32 {
        self.height
    }
    fn stride_pixels(&self) -> usize {
        if self.double_paged {
            self.line_bytes / 4
        } else {
            self.width as usize
        }
    }
    fn back_index(&self) -> usize {
        self.back
    }
    fn flip_count(&self) -> u64 {
        self.flips
    }
    fn front_pixels(&self) -> Option<Vec<u32>> {
        if self.double_paged {
            let s = self.line_bytes / 4;
            let (w, h) = (self.width as usize, self.height as usize);
            let f_off = self.page_offset(self.back ^ 1);
            let src = unsafe {
                std::slice::from_raw_parts(
                    self.mmap.as_ptr().add(f_off).cast::<PixelArgb8888>(),
                    s * h,
                )
            };
            let mut out = Vec::with_capacity(w * h);
            for y in 0..h {
                out.extend(src[y * s..y * s + w].iter().map(|p| p.0));
            }
            Some(out)
        } else {
            Some(self.shadow.iter().map(|p| p.0).collect())
        }
    }
    fn set_vsync_active(&mut self, active: bool) {
        if active && self.double_paged {
            let mut dummy: u32 = 0;
            let _ = unsafe { ioctl_retry(self.file.as_raw_fd(), FBIO_WAITFORVSYNC, &mut dummy) };
        }
    }
    fn abort_back_write(&mut self) {}

    fn begin_back_write(&mut self) -> io::Result<&mut [PixelArgb8888]> {
        if self.double_paged {
            let off = self.page_offset(self.back);
            let len = (self.line_bytes / 4) * self.height as usize;
            let ptr = unsafe { self.mmap.as_mut_ptr().add(off).cast::<PixelArgb8888>() };
            Ok(unsafe { std::slice::from_raw_parts_mut(ptr, len) })
        } else {
            Ok(&mut self.shadow)
        }
    }

    fn end_back_write_and_flip(&mut self) -> io::Result<()> {
        if self.double_paged {
            self.var.yoffset = if self.back == 1 { self.height } else { 0 };
            if unsafe { ioctl_retry(self.file.as_raw_fd(), FBIOPAN_DISPLAY, &mut self.var) } < 0 {
                return Err(io::Error::last_os_error());
            }
            self.back ^= 1;
        } else if self.fmt == FbFormat::Argb8888 && self.line_bytes == self.width as usize * 4 {
            let bytes = unsafe {
                std::slice::from_raw_parts(self.shadow.as_ptr().cast::<u8>(), self.shadow.len() * 4)
            };
            let n = bytes.len().min(self.mmap.len());
            self.mmap[..n].copy_from_slice(&bytes[..n]);
        } else {
            let bpp = self.fmt.bpp_bytes();
            for y in 0..self.height as usize {
                let (s0, d0) = (y * self.width as usize, y * self.line_bytes);
                for x in 0..self.width as usize {
                    let off = d0 + x * bpp;
                    if off + bpp <= self.mmap.len() {
                        self.fmt
                            .write_pixel(self.shadow[s0 + x].0, &mut self.mmap[off..off + bpp]);
                    }
                }
            }
        }
        self.flips += 1;
        Ok(())
    }

    fn mirror_back_to_other(&mut self) -> io::Result<()> {
        if self.double_paged {
            let len = self.height as usize * self.line_bytes;
            let (src, dst) = (self.page_offset(self.back), self.page_offset(self.back ^ 1));
            self.mmap.copy_within(src..src + len, dst);
        }
        Ok(())
    }

    fn sync_from_front(
        &mut self,
        region: &DamageRegion,
        front_patch: Option<&SavedCursorPatch>,
    ) -> io::Result<usize> {
        if !self.double_paged {
            return Ok(0);
        }
        let s = self.line_bytes / 4;
        let len = s * self.height as usize;
        let (f_off, b_off) = (self.page_offset(self.back ^ 1), self.page_offset(self.back));
        let (front, back) = unsafe {
            let base = self.mmap.as_mut_ptr();
            (
                std::slice::from_raw_parts(base.add(f_off).cast::<PixelArgb8888>(), len),
                std::slice::from_raw_parts_mut(base.add(b_off).cast::<PixelArgb8888>(), len),
            )
        };
        let bytes = region.copy_between_surfaces(front, s, back, s);
        if let Some(p) = front_patch {
            damage::restore_patch(back, s, p);
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fbdev_pixel_packing_rgb565_bgr888_abgr8888() {
        let px = 0xfff8_8040u32; // R=0xf8, G=0x80, B=0x40
        let mut b2 = [0u8; 2];
        FbFormat::Rgb565.write_pixel(px, &mut b2);
        assert_eq!(u16::from_le_bytes(b2), (0x1f << 11) | (0x20 << 5) | 0x08);
        let mut b3 = [0u8; 3];
        FbFormat::Bgr888.write_pixel(px, &mut b3);
        assert_eq!(b3, [0xf8, 0x80, 0x40]);
        let mut b4 = [0u8; 4];
        FbFormat::Abgr8888.write_pixel(px, &mut b4);
        assert_eq!(b4, [0xf8, 0x80, 0x40, 0xff]);
    }
}
