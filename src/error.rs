//! Unified error type for the Solion Slint backend.

use i_slint_core::api::PlatformError;
use thiserror::Error;

/// Errors returned by Solion display, damage tracking, input, or Slint integration.
#[derive(Debug, Error)]
pub enum Error {
    /// Underlying OS / device I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Sunxi Disp2 or ION ioctl / initialization error.
    #[error("Sunxi Disp2/ION error: {0}")]
    Disp2(String),

    /// Dirty region tracking or copy-plan validation error.
    #[error("Damage tracking error: {0}")]
    Damage(#[from] crate::damage::DamageError),

    /// Error propagated from Slint core platform APIs.
    #[error("Slint platform error: {0}")]
    SlintPlatform(#[from] PlatformError),

    /// Error returned when another Slint platform backend is already installed.
    #[error("Failed to install Slint platform: {0}")]
    SetPlatform(#[from] i_slint_core::platform::SetPlatformError),

    /// General backend error.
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
