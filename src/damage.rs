//! Dual-page row-interval dirty region tracking and coalesced copy planning.

use std::ops::Range;

/// Axis-aligned rectangle in physical pixels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Rect {
    /// Left coordinate in pixels.
    pub x: u32,
    /// Top coordinate in pixels.
    pub y: u32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

impl Rect {
    /// Creates a new rectangle.
    pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Validates that this rectangle is non-empty and fits within the canvas bounds.
    pub fn validate(self, canvas_width: u32, canvas_height: u32) -> Result<(), DamageError> {
        if self.width == 0 || self.height == 0 {
            return Err(DamageError::EmptyRect);
        }
        let right = self
            .x
            .checked_add(self.width)
            .ok_or(DamageError::ArithmeticOverflow)?;
        let bottom = self
            .y
            .checked_add(self.height)
            .ok_or(DamageError::ArithmeticOverflow)?;
        if right > canvas_width || bottom > canvas_height {
            return Err(DamageError::RectOutsideCanvas);
        }
        Ok(())
    }

    /// Clips a possibly negative-origin rectangle to `0..canvas_w` × `0..canvas_h`.
    pub fn clip_to_canvas(
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        canvas_w: u32,
        canvas_h: u32,
    ) -> Option<Self> {
        if w == 0 || h == 0 || canvas_w == 0 || canvas_h == 0 {
            return None;
        }
        let left = i64::from(x).max(0).min(i64::from(canvas_w));
        let top = i64::from(y).max(0).min(i64::from(canvas_h));
        let right = (i64::from(x) + i64::from(w))
            .max(0)
            .min(i64::from(canvas_w));
        let bottom = (i64::from(y) + i64::from(h))
            .max(0)
            .min(i64::from(canvas_h));
        if left >= right || top >= bottom {
            return None;
        }
        Some(Self::new(
            u32::try_from(left).ok()?,
            u32::try_from(top).ok()?,
            u32::try_from(right - left).ok()?,
            u32::try_from(bottom - top).ok()?,
        ))
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct RowDamage {
    start: u32,
    end: u32,
}

/// Per-row merged horizontal dirty intervals for one display page.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Damage {
    width: u32,
    height: u32,
    rows: Vec<RowDamage>,
    dirty_rect_count: usize,
}

impl Damage {
    /// Creates an empty damage tracker for a `width × height` surface.
    pub fn new(width: u32, height: u32) -> Result<Self, DamageError> {
        let row_count = usize::try_from(height).map_err(|_| DamageError::ArithmeticOverflow)?;
        let mut rows = Vec::new();
        rows.try_reserve_exact(row_count)
            .map_err(|_| DamageError::AllocationFailed)?;
        rows.resize(row_count, RowDamage::default());
        Ok(Self {
            width,
            height,
            rows,
            dirty_rect_count: 0,
        })
    }

    /// Creates a damage tracker pre-marked with the full surface.
    pub fn full(width: u32, height: u32) -> Result<Self, DamageError> {
        let mut damage = Self::new(width, height)?;
        damage.mark_full();
        Ok(damage)
    }

    /// Marks the entire surface as dirty without reallocating.
    pub fn mark_full(&mut self) {
        if self.width == 0 || self.height == 0 {
            self.clear();
            return;
        }
        for row in &mut self.rows {
            row.start = 0;
            row.end = self.width;
        }
        self.dirty_rect_count = 1;
    }

    /// Unions `rect` into the per-row intervals.
    pub fn add_rect(&mut self, rect: Rect) -> Result<(), DamageError> {
        rect.validate(self.width, self.height)?;
        let end_y = rect
            .y
            .checked_add(rect.height)
            .ok_or(DamageError::ArithmeticOverflow)?;
        let end_x = rect
            .x
            .checked_add(rect.width)
            .ok_or(DamageError::ArithmeticOverflow)?;
        for row in &mut self.rows[rect.y as usize..end_y as usize] {
            if row.start == row.end {
                row.start = rect.x;
                row.end = end_x;
            } else {
                row.start = row.start.min(rect.x);
                row.end = row.end.max(end_x);
            }
        }
        self.dirty_rect_count = self.dirty_rect_count.saturating_add(1);
        Ok(())
    }

