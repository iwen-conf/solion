//! Compatibility re-export of compact bitmask cursor helpers.

pub use crate::damage::{
    CURSOR_HEIGHT, CURSOR_HOTSPOT_X, CURSOR_HOTSPOT_Y, CURSOR_WIDTH, SavedCursorPatch, cursor_rect,
    restore_patch, save_patch_and_draw,
};
