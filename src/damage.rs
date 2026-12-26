//! Zero-heap stack damage region (`<= 4` disjoint rects) & compact bitmask cursor.

use crate::pixel::PixelArgb8888;
use i_slint_core::api::PhysicalPosition;

pub const MAX_DAMAGE_RECTS: usize = 4;
pub const CURSOR_WIDTH: usize = 11;
pub const CURSOR_HEIGHT: usize = 11;
pub const CURSOR_HOTSPOT_X: i32 = 0;
pub const CURSOR_HOTSPOT_Y: i32 = 0;

const CURSOR_OUTLINE: [u16; CURSOR_HEIGHT] = [
    0x001, 0x003, 0x005, 0x009, 0x011, 0x021, 0x041, 0x079, 0x015, 0x02b, 0x030,
];
const CURSOR_FILL: [u16; CURSOR_HEIGHT] = [
    0x000, 0x000, 0x002, 0x006, 0x00e, 0x01e, 0x03e, 0x006, 0x00a, 0x010, 0x000,
];

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    #[inline(always)]
    pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    #[inline]
    pub fn clip_to_canvas(x: i32, y: i32, w: u32, h: u32, cw: u32, ch: u32) -> Option<Self> {
        if w == 0 || h == 0 || cw == 0 || ch == 0 {
            return None;
        }
        let (x0, y0) = (
            i64::from(x).clamp(0, i64::from(cw)),
            i64::from(y).clamp(0, i64::from(ch)),
        );
        let x1 = (i64::from(x) + i64::from(w)).clamp(0, i64::from(cw));
        let y1 = (i64::from(y) + i64::from(h)).clamp(0, i64::from(ch));
        (x0 < x1 && y0 < y1).then_some(Self::new(
            x0 as u32,
            y0 as u32,
            (x1 - x0) as u32,
            (y1 - y0) as u32,
        ))
    }

    #[inline(always)]
    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }
    #[inline(always)]
    pub const fn area(self) -> u64 {
        self.width as u64 * self.height as u64
    }

    #[inline(always)]
    pub fn union(self, o: Self) -> Self {
        if self.is_empty() {
            return o;
        }
        if o.is_empty() {
            return self;
        }
        let (x0, y0) = (self.x.min(o.x), self.y.min(o.y));
        let x1 = self
            .x
            .saturating_add(self.width)
            .max(o.x.saturating_add(o.width));
        let y1 = self
            .y
            .saturating_add(self.height)
            .max(o.y.saturating_add(o.height));
        Self::new(x0, y0, x1 - x0, y1 - y0)
    }

    #[inline(always)]
    fn joins(self, o: Self) -> bool {
        let (r0, r1) = (
            self.x.saturating_add(self.width),
            o.x.saturating_add(o.width),
        );
        let (b0, b1) = (
            self.y.saturating_add(self.height),
            o.y.saturating_add(o.height),
        );
        (self.x < r1 && o.x < r0 && self.y < b1 && o.y < b0)
            || (self.x == o.x && r0 == r1 && (self.y == b1 || b0 == o.y))
            || (self.y == o.y && b0 == b1 && (self.x == r1 || r0 == o.x))
    }
}

/// Zero-allocation stack-resident set of up to [`MAX_DAMAGE_RECTS`] disjoint dirty rectangles.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DamageRegion {
    rects: [Rect; MAX_DAMAGE_RECTS],
    count: usize,
}

impl Default for DamageRegion {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl DamageRegion {
    pub const EMPTY: Self = Self {
        rects: [Rect::new(0, 0, 0, 0); MAX_DAMAGE_RECTS],
        count: 0,
    };

    #[inline(always)]
    pub const fn full(width: u32, height: u32) -> Self {
        if width == 0 || height == 0 {
            return Self::EMPTY;
        }
        let mut r = Self::EMPTY;
        r.rects[0] = Rect::new(0, 0, width, height);
        r.count = 1;
        r
    }

    #[inline(always)]
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }
    #[inline(always)]
    pub const fn rect_count(&self) -> usize {
        self.count
    }
    #[inline(always)]
    pub fn clear(&mut self) {
        self.count = 0;
    }
    #[inline(always)]
    pub fn as_slice(&self) -> &[Rect] {
        &self.rects[..self.count]
    }

    pub fn add(&mut self, rect: Rect) {
        if rect.is_empty() {
            return;
        }
        let (mut merged, mut i) = (rect, 0);
        while i < self.count {
            if self.rects[i].joins(merged) {
                merged = self.rects[i].union(merged);
                self.remove(i);
                i = 0;
            } else {
                i += 1;
            }
        }
        if self.count < MAX_DAMAGE_RECTS {
            self.rects[self.count] = merged;
            self.count += 1;
            return;
        }
        let best = (0..self.count)
            .min_by_key(|&idx| {
                self.rects[idx]
                    .union(merged)
                    .area()
                    .saturating_sub(self.rects[idx].area())
            })
            .unwrap_or(0);
        let combined = self.rects[best].union(merged);
        self.remove(best);
        self.add(combined);
    }

