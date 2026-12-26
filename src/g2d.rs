//! Allwinner Sunxi `/dev/g2d` (G2D 2.0 / RCQ) DMA-BUF hardware 2D blitter and filler.
//!
//! Strictly opt-in/auto with safe zero-panic CPU fallback: if `/dev/g2d` is absent, disabled via
//! `SOLION_G2D=off`, or returns `ENOTTY`/`EINVAL`/`ENOSYS` twice consecutively, the engine
//! auto-disables itself, records a warning in [`crate::flight_log`], and lets the CPU SWAR/SIMD
//! path finish the operation cleanly.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

use crate::damage::Rect;
use crate::flight_log::{LogLevel, record_log};

pub const G2D_CMD_BITBLT_H: u32 = 0x55;
pub const G2D_CMD_FILLRECT_H: u32 = 0x56;
pub const G2D_FORMAT_ARGB8888: u32 = 0x00;
pub const G2D_BLT_NONE_H: u32 = 0x0000_0000;
pub const G2D_DEFAULT_MIN_PX: usize = 16_384;

/// Runtime G2D offload policy (`SOLION_G2D=auto|on|off`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum G2dMode {
    #[default]
    Auto,
    On,
    Off,
}

impl G2dMode {
    pub fn from_env() -> Self {
        let s = std::env::var("SOLION_G2D")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        match s.as_str() {
            "off" | "0" | "false" | "disable" => Self::Off,
            "on" | "1" | "true" | "force" => Self::On,
            _ => Self::Auto,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct G2dSize {
    pub width: u32,
    pub height: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct G2dCoor {
    pub x: i32,
    pub y: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct G2dRect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

/// Allwinner Linux 5.4 `g2d_image_enh` descriptor (`use_phy_addr = 0` selects DMA-BUF `fd`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct G2dImageEnh {
    pub bbuff: i32,
    pub color: u32,
    pub format: u32,
    pub laddr: [u32; 3],
    pub haddr: [u32; 3],
    pub width: u32,
    pub height: u32,
    pub align: [u32; 3],
    pub clip_rect: G2dRect,
    pub resize: G2dSize,
    pub coor: G2dCoor,
    pub gamut: u32,
    pub bpremul: i32,
    pub alpha: u8,
    pub mode: u32,
    pub fd: libc::c_int,
    pub use_phy_addr: u32,
}

/// Allwinner Linux 5.4 `g2d_fillrect_h` payload for `G2D_CMD_FILLRECT_H` (`0x56`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct G2dFillrectH {
    pub dst_image_h: G2dImageEnh,
}

/// Allwinner Linux 5.4 `g2d_blt_h` payload for `G2D_CMD_BITBLT_H` (`0x55`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct G2dBltH {
    pub flag_h: u32,
    pub src_image_h: G2dImageEnh,
    pub dst_image_h: G2dImageEnh,
}

/// Snapshot of runtime G2D offload counters.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct G2dStats {
    pub available: bool,
    pub blits: u64,
    pub fills: u64,
    pub fallbacks: u64,
}

/// Handle to `/dev/g2d` with automatic fallback on unsupported kernels or invalid ioctl ABI.
pub struct G2dEngine {
    file: File,
    min_px: usize,
    blits: AtomicU64,
    fills: AtomicU64,
    fallbacks: AtomicU64,
    consec_unsupported: AtomicU8,
    disabled: AtomicBool,
}

fn env_min_px() -> usize {
    std::env::var("SOLION_G2D_MIN_PX")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(G2D_DEFAULT_MIN_PX)
}

fn image_for_dmabuf(fd: RawFd, width: u32, height: u32, rect: Rect) -> G2dImageEnh {
    G2dImageEnh {
        bbuff: 1,
        color: 0,
        format: G2D_FORMAT_ARGB8888,
        laddr: [0; 3],
        haddr: [0; 3],
        width,
        height,
        align: [width, width, width],
        clip_rect: G2dRect {
            x: rect.x as i32,
            y: rect.y as i32,
            w: rect.width,
            h: rect.height,
        },
        resize: G2dSize {
            width: rect.width,
            height: rect.height,
        },
        coor: G2dCoor {
            x: rect.x as i32,
            y: rect.y as i32,
        },
        gamut: 0,
        bpremul: 0,
        alpha: 0xff,
        mode: 0,
        fd,
        use_phy_addr: 0,
    }
}

impl G2dEngine {
    /// Probes `/dev/g2d` honoring `SOLION_G2D` (`auto|on|off`) and `SOLION_G2D_MIN_PX`.
    pub fn probe_from_env() -> Option<Self> {
        let mode = G2dMode::from_env();
        if mode == G2dMode::Off {
            record_log(LogLevel::Info, "g2d", "disabled via SOLION_G2D=off");
            return None;
        }
        let min_px = env_min_px();
        match Self::open_path(Path::new("/dev/g2d"), min_px) {
            Ok(engine) => {
                record_log(
                    LogLevel::Info,
                    "g2d",
                    format!("opened /dev/g2d (mode={mode:?}, min_px={min_px})"),
                );
                Some(engine)
            }
            Err(err) => {
                let lvl = if mode == G2dMode::On {
                    LogLevel::Warn
                } else {
                    LogLevel::Debug
                };
                record_log(
                    lvl,
                    "g2d",
                    format!("/dev/g2d unavailable ({err}); using CPU SIMD/SWAR"),
                );
                None
            }
        }
    }