    /// Returns `true` when no pixel is marked dirty.
    pub fn is_empty(&self) -> bool {
        self.dirty_rect_count == 0
    }

    /// Number of rectangles added since the last [`Self::clear`].
    pub fn dirty_rect_count(&self) -> usize {
        self.dirty_rect_count
    }

    /// Clears all dirty intervals in place.
    pub fn clear(&mut self) {
        if self.dirty_rect_count == 0 {
            return;
        }
        for row in &mut self.rows {
            *row = RowDamage::default();
        }
        self.dirty_rect_count = 0;
    }
}

/// One contiguous byte copy from the CPU render buffer to the target display buffer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CopyRange {
    /// Source byte range inside the packed CPU buffer.
    pub source: Range<usize>,
    /// Destination byte range inside the target display buffer.
    pub target: Range<usize>,
}

/// Coalesced list of byte ranges covering a [`Damage`] state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CopyPlan {
    /// Ordered, non-overlapping copy ranges.
    pub ranges: Vec<CopyRange>,
    /// Total number of bytes copied across all ranges.
    pub bytes: usize,
}

/// Builds a validated, contiguous-range-coalesced copy plan for a page update.
///
/// Adjacent full-width rows (when `stride_bytes == width * bytes_per_pixel`) merge into
/// a single burst `CopyRange`, while narrower partial updates copy only the dirty spans.
pub fn build_copy_plan(
    damage: &Damage,
    width: u32,
    height: u32,
    bytes_per_pixel: usize,
    stride_bytes: usize,
    map_len: usize,
    cpu_len: usize,
) -> Result<CopyPlan, DamageError> {
    if damage.width != width || damage.height != height {
        return Err(DamageError::CanvasMismatch);
    }
    if width == 0 || height == 0 || bytes_per_pixel == 0 {
        return Err(DamageError::InvalidLayout);
    }

    let width_usize = usize::try_from(width).map_err(|_| DamageError::ArithmeticOverflow)?;
    let height_usize = usize::try_from(height).map_err(|_| DamageError::ArithmeticOverflow)?;
    let packed_stride = width_usize
        .checked_mul(bytes_per_pixel)
        .ok_or(DamageError::ArithmeticOverflow)?;
    if stride_bytes < packed_stride {
        return Err(DamageError::StrideTooSmall);
    }

    let packed_page_size = packed_stride
        .checked_mul(height_usize)
        .ok_or(DamageError::ArithmeticOverflow)?;
    if cpu_len < packed_page_size {
        return Err(DamageError::CpuBufferTooSmall);
    }

    let mapped_page_size = stride_bytes
        .checked_mul(height_usize)
        .ok_or(DamageError::ArithmeticOverflow)?;
    if mapped_page_size > map_len {
        return Err(DamageError::MappedPageTooSmall);
    }

    let mut ranges: Vec<CopyRange> = Vec::new();
    let mut bytes = 0usize;
    for (y, row) in damage.rows.iter().enumerate() {
        if row.start == row.end {
            continue;
        }
        if row.end > width || row.start >= row.end {
            return Err(DamageError::InvalidRow);
        }

        let start_px = usize::try_from(row.start).map_err(|_| DamageError::ArithmeticOverflow)?;
        let span_px =
            usize::try_from(row.end - row.start).map_err(|_| DamageError::ArithmeticOverflow)?;
        let x_bytes = start_px
            .checked_mul(bytes_per_pixel)
            .ok_or(DamageError::ArithmeticOverflow)?;
        let copy_len = span_px
            .checked_mul(bytes_per_pixel)
            .ok_or(DamageError::ArithmeticOverflow)?;

        let source_start = y
            .checked_mul(packed_stride)
            .and_then(|off| off.checked_add(x_bytes))
            .ok_or(DamageError::ArithmeticOverflow)?;
        let source_end = source_start
            .checked_add(copy_len)
            .ok_or(DamageError::ArithmeticOverflow)?;
        if source_end > cpu_len {
            return Err(DamageError::CpuBufferTooSmall);
        }

        let target_start = y
            .checked_mul(stride_bytes)
            .and_then(|off| off.checked_add(x_bytes))
            .ok_or(DamageError::ArithmeticOverflow)?;
        let target_end = target_start
            .checked_add(copy_len)
            .ok_or(DamageError::ArithmeticOverflow)?;
        if target_end > mapped_page_size || target_end > map_len {
            return Err(DamageError::MappedPageTooSmall);
        }

        bytes = bytes
            .checked_add(copy_len)
            .ok_or(DamageError::ArithmeticOverflow)?;

        if let Some(prev) = ranges.last_mut()
            && prev.source.end == source_start
            && prev.target.end == target_start
        {
            prev.source.end = source_end;
            prev.target.end = target_end;
            continue;
        }

        ranges.push(CopyRange {
            source: source_start..source_end,
            target: target_start..target_end,
        });
    }

    Ok(CopyPlan { ranges, bytes })
}