    /// Copies disjoint dirty rectangles between surfaces with independent row strides.
    pub fn copy_between_surfaces(
        &self,
        src: &[PixelArgb8888],
        src_stride: usize,
        dst: &mut [PixelArgb8888],
        dst_stride: usize,
    ) -> usize {
        let mut px = 0usize;
        for &r in &self.rects[..self.count] {
            let (x, y, w, h) = (
                r.x as usize,
                r.y as usize,
                r.width as usize,
                r.height as usize,
            );
            if x == 0 && w == src_stride && dst_stride == src_stride {
                let (s, e) = (y * src_stride, (y + h) * src_stride);
                if e <= src.len() && e <= dst.len() {
                    dst[s..e].copy_from_slice(&src[s..e]);
                    px += h * src_stride;
                }
                continue;
            }
            for row in y..y + h {
                let (s0, d0) = (row * src_stride + x, row * dst_stride + x);
                if s0 + w <= src.len() && d0 + w <= dst.len() {
                    dst[d0..d0 + w].copy_from_slice(&src[s0..s0 + w]);
                    px += w;
                }
            }
        }
        px * 4
    }

    /// Copies all disjoint dirty rectangles from `src` to `dst`, returning copied byte count.
    pub fn copy_to_surface(
        &self,
        src: &[PixelArgb8888],
        src_w: u32,
        dst: &mut [PixelArgb8888],
        dst_stride: usize,
    ) -> usize {
        self.copy_between_surfaces(src, src_w as usize, dst, dst_stride)
    }

    /// Copies only changed leading/trailing sub-spans of dirty rows, returning copied bytes.
    pub fn diff_copy_to_surface(
        &self,
        src: &[PixelArgb8888],
        src_w: u32,
        dst: &mut [PixelArgb8888],
        dst_stride: usize,
    ) -> usize {
        let (sw, mut px) = (src_w as usize, 0usize);
        for &r in &self.rects[..self.count] {
            let (x, y, w, h) = (
                r.x as usize,
                r.y as usize,
                r.width as usize,
                r.height as usize,
            );
            for row in y..y + h {
                let (s0, d0) = (row * sw + x, row * dst_stride + x);
                if s0 + w > src.len() || d0 + w > dst.len() {
                    continue;
                }
                let (sr, dr) = (&src[s0..s0 + w], &mut dst[d0..d0 + w]);
                let Some(first) = sr.iter().zip(dr.iter()).position(|(a, b)| a != b) else {
                    continue;
                };
                let last = sr[first..]
                    .iter()
                    .zip(dr[first..].iter())
                    .rposition(|(a, b)| a != b)
                    .map_or(first, |p| first + p + 1);
                dr[first..last].copy_from_slice(&sr[first..last]);
                px += last - first;
            }
        }
        px * 4
    }

