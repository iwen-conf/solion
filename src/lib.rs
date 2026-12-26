//! **Solion** — Sunxi Disp2 + ION DMA-BUF platform backend for Slint (`zero linuxfb`).
//!
//! Direct `/dev/disp` + `/dev/ion` cached DMA-BUF double buffering, `TargetPixelBuffer` fast
//! paths, 8-wide AVX2 / 4-wide SWAR blending, zero-heap stack damage regions, phase-locked
//! 60 Hz pacing, and pure-`libc` evdev input.

use i_slint_core::api::PlatformError;
use i_slint_core::platform::SetPlatformError;
use thiserror::Error;

pub mod cursor;
pub mod damage;
pub mod disp2;
pub mod error;
pub mod input;
pub mod linux_backends;
pub mod pixel;
pub mod platform;
mod scheduler;
pub mod window;

pub use disp2::{
    Disp2Config, Disp2Display, Disp2Info, DisplayBackend, DisplaySurface, HeadlessDisplay,
    open_display,
};
pub use i_slint_renderer_software::RenderingRotation;
pub use input::{InputConfig, RawInputEvent, TouchCalibration, pointer_held};
pub use linux_backends::{DrmDumbDisplay, FbFormat, LinuxFbFallbackDisplay};
pub use pixel::{PixelArgb8888, SolionPixelBuffer, div255, swar_blend_premultiplied, swar_mix};
pub use platform::{SolionPlatform, SolionPlatformBuilder};
pub use window::{FrameTelemetry, PresentMode, SolionWindowAdapter, last_telemetry};

#[derive(Debug, Error)]
pub enum Error {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Sunxi Disp2/ION error: {0}")]
    Disp2(String),
    #[error("Slint platform error: {0}")]
    SlintPlatform(#[from] PlatformError),
    #[error("Failed to install Slint platform: {0}")]
    SetPlatform(#[from] SetPlatformError),
    #[error("Solion backend error: {0}")]
    Other(String),
}

impl From<Error> for PlatformError {
    fn from(value: Error) -> Self {
        match value {
            Error::SlintPlatform(err) => err,
            other => PlatformError::Other(other.to_string()),
        }
    }
}

/// Initializes Solion with default Allwinner T113 settings and installs it as Slint's platform.
pub fn init() -> Result<(), Error> {
    i_slint_core::platform::set_platform(Box::new(SolionPlatform::new()?))?;
    Ok(())
}