/// Errors produced when validating damage rectangles or building copy plans.
#[derive(Debug, thiserror::Error, Eq, PartialEq)]
pub enum DamageError {
    /// Rectangle has zero width or zero height.
    #[error("damage rectangle is empty")]
    EmptyRect,
    /// Rectangle extends beyond canvas boundaries.
    #[error("damage rectangle is outside the canvas")]
    RectOutsideCanvas,
    /// Stored row interval is invalid.
    #[error("damage row is invalid")]
    InvalidRow,
    /// Damage dimensions do not match the target surface.
    #[error("damage canvas does not match the current surface")]
    CanvasMismatch,
    /// Zero width, height, or bytes-per-pixel.
    #[error("surface layout is invalid")]
    InvalidLayout,
    /// Target stride is smaller than a packed row.
    #[error("surface stride is smaller than the packed row")]
    StrideTooSmall,
    /// Source CPU buffer is smaller than the packed image.
    #[error("CPU render buffer is too small")]
    CpuBufferTooSmall,
    /// Destination buffer is smaller than the strided image.
    #[error("mapped display page is too small")]
    MappedPageTooSmall,
    /// Integer overflow while computing byte offsets.
    #[error("damage arithmetic overflow")]
    ArithmeticOverflow,
    /// Allocation failure when resizing the row vector.
    #[error("damage allocation failed")]
    AllocationFailed,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_each_row_and_tracks_empty_state() {
        let mut damage = Damage::new(20, 4).expect("valid dimensions");
        assert!(damage.is_empty());
        damage
            .add_rect(Rect::new(2, 1, 4, 2))
            .expect("valid rectangle");
        damage
            .add_rect(Rect::new(8, 2, 3, 1))
            .expect("valid rectangle");
        assert!(!damage.is_empty());
        assert_eq!(damage.dirty_rect_count(), 2);
        assert_eq!(damage.rows[0], RowDamage::default());
        assert_eq!(damage.rows[1], RowDamage { start: 2, end: 6 });
        assert_eq!(damage.rows[2], RowDamage { start: 2, end: 11 });
        assert_eq!(damage.rows[3], RowDamage::default());

        damage.clear();
        assert!(damage.is_empty());
        assert_eq!(damage.dirty_rect_count(), 0);
        let plan = build_copy_plan(&damage, 20, 4, 4, 80, 320, 320).expect("empty plan");
        assert!(plan.ranges.is_empty());
        assert_eq!(plan.bytes, 0);
    }

    #[test]
    fn coalesces_full_width_contiguous_rows_into_one_range() {
        let mut damage = Damage::new(16, 8).expect("valid dimensions");
        damage
            .add_rect(Rect::new(0, 2, 16, 4))
            .expect("full-width band");
        let plan = build_copy_plan(&damage, 16, 8, 4, 64, 512, 512).expect("valid plan");
        assert_eq!(plan.ranges.len(), 1);
        assert_eq!(plan.ranges[0].source, 128..384);
        assert_eq!(plan.ranges[0].target, 128..384);
        assert_eq!(plan.bytes, 256);

        let mut narrow = Damage::new(16, 8).expect("valid dimensions");
        narrow.add_rect(Rect::new(3, 2, 5, 3)).expect("narrow rect");
        let narrow_plan = build_copy_plan(&narrow, 16, 8, 4, 64, 512, 512).expect("narrow plan");
        assert_eq!(narrow_plan.ranges.len(), 3);
        assert_eq!(narrow_plan.bytes, 3 * 5 * 4);
    }

