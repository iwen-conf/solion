//! **Solion** — Universal embedded Linux 5.x / Allwinner T113 & A133 display, zero-copy
//! compositor, demand-gated hardware VSync, bidirectional DMA-BUF coherency, rolling P50/P95/Max
//! telemetry, decoupled async data pipeline, SWAR/SIMD 2D raster, and pure-`libc` `evdev` engine.
//!
//! Framework-agnostic core (`default-features = false`) with decoupled first-class adapters for:
//! - **`Mygo`** (zero-CGO `purego` C-ABI via `solion-capi` / `bindings/mygo`)
//! - **`Slint =1.19.1`** (`feature = "slint"`, enabled by default)
//! - **Custom Rust / Tokio / C / C++ / Zig UIs** via [`FrameComposer`], [`Canvas2d`],
//!   [`SolionRunner`], [`pipeline`], and [`capi`].

use thiserror::Error;

#[cfg(feature = "capi")]
pub mod capi;
pub mod cursor;
pub mod damage;
pub mod disp2;
pub mod error;
pub mod input;
pub mod linux_backends;
pub mod pipeline;
pub mod pixel;
pub mod platform;
pub mod scheduler;
pub mod window;

pub use damage::{DamageRegion, LogicalPoint, Point, Rect};
pub use disp2::{
    Disp2Config, Disp2Display, Disp2Info, DisplayBackend, DisplaySurface, HeadlessDisplay,
    VsyncMode, open_display, parse_sunxi_vsync_uevent,
};
pub use input::{
    InputConfig, InputEvent, InputManager, KeyCode, PointerButton, PointerSource, RawInputEvent,
    TouchCalibration, TouchMotionFilter, pointer_held,
};
pub use linux_backends::{DrmDumbDisplay, FbFormat, LinuxFbFallbackDisplay};
pub use pipeline::{
    AsyncFetcher, AsyncResult, AsyncWorkerRx, CoalescingWaker, DataHub, DataPipe, FetcherClient,
    PipeReader, PipeWriter, async_request_channel, data_pipe,
};
pub use pixel::{
    Canvas2d, PixelArgb8888, PremulColor, Rotation, bgra_word_to_argb, blend_span_premul,
    blit_alpha_row, div255, rgba_word_to_argb, swar_blend_premultiplied, swar_mix,
};
pub use platform::{SolionConfig, SolionRunner, SolionWaker};
pub use scheduler::{FramePacer, VsyncHysteresis, wait_fds};
pub use window::{
    FrameComposer, FrameTelemetry, LatencyStats, PresentMode, TelemetrySnapshot, last_telemetry,
};

#[cfg(feature = "slint")]
pub use i_slint_renderer_software::RenderingRotation;
#[cfg(feature = "slint")]
pub use pixel::SolionPixelBuffer;
#[cfg(feature = "slint")]
pub use platform::{SolionPlatform, SolionPlatformBuilder};
#[cfg(feature = "slint")]
pub use window::SolionWindowAdapter;

#[derive(Debug, Error)]
pub enum Error {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Sunxi Disp2/ION error: {0}")]
    Disp2(String),
    #[cfg(feature = "slint")]
    #[error("Slint platform error: {0}")]
    SlintPlatform(#[from] i_slint_core::api::PlatformError),
    #[cfg(feature = "slint")]
    #[error("Failed to install Slint platform: {0}")]
    SetPlatform(#[from] i_slint_core::platform::SetPlatformError),
    #[error("Solion backend error: {0}")]
    Other(String),
}

#[cfg(feature = "slint")]
impl From<Error> for i_slint_core::api::PlatformError {
    fn from(value: Error) -> Self {
        match value {
            Error::SlintPlatform(err) => err,
            other => i_slint_core::api::PlatformError::Other(other.to_string()),
        }
    }
}

/// Initializes Solion with default Allwinner T113 settings and installs it as Slint's platform.
#[cfg(feature = "slint")]
pub fn init() -> Result<(), Error> {
    i_slint_core::platform::set_platform(Box::new(SolionPlatform::new()?))?;
    Ok(())
}
