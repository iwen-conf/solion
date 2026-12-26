//! Optional 11x11 software mouse cursor with patch save/restore support.
//!
//! Only drawn when a relative mouse device is attached and cursor display is enabled;
//! pure touchscreen devices leave the frame untouched.

use crate::damage::Rect;
use i_slint_core::api::PhysicalPosition;

/// Software cursor bitmap width in pixels.
pub const CURSOR_WIDTH: usize = 11;
/// Software cursor bitmap height in pixels.
pub const CURSOR_HEIGHT: usize = 11;
/// Hotspot X offset inside the cursor bitmap.
pub const CURSOR_HOTSPOT_X: i32 = 0;
/// Hotspot Y offset inside the cursor bitmap.
pub const CURSOR_HOTSPOT_Y: i32 = 0;

// 0 = transparent, 1 = black outline, 2 = white fill.
const CURSOR_BITMAP: [[u8; CURSOR_WIDTH]; CURSOR_HEIGHT] = [
    [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    [1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    [1, 2, 1, 0, 0, 0, 0, 0, 0, 0, 0],
    [1, 2, 2, 1, 0, 0, 0, 0, 0, 0, 0],
    [1, 2, 2, 2, 1, 0, 0, 0, 0, 0, 0],
    [1, 2, 2, 2, 2, 1, 0, 0, 0, 0, 0],
    [1, 2, 2, 2, 2, 2, 1, 0, 0, 0, 0],
    [1, 2, 2, 1, 1, 1, 1, 0, 0, 0, 0],
    [1, 2, 1, 2, 1, 0, 0, 0, 0, 0, 0],
    [1, 1, 0, 1, 2, 1, 0, 0, 0, 0, 0],
    [0, 0, 0, 0, 1, 1, 0, 0, 0, 0, 0],
];

const OUTLINE_ARGB: u32 = 0xff00_0000;
const FILL_ARGB: u32 = 0xffff_ffff;

/// Saved background pixels underneath a drawn software cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedCursorPatch {
    /// Clipped screen rectangle covered by the saved patch.
    pub rect: Rect,
    pixels: [u32; CURSOR_WIDTH * CURSOR_HEIGHT],
}

/// Computes the clipped canvas rectangle that a cursor at `pos` covers.
pub fn cursor_rect(pos: Option<PhysicalPosition>, width: u32, height: u32) -> Option<Rect> {
    let pos = pos?;
    Rect::clip_to_canvas(
        pos.x.saturating_sub(CURSOR_HOTSPOT_X),
        pos.y.saturating_sub(CURSOR_HOTSPOT_Y),
        CURSOR_WIDTH as u32,
        CURSOR_HEIGHT as u32,
        width,
        height,
    )
}

/// Saves the underlying pixels into a [`SavedCursorPatch`] and draws the cursor.
pub fn save_patch_and_draw(
    buf: &mut [u8],
    stride_bytes: usize,
    width: u32,
    height: u32,
    pos: PhysicalPosition,
) -> Option<SavedCursorPatch> {
    let rect = cursor_rect(Some(pos), width, height)?;
    let origin_x = pos.x.saturating_sub(CURSOR_HOTSPOT_X);
    let origin_y = pos.y.saturating_sub(CURSOR_HOTSPOT_Y);

    let mut pixels = [0u32; CURSOR_WIDTH * CURSOR_HEIGHT];
    let rw = rect.width as usize;
    let rh = rect.height as usize;

    for row in 0..rh {
        let dst_y = rect.y as usize + row;
        let bmp_y = (dst_y as i32 - origin_y) as usize;
        for col in 0..rw {
            let dst_x = rect.x as usize + col;
            let bmp_x = (dst_x as i32 - origin_x) as usize;
            let off = dst_y * stride_bytes + dst_x * 4;
            if off + 4 > buf.len() {
                continue;
            }
            let saved = u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
            pixels[row * CURSOR_WIDTH + col] = saved;

            let color = match CURSOR_BITMAP[bmp_y][bmp_x] {
                1 => OUTLINE_ARGB,
                2 => FILL_ARGB,
                _ => continue,
            };
            buf[off..off + 4].copy_from_slice(&color.to_le_bytes());
        }
    }

    Some(SavedCursorPatch { rect, pixels })
}

/// Restores previously saved background pixels into `buf`.
pub fn restore_patch(buf: &mut [u8], stride_bytes: usize, patch: &SavedCursorPatch) {
    let rw = patch.rect.width as usize;
    let rh = patch.rect.height as usize;
    for row in 0..rh {
        let dst_y = patch.rect.y as usize + row;
        for col in 0..rw {
            let dst_x = patch.rect.x as usize + col;
            let off = dst_y * stride_bytes + dst_x * 4;
            if off + 4 > buf.len() {
                continue;
            }
            let saved = patch.pixels[row * CURSOR_WIDTH + col];
            buf[off..off + 4].copy_from_slice(&saved.to_le_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_draw_and_restore_round_trips_exact_pixels() {
        let (w, h) = (32u32, 32u32);
        let stride = w as usize * 4;
        let mut buf = vec![0u8; stride * h as usize];
        for i in 0..(w * h) as usize {
            let px = 0xff00_0000 | ((i as u32) << 4) | 0x33;
            buf[i * 4..i * 4 + 4].copy_from_slice(&px.to_le_bytes());
        }
        let original = buf.clone();

        let patch =
            save_patch_and_draw(&mut buf, stride, w, h, PhysicalPosition::new(5, 6)).expect("draw");
        assert_ne!(buf, original);
        assert_eq!(patch.rect, Rect::new(5, 6, 11, 11));

        restore_patch(&mut buf, stride, &patch);
        assert_eq!(buf, original);
    }

    #[test]
    fn cursor_is_clipped_at_screen_edges() {
        assert_eq!(
            cursor_rect(Some(PhysicalPosition::new(1023, 599)), 1024, 600),
            Some(Rect::new(1023, 599, 1, 1))
        );
        assert_eq!(
            cursor_rect(Some(PhysicalPosition::new(1024, 600)), 1024, 600),
            None
        );
    }
}