    #[test]
    fn rejects_invalid_layouts_and_clips_negative_rects() {
        let damage = Damage::full(4, 2).expect("valid damage");
        assert_eq!(
            build_copy_plan(&damage, 4, 2, 4, 15, 32, 32).unwrap_err(),
            DamageError::StrideTooSmall
        );
        assert_eq!(
            build_copy_plan(&damage, 4, 2, 4, 16, 30, 32).unwrap_err(),
            DamageError::MappedPageTooSmall
        );
        assert_eq!(
            Rect::clip_to_canvas(-3, -4, 11, 11, 100, 100),
            Some(Rect::new(0, 0, 8, 7))
        );
        assert_eq!(Rect::clip_to_canvas(100, 50, 11, 11, 100, 100), None);
    }

    #[test]
    fn randomized_two_page_sequence_matches_full_reference() {
        const WIDTH: u32 = 17;
        const HEIGHT: u32 = 11;
        const BPP: usize = 4;
        const STRIDE: usize = WIDTH as usize * BPP + 8;
        const PAGE_SIZE: usize = STRIDE * HEIGHT as usize;
        const PACKED_SIZE: usize = WIDTH as usize * HEIGHT as usize * BPP;
        const GUARD: u8 = 0xa5;

        let mut cpu = vec![0u8; PACKED_SIZE];
        let mut pages = vec![vec![GUARD; PAGE_SIZE]; 2];
        let mut damages = [
            Damage::full(WIDTH, HEIGHT).expect("valid damage"),
            Damage::full(WIDTH, HEIGHT).expect("valid damage"),
        ];

        for page in 0..2 {
            let plan = build_copy_plan(
                &damages[page],
                WIDTH,
                HEIGHT,
                BPP,
                STRIDE,
                PAGE_SIZE,
                cpu.len(),
            )
            .expect("initial plan");
            for range in &plan.ranges {
                pages[page][range.target.clone()].copy_from_slice(&cpu[range.source.clone()]);
            }
            damages[page].clear();
        }

        let mut seed = 0x9e37_79b9_u32;
        for step in 0..1000 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let x = seed % WIDTH;
            seed = seed.rotate_left(7);
            let y = seed % HEIGHT;
            seed = seed.rotate_left(11);
            let rect_w = 1 + seed % (WIDTH - x);
            seed = seed.rotate_left(13);
            let rect_h = 1 + seed % (HEIGHT - y);
            let rect = Rect::new(x, y, rect_w, rect_h);
            let marker = (step as u8).wrapping_add(1);

            for row in y..y + rect_h {
                for col in x..x + rect_w {
                    let off = (row as usize * WIDTH as usize + col as usize) * BPP;
                    cpu[off..off + BPP].fill(marker);
                }
            }
            for dmg in &mut damages {
                dmg.add_rect(rect).expect("valid rect");
            }

            let target = step % 2;
            let plan = build_copy_plan(
                &damages[target],
                WIDTH,
                HEIGHT,
                BPP,
                STRIDE,
                PAGE_SIZE,
                cpu.len(),
            )
            .expect("random plan");
            for range in &plan.ranges {
                pages[target][range.target.clone()].copy_from_slice(&cpu[range.source.clone()]);
            }
            damages[target].clear();

            for row in 0..HEIGHT as usize {
                let dst_start = row * STRIDE;
                let dst_end = dst_start + WIDTH as usize * BPP;
                let src_start = row * WIDTH as usize * BPP;
                assert_eq!(
                    &pages[target][dst_start..dst_end],
                    &cpu[src_start..src_start + WIDTH as usize * BPP],
                    "page {target} mismatch at step {step} row {row}"
                );
                assert!(
                    pages[target][dst_end..(row + 1) * STRIDE]
                        .iter()
                        .all(|&b| b == GUARD),
                    "padding corrupted at step {step} row {row}"
                );
            }
        }
    }
}