    pub fn open_path(path: &Path, min_px: usize) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC)
            .open(path)?;
        Ok(Self {
            file,
            min_px: min_px.max(1),
            blits: AtomicU64::new(0),
            fills: AtomicU64::new(0),
            fallbacks: AtomicU64::new(0),
            consec_unsupported: AtomicU8::new(0),
            disabled: AtomicBool::new(false),
        })
    }

    #[inline]
    pub fn is_available(&self) -> bool {
        !self.disabled.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn min_px(&self) -> usize {
        self.min_px
    }

    #[inline]
    pub fn should_offload(&self, rect: Rect) -> bool {
        self.is_available() && (rect.area() as usize) >= self.min_px
    }

    pub fn stats(&self) -> G2dStats {
        G2dStats {
            available: self.is_available(),
            blits: self.blits.load(Ordering::Relaxed),
            fills: self.fills.load(Ordering::Relaxed),
            fallbacks: self.fallbacks.load(Ordering::Relaxed),
        }
    }

    fn note_failure(&self, op: &str, err: &io::Error) {
        self.fallbacks.fetch_add(1, Ordering::Relaxed);
        let errno = err.raw_os_error();
        if matches!(errno, Some(libc::ENOTTY | libc::EINVAL | libc::ENOSYS)) {
            let n = self.consec_unsupported.fetch_add(1, Ordering::Relaxed) + 1;
            if n >= 2 && !self.disabled.swap(true, Ordering::Relaxed) {
                record_log(
                    LogLevel::Warn,
                    "g2d",
                    format!("{op} failed {n}x ({err}); auto-disabling /dev/g2d and using CPU"),
                );
            }
        } else {
            self.consec_unsupported.store(0, Ordering::Relaxed);
            record_log(
                LogLevel::Warn,
                "g2d",
                format!("{op} failed ({err}); falling back to CPU"),
            );
        }
    }

    /// Executes a hardware solid ARGB8888 rectangle fill into `dst_fd`.
    /// Returns `Ok(true)` if handled by G2D, `Ok(false)` if skipped/below threshold/disabled.
    pub fn fill_dmabuf_rect(
        &self,
        dst_fd: RawFd,
        surface_w: u32,
        surface_h: u32,
        rect: Rect,
        argb: u32,
    ) -> io::Result<bool> {
        if !self.should_offload(rect) {
            return Ok(false);
        }
        let mut dst = image_for_dmabuf(dst_fd, surface_w, surface_h, rect);
        dst.color = argb;
        let mut req = G2dFillrectH { dst_image_h: dst };
        let rc = unsafe {
            crate::disp2::ioctl_retry(self.file.as_raw_fd(), G2D_CMD_FILLRECT_H, &mut req)
        };
        if rc < 0 {
            let err = io::Error::last_os_error();
            self.note_failure("G2D_CMD_FILLRECT_H", &err);
            return Err(err);
        }
        self.consec_unsupported.store(0, Ordering::Relaxed);
        self.fills.fetch_add(1, Ordering::Relaxed);
        Ok(true)
    }

    /// Executes a hardware DMA-BUF to DMA-BUF rectangle copy between `src_fd` and `dst_fd`.
    /// Returns `Ok(true)` if handled by G2D, `Ok(false)` if skipped/below threshold/disabled.
    pub fn blit_dmabuf_rect(
        &self,
        src_fd: RawFd,
        dst_fd: RawFd,
        surface_w: u32,
        surface_h: u32,
        rect: Rect,
    ) -> io::Result<bool> {
        if !self.should_offload(rect) {
            return Ok(false);
        }
        let mut req = G2dBltH {
            flag_h: G2D_BLT_NONE_H,
            src_image_h: image_for_dmabuf(src_fd, surface_w, surface_h, rect),
            dst_image_h: image_for_dmabuf(dst_fd, surface_w, surface_h, rect),
        };
        let rc =
            unsafe { crate::disp2::ioctl_retry(self.file.as_raw_fd(), G2D_CMD_BITBLT_H, &mut req) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            self.note_failure("G2D_CMD_BITBLT_H", &err);
            return Err(err);
        }
        self.consec_unsupported.store(0, Ordering::Relaxed);
        self.blits.fetch_add(1, Ordering::Relaxed);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn g2d_abi_structs_are_aligned_and_use_dmabuf_mode() {
        assert_eq!(G2D_CMD_BITBLT_H, 0x55);
        assert_eq!(G2D_CMD_FILLRECT_H, 0x56);
        let img = image_for_dmabuf(7, 1024, 600, Rect::new(10, 20, 200, 120));
        assert_eq!(img.use_phy_addr, 0);
        assert_eq!(img.fd, 7);
        assert_eq!(img.format, G2D_FORMAT_ARGB8888);
        assert_eq!(
            img.clip_rect,
            G2dRect {
                x: 10,
                y: 20,
                w: 200,
                h: 120
            }
        );
        assert!(size_of::<G2dImageEnh>() >= 96);
        assert_eq!(size_of::<G2dFillrectH>(), size_of::<G2dImageEnh>());
        assert!(size_of::<G2dBltH>() >= 2 * size_of::<G2dImageEnh>() + 4);
    }

    #[test]
    fn g2d_fallback_disables_after_two_unsupported_ioctls() {
        let f = std::fs::File::open("/dev/null").expect("open /dev/null");
        let eng = G2dEngine {
            file: f,
            min_px: 1024,
            blits: AtomicU64::new(0),
            fills: AtomicU64::new(0),
            fallbacks: AtomicU64::new(0),
            consec_unsupported: AtomicU8::new(0),
            disabled: AtomicBool::new(false),
        };
        assert!(!eng.should_offload(Rect::new(0, 0, 16, 16)));
        assert!(eng.should_offload(Rect::new(0, 0, 64, 32)));
        assert!(
            !eng.blit_dmabuf_rect(1, 2, 64, 32, Rect::new(0, 0, 16, 16))
                .expect("below threshold")
        );
        // /dev/null returns ENOTTY for G2D ioctls; two consecutive ENOTTYs disable G2D.
        assert!(
            eng.blit_dmabuf_rect(1, 2, 64, 32, Rect::new(0, 0, 64, 32))
                .is_err()
        );
        assert!(eng.is_available());
        assert!(
            eng.fill_dmabuf_rect(2, 64, 32, Rect::new(0, 0, 64, 32), 0xff11_2233)
                .is_err()
        );
        assert!(!eng.is_available());
        assert_eq!(eng.stats().fallbacks, 2);
        assert!(
            !eng.blit_dmabuf_rect(1, 2, 64, 32, Rect::new(0, 0, 64, 32))
                .expect("disabled no-op")
        );
    }
}