    #[inline(always)]
    fn remove(&mut self, i: usize) {
        self.rects.copy_within(i + 1..self.count, i);
        self.count -= 1;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedCursorPatch {
    pub rect: Rect,
    pixels: [PixelArgb8888; CURSOR_WIDTH * CURSOR_HEIGHT],
}

#[inline]
pub fn cursor_rect(pos: Option<PhysicalPosition>, width: u32, height: u32) -> Option<Rect> {
    let p = pos?;
    Rect::clip_to_canvas(
        p.x.saturating_sub(CURSOR_HOTSPOT_X),
        p.y.saturating_sub(CURSOR_HOTSPOT_Y),
        CURSOR_WIDTH as u32,
        CURSOR_HEIGHT as u32,
        width,
        height,
    )
}

pub fn save_patch_and_draw(
    buf: &mut [PixelArgb8888],
    stride: usize,
    width: u32,
    height: u32,
    pos: PhysicalPosition,
) -> Option<SavedCursorPatch> {
    let rect = cursor_rect(Some(pos), width, height)?;
    let (ox, oy) = (
        pos.x.saturating_sub(CURSOR_HOTSPOT_X),
        pos.y.saturating_sub(CURSOR_HOTSPOT_Y),
    );
    let mut pixels = [PixelArgb8888(0); CURSOR_WIDTH * CURSOR_HEIGHT];
    for row in 0..rect.height as usize {
        let (dy, by) = (
            rect.y as usize + row,
            (rect.y as i32 + row as i32 - oy) as usize,
        );
        for col in 0..rect.width as usize {
            let (dx, bx) = (
                rect.x as usize + col,
                (rect.x as i32 + col as i32 - ox) as usize,
            );
            let off = dy * stride + dx;
            if off >= buf.len() {
                continue;
            }
            pixels[row * CURSOR_WIDTH + col] = buf[off];
            let bit = 1u16 << bx;
            if (CURSOR_OUTLINE[by] & bit) != 0 {
                buf[off] = PixelArgb8888(0xff00_0000);
            } else if (CURSOR_FILL[by] & bit) != 0 {
                buf[off] = PixelArgb8888(0xffff_ffff);
            }
        }
    }
    Some(SavedCursorPatch { rect, pixels })
}

pub fn restore_patch(buf: &mut [PixelArgb8888], stride: usize, patch: &SavedCursorPatch) {
    let w = patch.rect.width as usize;
    for row in 0..patch.rect.height as usize {
        let (d0, s0) = (
            (patch.rect.y as usize + row) * stride + patch.rect.x as usize,
            row * CURSOR_WIDTH,
        );
        if d0 + w <= buf.len() {
            buf[d0..d0 + w].copy_from_slice(&patch.pixels[s0..s0 + w]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stack_region_merges_and_copies_disjointly_without_corrupting_padding() {
        let mut reg = DamageRegion::EMPTY;
        reg.add(Rect::new(0, 1, 10, 2));
        reg.add(Rect::new(0, 3, 10, 2));
        assert_eq!(reg.rect_count(), 1);
        let (w, h, stride) = (12u32, 8u32, 16usize);
        let src: Vec<_> = (0..(w * h) as usize)
            .map(|i| PixelArgb8888(0xff00_0000 | i as u32))
            .collect();
        let mut dst = vec![PixelArgb8888(0xffaa_55aa); stride * h as usize];
        let mut r2 = DamageRegion::EMPTY;
        for step in 0..200u32 {
            let (x, y) = ((step * 7) % w, (step * 5) % h);
            r2.add(Rect::new(x, y, 1 + (step % (w - x)), 1 + (step % (h - y))));
        }
        assert!(r2.rect_count() <= MAX_DAMAGE_RECTS);
        assert!(r2.copy_to_surface(&src, w, &mut dst, stride) > 0);
        for row in 0..h as usize {
            assert!(
                dst[row * stride + w as usize..(row + 1) * stride]
                    .iter()
                    .all(|p| p.0 == 0xffaa_55aa)
            );
        }

        // Verify diff_copy_to_surface trims unchanged spans and returns 0 when identical.
        let mut diff_dst = src.clone();
        let all = DamageRegion::full(w, h);
        assert_eq!(
            all.diff_copy_to_surface(&src, w, &mut diff_dst, w as usize),
            0
        );
        diff_dst[w as usize + 2] = PixelArgb8888(0xffee_0000);
        diff_dst[w as usize + 5] = PixelArgb8888(0xff00_ee00);
        assert_eq!(
            all.diff_copy_to_surface(&src, w, &mut diff_dst, w as usize),
            4 * 4
        );
        assert_eq!(diff_dst, src);

        // Verify copy_between_surfaces preserves independent row-pitch padding without skew.
        let mut p_src = vec![PixelArgb8888(0xff77_8899); stride * h as usize];
        for row in 0..h as usize {
            for col in 0..w as usize {
                p_src[row * stride + col] =
                    PixelArgb8888(0xff00_0000 | ((row as u32) << 8) | col as u32);
            }
        }
        let mut p_dst = vec![PixelArgb8888(0xffaa_55aa); stride * h as usize];
        let mut sub = DamageRegion::EMPTY;
        sub.add(Rect::new(2, 1, 6, 4));
        assert_eq!(
            sub.copy_between_surfaces(&p_src, stride, &mut p_dst, stride),
            6 * 4 * 4
        );
        assert_eq!(p_dst[stride + 2].0, 0xff00_0102);
        assert_eq!(p_dst[4 * stride + 7].0, 0xff00_0407);
        assert_eq!(p_dst[stride + w as usize].0, 0xffaa_55aa);
    }

    #[test]
    fn cursor_patch_round_trips_and_clips() {
        let mut buf: Vec<_> = (0..32 * 32)
            .map(|i| PixelArgb8888(0xff00_0000 | i))
            .collect();
        let orig = buf.clone();
        let patch =
            save_patch_and_draw(&mut buf, 32, 32, 32, PhysicalPosition::new(5, 6)).expect("draw");
        assert_ne!(buf, orig);
        restore_patch(&mut buf, 32, &patch);
        assert_eq!(buf, orig);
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
