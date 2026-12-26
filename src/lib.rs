//! **Solion** — Sunxi Disp2 + ION DMA-BUF platform backend for Slint.
//!
//! Designed for Allwinner T113 (Linux 5.4, DE2) without `/dev/fb0` (`linuxfb`),
//! `/dev/tty*`, or C build dependencies (`bindgen`/`cc`/`xkbcommon`).
//!
//! Combines:
//! - Direct Sunxi Disp2 (`/dev/disp`) + ION (`/dev/ion`) cached DMA-BUF double buffering;
//! - CPUI-style SWAR branchless premultiplied `ARGB8888` pixel blending ([`PixelArgb8888`]);
//! - Dual presentation modes ([`PresentMode::ShadowDirty`] and [`PresentMode::DirectDmaBuf`]);
//! - Pure-`libc` non-blocking `evdev` touch/mouse input with `c_ulong` 32-bit ARM ABI safety.

pub mod cursor;
pub mod damage;
pub mod disp2;
pub mod error;
pub mod input;
pub mod pixel;
pub mod platform;
pub(crate) mod scheduler;
pub mod window;

pub use disp2::{Disp2Config, Disp2Display, Disp2Info, DisplaySurface, HeadlessDisplay};
pub use error::Error;
pub use input::{InputConfig, TouchCalibration, pointer_held};
pub use pixel::PixelArgb8888;
pub use platform::{SolionPlatform, SolionPlatformBuilder};
pub use window::{FrameTelemetry, PresentMode, SolionWindowAdapter, last_telemetry};

/// Initializes Solion with default Allwinner T113 settings and installs it as the Slint platform.
///
/// Opens `/dev/ion` and `/dev/disp` only (zero `/dev/fb0`, zero `/dev/tty*`, zero `ctrlc` hijack).
pub fn init() -> Result<(), Error> {
    let platform = SolionPlatform::new()?;
    i_slint_core::platform::set_platform(Box::new(platform))?;
    Ok(())
}
