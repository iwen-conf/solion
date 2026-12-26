//! Zero-heap stack damage region (`<= 4` disjoint rects), diff upload, & compact bitmask cursor.

use crate::pixel::{PixelArgb8888, bgra_word_to_argb, rgba_word_to_argb};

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

/// Framework-agnostic physical pixel coordinate.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

impl Point {
    #[inline(always)]
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }
}

/// Framework-agnostic logical coordinate.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LogicalPoint {
    pub x: f32,
    pub y: f32,
}

impl LogicalPoint {
    #[inline(always)]
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }
}

#[cfg(feature = "slint")]
impl From<i_slint_core::api::PhysicalPosition> for Point {
    #[inline(always)]
    fn from(p: i_slint_core::api::PhysicalPosition) -> Self {
        Self { x: p.x, y: p.y }
    }
}

#[cfg(feature = "slint")]
impl From<Point> for i_slint_core::api::PhysicalPosition {
    #[inline(always)]
    fn from(p: Point) -> Self {
        Self::new(p.x, p.y)
    }
}

#[cfg(feature = "slint")]
impl From<i_slint_core::api::LogicalPosition> for LogicalPoint {
    #[inline(always)]
    fn from(p: i_slint_core::api::LogicalPosition) -> Self {
        Self { x: p.x, y: p.y }
    }
}

#[cfg(feature = "slint")]
impl From<LogicalPoint> for i_slint_core::api::LogicalPosition {
    #[inline(always)]
    fn from(p: LogicalPoint) -> Self {
        Self::new(p.x, p.y)
    }
}

#[repr(C)]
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
    /// Uses 8-pixel prefix/suffix skips to keep clean cache lines untouched.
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
                let (sc, _) = sr.as_chunks::<8>();
                let (dc, _) = dr.as_chunks::<8>();
                let mut lead = 0usize;
                for (a, b) in sc.iter().zip(dc.iter()) {
                    if a == b {
                        lead += 8;
                    } else {
                        break;
                    }
                }
                let Some(rel_first) = sr[lead..]
                    .iter()
                    .zip(dr[lead..].iter())
                    .position(|(a, b)| a != b)
                else {
                    continue;
                };
                let first = lead + rel_first;
                let mut tail_end = w;
                while tail_end - first >= 8 {
                    let s_pos = tail_end - 8;
                    if sr[s_pos..tail_end] == dr[s_pos..tail_end] {
                        tail_end -= 8;
                    } else {
                        break;
                    }
                }
                let last = sr[first..tail_end]
                    .iter()
                    .zip(dr[first..tail_end].iter())
                    .rposition(|(a, b)| a != b)
                    .map_or(first, |p| first + p + 1);
                dr[first..last].copy_from_slice(&sr[first..last]);
                px += last - first;
            }
        }
        px * 4
    }

    /// Diff-uploads premultiplied BGRA bytes (`[B, G, R, A]`, Mygo `raster.Image` /
    /// `DamageSurface` layout) into opaque `0xffRRGGBB` `dst` pixels, skipping unchanged spans.
    pub fn diff_copy_bgra_bytes(
        &self,
        src: &[u8],
        src_stride_bytes: usize,
        dst: &mut [PixelArgb8888],
        dst_stride_px: usize,
    ) -> (DamageRegion, usize) {
        self.diff_copy_packed_bytes(src, src_stride_bytes, dst, dst_stride_px, false)
    }

    /// Diff-uploads RGBA bytes (`[R, G, B, A]`, Mygo `*image.RGBA` layout) into opaque
    /// `0xffRRGGBB` `dst` pixels with AVX2/SWAR channel swizzle, skipping unchanged spans.
    pub fn diff_copy_rgba_bytes(
        &self,
        src: &[u8],
        src_stride_bytes: usize,
        dst: &mut [PixelArgb8888],
        dst_stride_px: usize,
    ) -> (DamageRegion, usize) {
        self.diff_copy_packed_bytes(src, src_stride_bytes, dst, dst_stride_px, true)
    }

    fn diff_copy_packed_bytes(
        &self,
        src: &[u8],
        src_stride_bytes: usize,
        dst: &mut [PixelArgb8888],
        dst_stride_px: usize,
        is_rgba: bool,
    ) -> (DamageRegion, usize) {
        let (mut actual, mut px) = (DamageRegion::EMPTY, 0usize);
        for &r in &self.rects[..self.count] {
            let (x, y, w, h) = (
                r.x as usize,
                r.y as usize,
                r.width as usize,
                r.height as usize,
            );
            let row_bytes = w.saturating_mul(4);
            let x_bytes = x.saturating_mul(4);
            let area = w.saturating_mul(h);
            if area >= crate::parallel::MIN_PARALLEL_PIXELS && crate::parallel::worker_count() > 1 {
                let src_ptr = src.as_ptr() as usize;
                let src_len = src.len();
                let dst_ptr = dst.as_mut_ptr() as usize;
                let dst_len = dst.len();
                let slots = [
                    std::sync::Mutex::new((DamageRegion::EMPTY, 0usize)),
                    std::sync::Mutex::new((DamageRegion::EMPTY, 0usize)),
                    std::sync::Mutex::new((DamageRegion::EMPTY, 0usize)),
                    std::sync::Mutex::new((DamageRegion::EMPTY, 0usize)),
                    std::sync::Mutex::new((DamageRegion::EMPTY, 0usize)),
                    std::sync::Mutex::new((DamageRegion::EMPTY, 0usize)),
                    std::sync::Mutex::new((DamageRegion::EMPTY, 0usize)),
                    std::sync::Mutex::new((DamageRegion::EMPTY, 0usize)),
                ];
                crate::parallel::par_for_row_bands(h, area, |band_idx, r0, r1| {
                    let mut local_reg = DamageRegion::EMPTY;
                    let mut local_px = 0usize;
                    let mut band: Option<(u32, u32, u32, u32)> = None;
                    for rel in r0..r1 {
                        let row = y + rel;
                        let Some(s0) = row
                            .checked_mul(src_stride_bytes)
                            .and_then(|v| v.checked_add(x_bytes))
                        else {
                            continue;
                        };
                        let Some(d0) = row
                            .checked_mul(dst_stride_px)
                            .and_then(|v| v.checked_add(x))
                        else {
                            continue;
                        };
                        if s0.saturating_add(row_bytes) > src_len || d0.saturating_add(w) > dst_len
                        {
                            continue;
                        }
                        let srow = unsafe {
                            core::slice::from_raw_parts((src_ptr as *const u8).add(s0), row_bytes)
                        };
                        let drow = unsafe {
                            core::slice::from_raw_parts_mut(
                                (dst_ptr as *mut PixelArgb8888).add(d0),
                                w,
                            )
                        };
                        let span = if is_rgba {
                            diff_write_rgba_row(srow, drow)
                        } else {
                            diff_write_bgra_row(srow, drow)
                        };
                        if let Some((first, last)) = span {
                            local_px += last - first;
                            let (bx0, bx1, ry) =
                                ((x + first) as u32, (x + last) as u32, row as u32);
                            match band {
                                Some((ex0, ey0, ex1, ey1)) if ry <= ey1.saturating_add(2) => {
                                    band = Some((ex0.min(bx0), ey0, ex1.max(bx1), ry + 1));
                                }
                                Some((ex0, ey0, ex1, ey1)) => {
                                    local_reg.add(Rect::new(ex0, ey0, ex1 - ex0, ey1 - ey0));
                                    band = Some((bx0, ry, bx1, ry + 1));
                                }
                                None => band = Some((bx0, ry, bx1, ry + 1)),
                            }
                        }
                    }
                    if let Some((ex0, ey0, ex1, ey1)) = band {
                        local_reg.add(Rect::new(ex0, ey0, ex1 - ex0, ey1 - ey0));
                    }
                    if let Ok(mut g) = slots[band_idx.min(7)].lock() {
                        for &sr in local_reg.as_slice() {
                            g.0.add(sr);
                        }
                        g.1 += local_px;
                    }
                });
                for slot in &slots {
                    if let Ok(g) = slot.lock() {
                        for &sr in g.0.as_slice() {
                            actual.add(sr);
                        }
                        px += g.1;
                    }
                }
                continue;
            }
            let mut band: Option<(u32, u32, u32, u32)> = None; // (x0, y0, x1, y1_excl)
            for row in y..y + h {
                let s0 = match row
                    .checked_mul(src_stride_bytes)
                    .and_then(|v| v.checked_add(x_bytes))
                {
                    Some(v) => v,
                    None => continue,
                };
                let d0 = match row
                    .checked_mul(dst_stride_px)
                    .and_then(|v| v.checked_add(x))
                {
                    Some(v) => v,
                    None => continue,
                };
                if s0.saturating_add(row_bytes) > src.len() || d0.saturating_add(w) > dst.len() {
                    continue;
                }
                let srow = &src[s0..s0 + row_bytes];
                let drow = &mut dst[d0..d0 + w];
                let span = if is_rgba {
                    diff_write_rgba_row(srow, drow)
                } else {
                    diff_write_bgra_row(srow, drow)
                };
                if let Some((first, last)) = span {
                    px += last - first;
                    let (bx0, bx1, ry) = ((x + first) as u32, (x + last) as u32, row as u32);
                    match band {
                        Some((ex0, ey0, ex1, ey1)) if ry <= ey1.saturating_add(2) => {
                            band = Some((ex0.min(bx0), ey0, ex1.max(bx1), ry + 1));
                        }
                        Some((ex0, ey0, ex1, ey1)) => {
                            actual.add(Rect::new(ex0, ey0, ex1 - ex0, ey1 - ey0));
                            band = Some((bx0, ry, bx1, ry + 1));
                        }
                        None => band = Some((bx0, ry, bx1, ry + 1)),
                    }
                }
            }
            if let Some((ex0, ey0, ex1, ey1)) = band {
                actual.add(Rect::new(ex0, ey0, ex1 - ex0, ey1 - ey0));
            }
        }
        (actual, px * 4)
    }

    #[inline(always)]
    fn remove(&mut self, i: usize) {
        self.rects.copy_within(i + 1..self.count, i);
        self.count -= 1;
    }
}

#[inline(always)]
fn read_le_u32(chunk: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*chunk)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn diff_write_rgba_row_avx2(
    src: &[u8],
    dst: &mut [PixelArgb8888],
) -> Option<(usize, usize)> {
    use core::arch::x86_64::*;
    let shuffle = _mm256_setr_epi8(
        2, 1, 0, -1, 6, 5, 4, -1, 10, 9, 8, -1, 14, 13, 12, -1, 2, 1, 0, -1, 6, 5, 4, -1, 10, 9, 8,
        -1, 14, 13, 12, -1,
    );
    let alpha = _mm256_set1_epi32(0xff00_0000_u32 as i32);
    let (sc, st) = src.as_chunks::<32>();
    let (dc, dt) = dst.as_chunks_mut::<8>();
    let (mut first, mut last) = (usize::MAX, 0usize);
    for (ci, (s8, d8)) in sc.iter().zip(dc.iter_mut()).enumerate() {
        let base = ci * 8;
        unsafe {
            let v = _mm256_loadu_si256(s8.as_ptr().cast::<__m256i>());
            let converted = _mm256_or_si256(_mm256_shuffle_epi8(v, shuffle), alpha);
            let cur = _mm256_loadu_si256(d8.as_ptr().cast::<__m256i>());
            let eq = _mm256_cmpeq_epi32(converted, cur);
            let mask = _mm256_movemask_ps(_mm256_castsi256_ps(eq)) as u32;
            if mask != 0xff {
                let diff_bits = (!mask) & 0xff;
                let lo = diff_bits.trailing_zeros() as usize;
                let hi = 8 - (diff_bits.leading_zeros() as usize - 24);
                _mm256_storeu_si256(d8.as_mut_ptr().cast::<__m256i>(), converted);
                first = first.min(base + lo);
                last = last.max(base + hi);
            }
        }
    }
    let tail_base = sc.len() * 8;
    for (ti, (s4, d)) in st.as_chunks::<4>().0.iter().zip(dt.iter_mut()).enumerate() {
        let val = rgba_word_to_argb(read_le_u32(s4));
        if d.0 != val {
            d.0 = val;
            first = first.min(tail_base + ti);
            last = last.max(tail_base + ti + 1);
        }
    }
    (first < last).then_some((first, last))
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn diff_write_rgba_row_neon(
    src: &[u8],
    dst: &mut [PixelArgb8888],
) -> Option<(usize, usize)> {
    use core::arch::aarch64::*;
    let (sc, st) = src.as_chunks::<16>();
    let (dc, dt) = dst.as_chunks_mut::<4>();
    let (mut first, mut last) = (usize::MAX, 0usize);
    let idx_arr: [u8; 16] = [2, 1, 0, 3, 6, 5, 4, 7, 10, 9, 8, 11, 14, 13, 12, 15];
    let tbl_idx = unsafe { vld1q_u8(idx_arr.as_ptr()) };
    let alpha = vdupq_n_u32(0xff00_0000);
    for (ci, (s4, d4)) in sc.iter().zip(dc.iter_mut()).enumerate() {
        let base = ci * 4;
        unsafe {
            let v = vld1q_u8(s4.as_ptr());
            let swizzled = vreinterpretq_u32_u8(vqtbl1q_u8(v, tbl_idx));
            let converted = vorrq_u32(swizzled, alpha);
            let cur = vld1q_u32(d4.as_ptr().cast::<u32>());
            if vminvq_u32(vceqq_u32(converted, cur)) != u32::MAX {
                let mut tmp = [0u32; 4];
                vst1q_u32(tmp.as_mut_ptr(), converted);
                for (j, (&val, d)) in tmp.iter().zip(d4.iter_mut()).enumerate() {
                    if d.0 != val {
                        d.0 = val;
                        first = first.min(base + j);
                        last = last.max(base + j + 1);
                    }
                }
            }
        }
    }
    let tail_base = sc.len() * 4;
    for (ti, (s4, d)) in st.as_chunks::<4>().0.iter().zip(dt.iter_mut()).enumerate() {
        let val = rgba_word_to_argb(read_le_u32(s4));
        if d.0 != val {
            d.0 = val;
            first = first.min(tail_base + ti);
            last = last.max(tail_base + ti + 1);
        }
    }
    (first < last).then_some((first, last))
}

#[inline]
fn diff_write_rgba_row(src: &[u8], dst: &mut [PixelArgb8888]) -> Option<(usize, usize)> {
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx2") {
        return unsafe { diff_write_rgba_row_avx2(src, dst) };
    }
    #[cfg(target_arch = "aarch64")]
    {
        return unsafe { diff_write_rgba_row_neon(src, dst) };
    }
    #[allow(unreachable_code)]
    {
        let (sc, st) = src.as_chunks::<16>();
        let (dc, dt) = dst.as_chunks_mut::<4>();
        let (mut first, mut last) = (usize::MAX, 0usize);
        for (ci, (s4, d4)) in sc.iter().zip(dc.iter_mut()).enumerate() {
            let base = ci * 4;
            let raw = s4.as_chunks::<4>().0;
            let v0 = rgba_word_to_argb(read_le_u32(&raw[0]));
            let v1 = rgba_word_to_argb(read_le_u32(&raw[1]));
            let v2 = rgba_word_to_argb(read_le_u32(&raw[2]));
            let v3 = rgba_word_to_argb(read_le_u32(&raw[3]));
            if d4[0].0 == v0 && d4[1].0 == v1 && d4[2].0 == v2 && d4[3].0 == v3 {
                continue;
            }
            for (j, (val, d)) in [v0, v1, v2, v3].into_iter().zip(d4.iter_mut()).enumerate() {
                if d.0 != val {
                    d.0 = val;
                    first = first.min(base + j);
                    last = last.max(base + j + 1);
                }
            }
        }
        let tail_base = sc.len() * 4;
        for (ti, (px, d)) in st.as_chunks::<4>().0.iter().zip(dt.iter_mut()).enumerate() {
            let val = rgba_word_to_argb(read_le_u32(px));
            if d.0 != val {
                d.0 = val;
                first = first.min(tail_base + ti);
                last = last.max(tail_base + ti + 1);
            }
        }
        (first < last).then_some((first, last))
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn diff_write_bgra_row_avx2(
    src: &[u8],
    dst: &mut [PixelArgb8888],
) -> Option<(usize, usize)> {
    use core::arch::x86_64::*;
    let alpha = _mm256_set1_epi32(0xff00_0000_u32 as i32);
    let (sc, st) = src.as_chunks::<32>();
    let (dc, dt) = dst.as_chunks_mut::<8>();
    let (mut first, mut last) = (usize::MAX, 0usize);
    for (ci, (s8, d8)) in sc.iter().zip(dc.iter_mut()).enumerate() {
        let base = ci * 8;
        unsafe {
            let converted =
                _mm256_or_si256(_mm256_loadu_si256(s8.as_ptr().cast::<__m256i>()), alpha);
            let cur = _mm256_loadu_si256(d8.as_ptr().cast::<__m256i>());
            let eq = _mm256_cmpeq_epi32(converted, cur);
            let mask = _mm256_movemask_ps(_mm256_castsi256_ps(eq)) as u32;
            if mask != 0xff {
                let diff_bits = (!mask) & 0xff;
                let lo = diff_bits.trailing_zeros() as usize;
                let hi = 8 - (diff_bits.leading_zeros() as usize - 24);
                _mm256_storeu_si256(d8.as_mut_ptr().cast::<__m256i>(), converted);
                first = first.min(base + lo);
                last = last.max(base + hi);
            }
        }
    }
    let tail_base = sc.len() * 8;
    for (ti, (px, d)) in st.as_chunks::<4>().0.iter().zip(dt.iter_mut()).enumerate() {
        let val = bgra_word_to_argb(read_le_u32(px));
        if d.0 != val {
            d.0 = val;
            first = first.min(tail_base + ti);
            last = last.max(tail_base + ti + 1);
        }
    }
    (first < last).then_some((first, last))
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn diff_write_bgra_row_neon(
    src: &[u8],
    dst: &mut [PixelArgb8888],
) -> Option<(usize, usize)> {
    use core::arch::aarch64::*;
    let (sc, st) = src.as_chunks::<16>();
    let (dc, dt) = dst.as_chunks_mut::<4>();
    let (mut first, mut last) = (usize::MAX, 0usize);
    let alpha = vdupq_n_u32(0xff00_0000);
    for (ci, (s4, d4)) in sc.iter().zip(dc.iter_mut()).enumerate() {
        let base = ci * 4;
        unsafe {
            let converted = vorrq_u32(vld1q_u32(s4.as_ptr().cast::<u32>()), alpha);
            let cur = vld1q_u32(d4.as_ptr().cast::<u32>());
            if vminvq_u32(vceqq_u32(converted, cur)) != u32::MAX {
                let mut tmp = [0u32; 4];
                vst1q_u32(tmp.as_mut_ptr(), converted);
                for (j, (&val, d)) in tmp.iter().zip(d4.iter_mut()).enumerate() {
                    if d.0 != val {
                        d.0 = val;
                        first = first.min(base + j);
                        last = last.max(base + j + 1);
                    }
                }
            }
        }
    }
    let tail_base = sc.len() * 4;
    for (ti, (px, d)) in st.as_chunks::<4>().0.iter().zip(dt.iter_mut()).enumerate() {
        let val = bgra_word_to_argb(read_le_u32(px));
        if d.0 != val {
            d.0 = val;
            first = first.min(tail_base + ti);
            last = last.max(tail_base + ti + 1);
        }
    }
    (first < last).then_some((first, last))
}

#[cfg(all(target_arch = "arm", target_os = "linux"))]
unsafe fn diff_write_bgra_row_neon_armv7(
    src: &[u8],
    dst: &mut [PixelArgb8888],
) -> Option<(usize, usize)> {
    let (sc, st) = src.as_chunks::<16>();
    let (dc, dt) = dst.as_chunks_mut::<4>();
    let (mut first, mut last) = (usize::MAX, 0usize);
    let mut tmp = [0u32; 4];
    let n_chunks = sc.len().min(dc.len());
    let mut ci = 0usize;
    while ci < n_chunks {
        let mut rem = n_chunks - ci;
        let sp = sc[ci].as_ptr();
        let dp = dc[ci].as_ptr();
        unsafe {
            core::arch::asm!(
                ".fpu neon",
                "vpush {{d0-d5}}",
                "vdup.32 q2, {alpha}",
                "2:",
                "vld1.8 {{q0}}, [{sp}]!",
                "vorr.i32 q0, q0, q2",
                "vld1.8 {{q1}}, [{dp}]!",
                "vceq.i32 q1, q0, q1",
                "vand.i32 d2, d2, d3",
                "vpmin.u32 d2, d2, d2",
                "vmov.32 {eq}, d2[0]",
                "adds {eq}, {eq}, #1",
                "bne 3f",
                "subs {rem}, {rem}, #1",
                "bne 2b",
                "b 4f",
                "3:",
                "vst1.8 {{q0}}, [{tp}]",
                "4:",
                "vpop {{d0-d5}}",
                sp = inout(reg) sp => _,
                dp = inout(reg) dp => _,
                rem = inout(reg) rem,
                tp = in(reg) tmp.as_mut_ptr(),
                alpha = in(reg) 0xff00_0000_u32,
                eq = out(reg) _,
            );
        }
        if rem == 0 {
            break;
        }
        let idx = n_chunks - rem;
        let base = idx * 4;
        for (j, (&val, d)) in tmp.iter().zip(dc[idx].iter_mut()).enumerate() {
            if d.0 != val {
                d.0 = val;
                first = first.min(base + j);
                last = last.max(base + j + 1);
            }
        }
        ci = idx + 1;
    }
    let tail_base = sc.len() * 4;
    for (ti, (px, d)) in st.as_chunks::<4>().0.iter().zip(dt.iter_mut()).enumerate() {
        let val = bgra_word_to_argb(read_le_u32(px));
        if d.0 != val {
            d.0 = val;
            first = first.min(tail_base + ti);
            last = last.max(tail_base + ti + 1);
        }
    }
    (first < last).then_some((first, last))
}

#[inline]
fn diff_write_bgra_row(src: &[u8], dst: &mut [PixelArgb8888]) -> Option<(usize, usize)> {
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx2") {
        return unsafe { diff_write_bgra_row_avx2(src, dst) };
    }
    #[cfg(target_arch = "aarch64")]
    {
        return unsafe { diff_write_bgra_row_neon(src, dst) };
    }
    #[cfg(all(target_arch = "arm", target_os = "linux"))]
    if crate::pixel::has_armv7_neon() {
        return unsafe { diff_write_bgra_row_neon_armv7(src, dst) };
    }
    #[allow(unreachable_code)]
    {
        let (sc, st) = src.as_chunks::<16>();
        let (dc, dt) = dst.as_chunks_mut::<4>();
        let (mut first, mut last) = (usize::MAX, 0usize);
        for (ci, (s4, d4)) in sc.iter().zip(dc.iter_mut()).enumerate() {
            let base = ci * 4;
            let raw = s4.as_chunks::<4>().0;
            let v0 = bgra_word_to_argb(read_le_u32(&raw[0]));
            let v1 = bgra_word_to_argb(read_le_u32(&raw[1]));
            let v2 = bgra_word_to_argb(read_le_u32(&raw[2]));
            let v3 = bgra_word_to_argb(read_le_u32(&raw[3]));
            if d4[0].0 == v0 && d4[1].0 == v1 && d4[2].0 == v2 && d4[3].0 == v3 {
                continue;
            }
            for (j, (val, d)) in [v0, v1, v2, v3].into_iter().zip(d4.iter_mut()).enumerate() {
                if d.0 != val {
                    d.0 = val;
                    first = first.min(base + j);
                    last = last.max(base + j + 1);
                }
            }
        }
        let tail_base = sc.len() * 4;
        for (ti, (px, d)) in st.as_chunks::<4>().0.iter().zip(dt.iter_mut()).enumerate() {
            let val = bgra_word_to_argb(read_le_u32(px));
            if d.0 != val {
                d.0 = val;
                first = first.min(tail_base + ti);
                last = last.max(tail_base + ti + 1);
            }
        }
        (first < last).then_some((first, last))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedCursorPatch {
    pub rect: Rect,
    pixels: [PixelArgb8888; CURSOR_WIDTH * CURSOR_HEIGHT],
}

#[inline]
pub fn cursor_rect(pos: Option<Point>, width: u32, height: u32) -> Option<Rect> {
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
    pos: Point,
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
    fn diff_copy_rgba_and_bgra_swizzle_and_skip_unchanged() {
        let (w, h) = (19u32, 4u32);
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for i in 0..(w * h) as usize {
            let (r, g, b, a) = ((i * 3) as u8, (i * 5) as u8, (i * 7) as u8, 0x80u8);
            rgba[i * 4..i * 4 + 4].copy_from_slice(&[r, g, b, a]);
            bgra[i * 4..i * 4 + 4].copy_from_slice(&[b, g, r, a]);
        }
        let all = DamageRegion::full(w, h);
        let mut d1 = vec![PixelArgb8888(0); (w * h) as usize];
        let (m1, b1) = all.diff_copy_rgba_bytes(&rgba, w as usize * 4, &mut d1, w as usize);
        assert!(!m1.is_empty() && b1 == (w * h * 4) as usize);
        assert_eq!(d1[1].0, 0xff03_0507);
        let (m2, b2) = all.diff_copy_rgba_bytes(&rgba, w as usize * 4, &mut d1, w as usize);
        assert!(m2.is_empty() && b2 == 0);

        let mut d2 = vec![PixelArgb8888(0); (w * h) as usize];
        let (mb1, bb1) = all.diff_copy_bgra_bytes(&bgra, w as usize * 4, &mut d2, w as usize);
        assert!(!mb1.is_empty() && bb1 == (w * h * 4) as usize);
        assert_eq!(d1, d2);

        // Mutate one pixel in the middle and confirm tight diff span.
        rgba[(2 * w as usize + 10) * 4..][..4].copy_from_slice(&[0x11, 0x22, 0x33, 0xff]);
        let (m3, b3) = all.diff_copy_rgba_bytes(&rgba, w as usize * 4, &mut d1, w as usize);
        assert_eq!(d1[2 * w as usize + 10].0, 0xff11_2233);
        assert_eq!(m3.as_slice(), &[Rect::new(10, 2, 1, 1)]);
        assert_eq!(b3, 4);
    }

    #[test]
    fn cursor_patch_round_trips_and_clips() {
        let mut buf: Vec<_> = (0..32 * 32)
            .map(|i| PixelArgb8888(0xff00_0000 | i))
            .collect();
        let orig = buf.clone();
        let patch = save_patch_and_draw(&mut buf, 32, 32, 32, Point::new(5, 6)).expect("draw");
        assert_ne!(buf, orig);
        restore_patch(&mut buf, 32, &patch);
        assert_eq!(buf, orig);
        assert_eq!(
            cursor_rect(Some(Point::new(1023, 599)), 1024, 600),
            Some(Rect::new(1023, 599, 1, 1))
        );
        assert_eq!(cursor_rect(Some(Point::new(1024, 600)), 1024, 600), None);
    }
}
