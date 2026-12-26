//! Framework-agnostic wide SWAR/AVX2 `0xAARRGGBB` blending, `Canvas2d`, & optional Slint `TargetPixelBuffer`.

use crate::damage::Rect;

#[repr(transparent)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct PixelArgb8888(pub u32);

impl PixelArgb8888 {
    #[inline(always)]
    pub const fn from_rgb_u8(r: u8, g: u8, b: u8) -> Self {
        Self(0xff00_0000 | ((r as u32) << 16) | ((g as u32) << 8) | b as u32)
    }
    #[inline(always)]
    pub const fn as_u32(self) -> u32 {
        self.0
    }
    #[inline(always)]
    pub fn blend_premul(&mut self, c: PremulColor) {
        if c.alpha == 0 {
            return;
        }
        if c.alpha == 255 {
            *self = Self::from_rgb_u8(c.red, c.green, c.blue);
            return;
        }
        let (inv, rb, g) = pack_pm(c);
        self.0 = swar_blend_premultiplied(self.0, inv, rb, g);
    }
}

/// Framework-agnostic premultiplied RGBA color.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PremulColor {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
    pub alpha: u8,
}

impl PremulColor {
    #[inline(always)]
    pub const fn opaque(r: u8, g: u8, b: u8) -> Self {
        Self {
            red: r,
            green: g,
            blue: b,
            alpha: 255,
        }
    }

    #[inline(always)]
    pub const fn from_rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        if a == 255 {
            return Self::opaque(r, g, b);
        }
        if a == 0 {
            return Self {
                red: 0,
                green: 0,
                blue: 0,
                alpha: 0,
            };
        }
        let a32 = a as u32;
        Self {
            red: div255(r as u32 * a32) as u8,
            green: div255(g as u32 * a32) as u8,
            blue: div255(b as u32 * a32) as u8,
            alpha: a,
        }
    }

    #[inline(always)]
    pub const fn scale_alpha(self, alpha: u8) -> Self {
        if alpha == 255 {
            return self;
        }
        let a = alpha as u32;
        Self {
            red: div255(self.red as u32 * a) as u8,
            green: div255(self.green as u32 * a) as u8,
            blue: div255(self.blue as u32 * a) as u8,
            alpha: div255(self.alpha as u32 * a) as u8,
        }
    }
}

/// Framework-agnostic clockwise panel rotation (`SOLION_ROTATION` / `SLINT_DISP2_ROTATION`).
#[repr(u16)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Rotation {
    #[default]
    Deg0 = 0,
    Deg90 = 90,
    Deg180 = 180,
    Deg270 = 270,
}

impl Rotation {
    #[inline(always)]
    pub const fn from_degrees(deg: u16) -> Self {
        match deg {
            90 => Self::Deg90,
            180 => Self::Deg180,
            270 => Self::Deg270,
            _ => Self::Deg0,
        }
    }

    #[inline(always)]
    pub const fn degrees(self) -> u16 {
        self as u16
    }

    pub fn from_env() -> Self {
        let s = std::env::var("SOLION_ROTATION")
            .or_else(|_| std::env::var("SLINT_DISP2_ROTATION"))
            .unwrap_or_default();
        match s.trim() {
            "90" => Self::Deg90,
            "180" => Self::Deg180,
            "270" => Self::Deg270,
            _ => Self::Deg0,
        }
    }
}

#[inline(always)]
pub const fn div255(x: u32) -> u32 {
    (x + 128 + ((x + 128) >> 8)) >> 8
}

/// Converts a little-endian `[R, G, B, A]` (`0xAABBGGRR`) pixel word into opaque `0xffRRGGBB`.
#[inline(always)]
pub const fn rgba_word_to_argb(px: u32) -> u32 {
    0xff00_0000 | (px & 0x0000_ff00) | ((px & 0x00ff_0000) >> 16) | ((px & 0x0000_00ff) << 16)
}

/// Converts a little-endian `[B, G, R, A]` (`0xAARRGGBB`) pixel word into opaque `0xffRRGGBB`.
#[inline(always)]
pub const fn bgra_word_to_argb(px: u32) -> u32 {
    px | 0xff00_0000
}

#[inline(always)]
pub const fn swar_blend_premultiplied(dst: u32, inv_a: u32, src_rb: u32, src_g: u32) -> u32 {
    let rb = (dst & 0x00ff_00ff) * inv_a + 0x0080_0080;
    let rb = (((rb + ((rb >> 8) & 0x00ff_00ff)) >> 8) & 0x00ff_00ff) + src_rb;
    let gt = ((dst >> 8) & 0xff) * inv_a + 128;
    0xff00_0000 | rb | ((((gt + (gt >> 8)) >> 8) + src_g) << 8)
}

#[inline(always)]
pub const fn swar_mix(dst: u32, src_rb: u32, src_g: u32, sa: u32) -> u32 {
    let da = 255 - sa;
    let rb = src_rb * sa + (dst & 0x00ff_00ff) * da + 0x0080_0080;
    let rb = ((rb + ((rb >> 8) & 0x00ff_00ff)) >> 8) & 0x00ff_00ff;
    0xff00_0000 | rb | (div255(src_g * sa + ((dst >> 8) & 0xff) * da) << 8)
}

#[inline(always)]
fn pack_pm(c: PremulColor) -> (u32, u32, u32) {
    let (a, r, g, b) = (c.alpha, c.red, c.green, c.blue);
    let (r, g, b) = (r.min(a) as u32, g.min(a) as u32, b.min(a) as u32);
    ((u8::MAX - a) as u32, (r << 16) | b, g)
}

#[inline(always)]
fn blend_4wide(s: &mut [PixelArgb8888], inv: u32, rb: u32, g: u32) {
    let (cs, tail) = s.as_chunks_mut::<4>();
    for c in cs {
        for p in c.iter_mut() {
            p.0 = swar_blend_premultiplied(p.0, inv, rb, g);
        }
    }
    for p in tail {
        p.0 = swar_blend_premultiplied(p.0, inv, rb, g);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn avx2_scale(
    v: core::arch::x86_64::__m256i,
    inv: core::arch::x86_64::__m256i,
) -> core::arch::x86_64::__m256i {
    use core::arch::x86_64::*;
    let t = _mm256_add_epi16(_mm256_mullo_epi16(v, inv), _mm256_set1_epi16(0x0080));
    _mm256_add_epi16(t, _mm256_srli_epi16(t, 8))
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn blend_avx2(s: &mut [PixelArgb8888], inv: u32, rb: u32, g: u32) {
    use core::arch::x86_64::*;
    let (m_rb, v_inv, m_g) = (
        _mm256_set1_epi16(0x00ff),
        _mm256_set1_epi16(inv as i16),
        _mm256_set1_epi32(0x0000_ff00),
    );
    let v_src = _mm256_set1_epi32((0xff00_0000 | rb | (g << 8)) as i32);
    let (cs, tail) = s.as_chunks_mut::<8>();
    for c in cs {
        let ptr = c.as_mut_ptr().cast::<__m256i>();
        unsafe {
            let px = _mm256_loadu_si256(ptr);
            let rb_s = _mm256_srli_epi16(avx2_scale(_mm256_and_si256(px, m_rb), v_inv), 8);
            let g_s = _mm256_and_si256(avx2_scale(_mm256_srli_epi16(px, 8), v_inv), m_g);
            _mm256_storeu_si256(ptr, _mm256_add_epi8(_mm256_or_si256(rb_s, g_s), v_src));
        }
    }
    blend_4wide(tail, inv, rb, g);
}

#[cfg(all(target_arch = "arm", target_os = "linux"))]
#[inline]
pub(crate) fn has_armv7_neon() -> bool {
    use core::sync::atomic::{AtomicU8, Ordering};
    static CACHED: AtomicU8 = AtomicU8::new(0);
    match CACHED.load(Ordering::Relaxed) {
        1 => return false,
        2 => return true,
        _ => {}
    }
    const HWCAP_NEON: libc::c_ulong = 1 << 12; // 4096
    let has = (unsafe { libc::getauxval(libc::AT_HWCAP) } & HWCAP_NEON) != 0;
    CACHED.store(if has { 2 } else { 1 }, Ordering::Relaxed);
    has
}

#[cfg(all(target_arch = "arm", target_os = "linux"))]
unsafe fn blend_neon_armv7(s: &mut [PixelArgb8888], inv: u32, rb: u32, g: u32) {
    let n = s.len() / 4;
    if n > 0 {
        let ptr = s.as_mut_ptr().cast::<u8>();
        let cnt = n;
        let src_word = 0xff00_0000 | rb | (g << 8);
        let inv_b = inv as u8;
        unsafe {
            core::arch::asm!(
                ".fpu neon",
                "vpush {{d0-d11}}",
                "vdup.8 d4, {inv}",
                "vdup.16 q3, {half}",
                "vdup.32 q4, {src}",
                "2:",
                "vld1.8 {{q0}}, [{ptr}]",
                "vmull.u8 q5, d0, d4",
                "vadd.i16 q5, q5, q3",
                "vsra.u16 q5, q5, #8",
                "vshrn.i16 d0, q5, #8",
                "vmull.u8 q5, d1, d4",
                "vadd.i16 q5, q5, q3",
                "vsra.u16 q5, q5, #8",
                "vshrn.i16 d1, q5, #8",
                "vqadd.u8 q0, q0, q4",
                "vst1.8 {{q0}}, [{ptr}]!",
                "subs {cnt}, {cnt}, #1",
                "bne 2b",
                "vpop {{d0-d11}}",
                ptr = inout(reg) ptr => _,
                cnt = inout(reg) cnt => _,
                inv = in(reg) inv_b,
                half = in(reg) 128u32,
                src = in(reg) src_word,
            );
        }
    }
    blend_4wide(&mut s[n * 4..], inv, rb, g);
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn blend_neon(s: &mut [PixelArgb8888], inv: u32, rb: u32, g: u32) {
    use core::arch::aarch64::*;
    let (cs, tail) = s.as_chunks_mut::<4>();
    let v_inv = vdup_n_u8(inv as u8);
    let v_half = vdupq_n_u16(128);
    let v_src = vreinterpretq_u8_u32(vdupq_n_u32(0xff00_0000 | rb | (g << 8)));
    for c in cs {
        let ptr = c.as_mut_ptr().cast::<u8>();
        unsafe {
            let px = vld1q_u8(ptr);
            let lo = vget_low_u8(px);
            let hi = vget_high_u8(px);
            let t_lo = vaddq_u16(vmull_u8(lo, v_inv), v_half);
            let r_lo = vshrn_n_u16(vsraq_n_u16(t_lo, t_lo, 8), 8);
            let t_hi = vaddq_u16(vmull_u8(hi, v_inv), v_half);
            let r_hi = vshrn_n_u16(vsraq_n_u16(t_hi, t_hi, 8), 8);
            // Saturating add keeps alpha lane at 0xff while adding premultiplied RGB.
            let out = vqaddq_u8(vcombine_u8(r_lo, r_hi), v_src);
            vst1q_u8(ptr, out);
        }
    }
    blend_4wide(tail, inv, rb, g);
}

pub(crate) fn blend_span(s: &mut [PixelArgb8888], inv: u32, rb: u32, g: u32) {
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx2") {
        unsafe { blend_avx2(s, inv, rb, g) };
        return;
    }
    #[cfg(target_arch = "aarch64")]
    {
        unsafe { blend_neon(s, inv, rb, g) };
        return;
    }
    #[cfg(all(target_arch = "arm", target_os = "linux"))]
    if has_armv7_neon() {
        unsafe { blend_neon_armv7(s, inv, rb, g) };
        return;
    }
    #[allow(unreachable_code)]
    blend_4wide(s, inv, rb, g);
}

/// Blends a premultiplied color across `dst` using 8-wide AVX2 (`x86_64`) or 4-wide SWAR.
pub fn blend_span_premul(dst: &mut [PixelArgb8888], c: PremulColor) {
    if dst.is_empty() || c.alpha == 0 {
        return;
    }
    if c.alpha == 255 {
        dst.fill(PixelArgb8888::from_rgb_u8(c.red, c.green, c.blue));
        return;
    }
    let (inv, rb, g) = pack_pm(c);
    blend_span(dst, inv, rb, g);
}

#[inline(always)]
fn isect(a: [i32; 4], b: [i32; 4]) -> Option<[i32; 4]> {
    let r = [
        a[0].max(b[0]),
        a[1].max(b[1]),
        a[2].min(b[2]),
        a[3].min(b[3]),
    ];
    (r[0] < r[2] && r[1] < r[3]).then_some(r)
}

fn arc_edge(r: i32, dist_y: i32) -> (i32, i32, i32, i32) {
    if r <= 0 || dist_y >= r {
        return (0, 1 << 13, 0, 0);
    }
    let (r16, cy16) = ((r as u32) << 4, ((r - dist_y) as u32 * 16) - 8);
    let v = r16 * r16 - cy16 * cy16;
    let mut x = v.isqrt();
    if v - x * x > x {
        x += 1;
    }
    if x == 0 {
        return (0, 1 << 13, 0, 0);
    }
    let (center, nx, hw) = (
        (r16 - x) as i32,
        ((x * 8192) / r16) as i32,
        ((8 * r16) / x) as i32,
    );
    let first = (((center - 8 - hw) >> 4) + 1).max(0);
    let end = ((center - 8 + hw + 15) >> 4).max(0);
    (center, nx, first, end)
}

/// Framework-agnostic immediate 2D rasterizer over an `ARGB8888` surface buffer.
pub struct Canvas2d<'a> {
    pub pixels: &'a mut [PixelArgb8888],
    pub stride: usize,
    pub width: i32,
    pub height: i32,
}

impl<'a> Canvas2d<'a> {
    #[inline(always)]
    pub fn new(pixels: &'a mut [PixelArgb8888], stride: usize, width: i32, height: i32) -> Self {
        Self {
            pixels,
            stride,
            width,
            height,
        }
    }

    pub fn clear(&mut self, c: PremulColor) {
        let px = PixelArgb8888::from_rgb_u8(c.red, c.green, c.blue);
        let h = self.height.max(0) as usize;
        let w = self.width.max(0) as usize;
        let stride = self.stride;
        if stride == w {
            let len = (h * stride).min(self.pixels.len());
            if len >= crate::parallel::MIN_PARALLEL_PIXELS && crate::parallel::worker_count() > 1 {
                let ptr = self.pixels.as_mut_ptr() as usize;
                crate::parallel::par_for_row_bands(h, len, |_, y0, y1| {
                    let s0 = y0 * stride;
                    let s1 = (y1 * stride).min(len);
                    if s0 < s1 {
                        let band = unsafe {
                            core::slice::from_raw_parts_mut(
                                (ptr as *mut PixelArgb8888).add(s0),
                                s1 - s0,
                            )
                        };
                        band.fill(px);
                    }
                });
            } else {
                self.pixels[..len].fill(px);
            }
            return;
        }
        let plen = self.pixels.len();
        let ptr = self.pixels.as_mut_ptr() as usize;
        crate::parallel::par_for_row_bands(h, w.saturating_mul(h), |_, y0, y1| {
            for y in y0..y1 {
                let row = y * stride;
                if row + w <= plen {
                    let dst = unsafe {
                        core::slice::from_raw_parts_mut((ptr as *mut PixelArgb8888).add(row), w)
                    };
                    dst.fill(px);
                }
            }
        });
    }

    #[inline]
    pub fn fill_rect(&mut self, rect: Rect, c: PremulColor) {
        let bx = [
            rect.x as i32,
            rect.y as i32,
            rect.x.saturating_add(rect.width) as i32,
            rect.y.saturating_add(rect.height) as i32,
        ];
        self.fill_box_clipped(bx, [0, 0, self.width, self.height], c);
    }

    pub fn fill_box_clipped(&mut self, bx: [i32; 4], clip: [i32; 4], pm: PremulColor) {
        if pm.alpha == 0 {
            return;
        }
        let Some([x0, y0, x1, y1]) =
            isect(bx, clip).and_then(|r| isect(r, [0, 0, self.width, self.height]))
        else {
            return;
        };
        let (x0, y0, x1, y1) = (x0 as usize, y0 as usize, x1 as usize, y1 as usize);
        let rw = x1 - x0;
        let rh = y1 - y0;
        let area = rw.saturating_mul(rh);
        let stride = self.stride;
        let ((inv, rb, g), px) = (
            pack_pm(pm),
            PixelArgb8888::from_rgb_u8(pm.red, pm.green, pm.blue),
        );
        if area >= crate::parallel::MIN_PARALLEL_PIXELS && crate::parallel::worker_count() > 1 {
            let ptr = self.pixels.as_mut_ptr() as usize;
            crate::parallel::par_for_row_bands(rh, area, |_, r0, r1| {
                for r in r0..r1 {
                    let y = y0 + r;
                    let row = unsafe {
                        core::slice::from_raw_parts_mut(
                            (ptr as *mut PixelArgb8888).add(y * stride + x0),
                            rw,
                        )
                    };
                    if pm.alpha == 255 {
                        row.fill(px);
                    } else {
                        blend_span(row, inv, rb, g);
                    }
                }
            });
            return;
        }
        if x0 == 0 && x1 == self.width as usize && stride == x1 {
            blend_span_premul(&mut self.pixels[y0 * stride..y1 * stride], pm);
            return;
        }
        for y in y0..y1 {
            let row = &mut self.pixels[y * stride + x0..y * stride + x1];
            if pm.alpha == 255 {
                row.fill(px);
            } else {
                blend_span(row, inv, rb, g);
            }
        }
    }

    #[inline]
    fn blend_aa(&mut self, x: i32, y: i32, pm: PremulColor, cov: u32) {
        if cov == 0 {
            return;
        }
        let c = PremulColor {
            alpha: div255(pm.alpha as u32 * cov) as u8,
            red: div255(pm.red as u32 * cov) as u8,
            green: div255(pm.green as u32 * cov) as u8,
            blue: div255(pm.blue as u32 * cov) as u8,
        };
        self.pixels[y as usize * self.stride + x as usize].blend_premul(c);
    }

    /// Shifts surviving pixels inside `viewport` by `(dx, dy)` in-place (overlap-safe) and
    /// returns a [`DamageRegion`] containing only the newly exposed strips needing redraw.
    /// (A positive `dy` moves content downward, exposing a strip along the top edge.)
    pub fn scroll_rect_expose(
        &mut self,
        viewport: Rect,
        dx: i32,
        dy: i32,
    ) -> crate::damage::DamageRegion {
        use crate::damage::DamageRegion;
        let Some(vp) = Rect::clip_to_canvas(
            viewport.x as i32,
            viewport.y as i32,
            viewport.width,
            viewport.height,
            self.width.max(0) as u32,
            self.height.max(0) as u32,
        ) else {
            return DamageRegion::EMPTY;
        };
        if dx == 0 && dy == 0 {
            return DamageRegion::EMPTY;
        }
        let (adx, ady) = (dx.unsigned_abs(), dy.unsigned_abs());
        if adx >= vp.width || ady >= vp.height {
            let mut full = DamageRegion::EMPTY;
            full.add(vp);
            return full;
        }
        let copy_w = (vp.width - adx) as usize;
        let copy_h = (vp.height - ady) as usize;
        let (vx, vy) = (vp.x as usize, vp.y as usize);
        let (sx_base, dx_base) = if dx >= 0 {
            (vx, vx + adx as usize)
        } else {
            (vx + adx as usize, vx)
        };
        if dy > 0 {
            let sy_start = vy;
            let dy_start = vy + ady as usize;
            for r in (0..copy_h).rev() {
                let s0 = (sy_start + r) * self.stride + sx_base;
                let d0 = (dy_start + r) * self.stride + dx_base;
                if s0 + copy_w <= self.pixels.len() && d0 + copy_w <= self.pixels.len() {
                    self.pixels.copy_within(s0..s0 + copy_w, d0);
                }
            }
        } else {
            let sy_start = vy + ady as usize;
            let dy_start = vy;
            for r in 0..copy_h {
                let s0 = (sy_start + r) * self.stride + sx_base;
                let d0 = (dy_start + r) * self.stride + dx_base;
                if s0 + copy_w <= self.pixels.len() && d0 + copy_w <= self.pixels.len() {
                    self.pixels.copy_within(s0..s0 + copy_w, d0);
                }
            }
        }
        let mut exposed = DamageRegion::EMPTY;
        if dy > 0 {
            exposed.add(Rect::new(vp.x, vp.y, vp.width, ady));
        } else if dy < 0 {
            exposed.add(Rect::new(vp.x, vp.y + vp.height - ady, vp.width, ady));
        }
        if dx > 0 {
            exposed.add(Rect::new(vp.x, vp.y, adx, vp.height));
        } else if dx < 0 {
            exposed.add(Rect::new(vp.x + vp.width - adx, vp.y, adx, vp.height));
        }
        exposed
    }

    pub fn draw_rounded_rect(&mut self, outer: [i32; 4], rad: [i32; 4], pm: PremulColor) {
        self.draw_rounded_clipped(outer, rad, pm, [0, 0, self.width, self.height]);
    }

    pub fn draw_rounded_clipped(
        &mut self,
        outer: [i32; 4],
        rad: [i32; 4],
        pm: PremulColor,
        cr: [i32; 4],
    ) {
        let ([ox0, oy0, ox1, oy1], [tl, tr, br, bl]) = (outer, rad);
        let (top_h, bot_h) = (tl.max(tr), bl.max(br));
        if pm.alpha == 0 {
            return;
        }
        if top_h + bot_h < oy1 - oy0 {
            self.fill_box_clipped([ox0, oy0 + top_h, ox1, oy1 - bot_h], cr, pm);
        }
        let (cy0, cy1) = (cr[1].max(0), cr[3].min(self.height));
        let (cx0, cx1) = (cr[0].max(0), cr[2].min(self.width));
        for y in (oy0..oy0 + top_h).chain(oy1 - bot_h..oy1) {
            if y < cy0 || y >= cy1 {
                continue;
            }
            let (lr, rr, dy) = if y < oy0 + top_h {
                (tl, tr, y - oy0)
            } else {
                (bl, br, oy1 - 1 - y)
            };
            let (lc, lnx, lf, le) = arc_edge(lr, dy);
            let (rc, rnx, rf, re) = arc_edge(rr, dy);
            for dx in lf..le {
                let px = ox0 + dx;
                if px >= cx0 && px < cx1 {
                    let cov = (128 + (((dx * 16 + 8 - lc) * lnx) >> 9)).clamp(0, 255) as u32;
                    self.blend_aa(px, y, pm, cov);
                }
            }
            if ox0 + le < ox1 - re {
                self.fill_box_clipped([ox0 + le, y, ox1 - re, y + 1], cr, pm);
            }
            for dx in rf..re {
                let px = ox1 - 1 - dx;
                if px >= cx0 && px < cx1 {
                    let cov = (128 + (((dx * 16 + 8 - rc) * rnx) >> 9)).clamp(0, 255) as u32;
                    self.blend_aa(px, y, pm, cov);
                }
            }
        }
    }

    pub fn blit_alpha_mask(
        &mut self,
        dst: Rect,
        mask: &[u8],
        mask_stride: usize,
        rgb: [u8; 3],
        alpha: u8,
    ) {
        let (dx, dy) = (dst.x as i32, dst.y as i32);
        let Some([x0, y0, x1, y1]) = isect(
            [
                dx,
                dy,
                dx.saturating_add(dst.width as i32),
                dy.saturating_add(dst.height as i32),
            ],
            [0, 0, self.width, self.height],
        ) else {
            return;
        };
        let [r, g, b] = rgb;
        let (op, rb) = (
            PixelArgb8888::from_rgb_u8(r, g, b),
            ((r as u32) << 16) | b as u32,
        );
        let (cw, sx0) = ((x1 - x0) as usize, (x0 - dx) as usize);
        for y in y0..y1 {
            let off = (y - dy) as usize * mask_stride + sx0;
            if let Some(mrow) = mask.get(off..off + cw) {
                let d0 = y as usize * self.stride + x0 as usize;
                blit_alpha_row(
                    &mut self.pixels[d0..d0 + cw],
                    mrow,
                    op,
                    rb,
                    g as u32,
                    alpha as u32,
                );
            }
        }
    }

    pub fn blit_rgba(&mut self, dx: i32, dy: i32, w: usize, h: usize, src: &[u8], stride_b: usize) {
        let Some([x0, y0, x1, y1]) = isect(
            [
                dx,
                dy,
                dx.saturating_add(w as i32),
                dy.saturating_add(h as i32),
            ],
            [0, 0, self.width, self.height],
        ) else {
            return;
        };
        let (cw, sx0) = ((x1 - x0) as usize, (x0 - dx) as usize * 4);
        for y in y0..y1 {
            let off = (y - dy) as usize * stride_b + sx0;
            let Some(row) = src.get(off..off + cw * 4) else {
                continue;
            };
            let d0 = y as usize * self.stride + x0 as usize;
            for (d, s) in self.pixels[d0..d0 + cw]
                .iter_mut()
                .zip(row.as_chunks::<4>().0)
            {
                let sa = s[3] as u32;
                if sa == 255 {
                    *d = PixelArgb8888::from_rgb_u8(s[0], s[1], s[2]);
                } else if sa > 0 {
                    d.0 = swar_mix(d.0, ((s[0] as u32) << 16) | s[2] as u32, s[1] as u32, sa);
                }
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn blit_alpha_row_avx2(
    dst: &mut [PixelArgb8888],
    mask: &[u8],
    op: PixelArgb8888,
    rb: u32,
    g: u32,
    ta: u32,
) {
    use core::arch::x86_64::*;
    let n = dst.len().min(mask.len());
    let (dc, dt) = dst[..n].as_chunks_mut::<8>();
    let (mc, mt) = mask[..n].as_chunks::<8>();
    let v_op = _mm256_set1_epi32(op.0 as i32);
    let v_half = _mm256_set1_epi16(128);
    let v_255 = _mm256_set1_epi16(255);
    let v_ta = _mm256_set1_epi16(ta as i16);
    let v_src_px = _mm256_set_epi16(
        0xff,
        ((rb >> 16) & 0xff) as i16,
        (g & 0xff) as i16,
        (rb & 0xff) as i16,
        0xff,
        ((rb >> 16) & 0xff) as i16,
        (g & 0xff) as i16,
        (rb & 0xff) as i16,
        0xff,
        ((rb >> 16) & 0xff) as i16,
        (g & 0xff) as i16,
        (rb & 0xff) as i16,
        0xff,
        ((rb >> 16) & 0xff) as i16,
        (g & 0xff) as i16,
        (rb & 0xff) as i16,
    );
    let v_alpha_mask = _mm256_set1_epi32(0xff00_0000_u32 as i32);
    let v_zero = _mm256_setzero_si256();
    let div255_v = |x: __m256i| -> __m256i {
        let t = _mm256_add_epi16(x, v_half);
        _mm256_srli_epi16(_mm256_add_epi16(t, _mm256_srli_epi16(t, 8)), 8)
    };
    for (d8, m8) in dc.iter_mut().zip(mc) {
        let mword = u64::from_ne_bytes(*m8);
        if mword == 0 {
            continue;
        }
        unsafe {
            let ptr = d8.as_mut_ptr().cast::<__m256i>();
            if ta == 255 && mword == u64::MAX {
                _mm256_storeu_si256(ptr, v_op);
                continue;
            }
            let sa_lo_4 = _mm256_setr_epi16(
                m8[0] as i16,
                m8[0] as i16,
                m8[0] as i16,
                m8[0] as i16,
                m8[1] as i16,
                m8[1] as i16,
                m8[1] as i16,
                m8[1] as i16,
                m8[2] as i16,
                m8[2] as i16,
                m8[2] as i16,
                m8[2] as i16,
                m8[3] as i16,
                m8[3] as i16,
                m8[3] as i16,
                m8[3] as i16,
            );
            let sa_hi_4 = _mm256_setr_epi16(
                m8[4] as i16,
                m8[4] as i16,
                m8[4] as i16,
                m8[4] as i16,
                m8[5] as i16,
                m8[5] as i16,
                m8[5] as i16,
                m8[5] as i16,
                m8[6] as i16,
                m8[6] as i16,
                m8[6] as i16,
                m8[6] as i16,
                m8[7] as i16,
                m8[7] as i16,
                m8[7] as i16,
                m8[7] as i16,
            );
            let (sa_lo, sa_hi) = if ta == 255 {
                (sa_lo_4, sa_hi_4)
            } else {
                (
                    div255_v(_mm256_mullo_epi16(sa_lo_4, v_ta)),
                    div255_v(_mm256_mullo_epi16(sa_hi_4, v_ta)),
                )
            };
            let da_lo = _mm256_sub_epi16(v_255, sa_lo);
            let da_hi = _mm256_sub_epi16(v_255, sa_hi);
            let dst_lo = _mm256_cvtepu8_epi16(_mm_loadu_si128(d8.as_ptr().cast::<__m128i>()));
            let dst_hi =
                _mm256_cvtepu8_epi16(_mm_loadu_si128(d8.as_ptr().add(4).cast::<__m128i>()));
            let blend_lo = div255_v(_mm256_add_epi16(
                _mm256_mullo_epi16(v_src_px, sa_lo),
                _mm256_mullo_epi16(dst_lo, da_lo),
            ));
            let blend_hi = div255_v(_mm256_add_epi16(
                _mm256_mullo_epi16(v_src_px, sa_hi),
                _mm256_mullo_epi16(dst_hi, da_hi),
            ));
            let packed = _mm256_permute4x64_epi64::<0xD8>(_mm256_packus_epi16(blend_lo, blend_hi));
            let out = _mm256_or_si256(packed, v_alpha_mask);
            // Keep dst untouched wherever effective coverage `sa == 0`.
            let nz_lo = _mm256_cmpgt_epi16(sa_lo, v_zero);
            let nz_hi = _mm256_cmpgt_epi16(sa_hi, v_zero);
            let write_mask = _mm256_permute4x64_epi64::<0xD8>(_mm256_packs_epi16(nz_lo, nz_hi));
            let cur = _mm256_loadu_si256(ptr);
            _mm256_storeu_si256(ptr, _mm256_blendv_epi8(cur, out, write_mask));
        }
    }
    blit_alpha_row_scalar(dt, mt, op, rb, g, ta);
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn blit_alpha_row_neon(
    dst: &mut [PixelArgb8888],
    mask: &[u8],
    op: PixelArgb8888,
    rb: u32,
    g: u32,
    ta: u32,
) {
    use core::arch::aarch64::*;
    let n = dst.len().min(mask.len());
    let (dc, dt) = dst[..n].as_chunks_mut::<4>();
    let (mc, mt) = mask[..n].as_chunks::<4>();
    let v_half = vdupq_n_u16(128);
    let v_255 = vdupq_n_u16(255);
    let v_ta = vdupq_n_u16(ta as u16);
    let src_arr: [u16; 8] = [
        (rb & 0xff) as u16,
        (g & 0xff) as u16,
        ((rb >> 16) & 0xff) as u16,
        255,
        (rb & 0xff) as u16,
        (g & 0xff) as u16,
        ((rb >> 16) & 0xff) as u16,
        255,
    ];
    let v_src = unsafe { vld1q_u16(src_arr.as_ptr()) };
    let v_alpha = vdupq_n_u32(0xff00_0000);
    let v_op = vdupq_n_u32(op.0);
    for (d4, m4) in dc.iter_mut().zip(mc) {
        let mword = u32::from_ne_bytes(*m4);
        if mword == 0 {
            continue;
        }
        unsafe {
            let ptr = d4.as_mut_ptr().cast::<u32>();
            if ta == 255 && mword == u32::MAX {
                vst1q_u32(ptr, v_op);
                continue;
            }
            let sa0_arr: [u16; 8] = [
                m4[0] as u16,
                m4[0] as u16,
                m4[0] as u16,
                m4[0] as u16,
                m4[1] as u16,
                m4[1] as u16,
                m4[1] as u16,
                m4[1] as u16,
            ];
            let sa1_arr: [u16; 8] = [
                m4[2] as u16,
                m4[2] as u16,
                m4[2] as u16,
                m4[2] as u16,
                m4[3] as u16,
                m4[3] as u16,
                m4[3] as u16,
                m4[3] as u16,
            ];
            let mut sa0 = vld1q_u16(sa0_arr.as_ptr());
            let mut sa1 = vld1q_u16(sa1_arr.as_ptr());
            if ta != 255 {
                let t0 = vaddq_u16(vmulq_u16(sa0, v_ta), v_half);
                sa0 = vshrq_n_u16(vsraq_n_u16(t0, t0, 8), 8);
                let t1 = vaddq_u16(vmulq_u16(sa1, v_ta), v_half);
                sa1 = vshrq_n_u16(vsraq_n_u16(t1, t1, 8), 8);
            }
            let da0 = vsubq_u16(v_255, sa0);
            let da1 = vsubq_u16(v_255, sa1);
            let px = vld1q_u8(ptr.cast::<u8>());
            let d0 = vmovl_u8(vget_low_u8(px));
            let d1 = vmovl_u8(vget_high_u8(px));
            let s0 = vaddq_u16(vaddq_u16(vmulq_u16(v_src, sa0), vmulq_u16(d0, da0)), v_half);
            let s1 = vaddq_u16(vaddq_u16(vmulq_u16(v_src, sa1), vmulq_u16(d1, da1)), v_half);
            let r0 = vshrn_n_u16(vsraq_n_u16(s0, s0, 8), 8);
            let r1 = vshrn_n_u16(vsraq_n_u16(s1, s1, 8), 8);
            let out = vorrq_u32(vreinterpretq_u32_u8(vcombine_u8(r0, r1)), v_alpha);
            let nz0 = vtstq_u16(sa0, sa0);
            let nz1 = vtstq_u16(sa1, sa1);
            let wmask = vcombine_u8(vmovn_u16(nz0), vmovn_u16(nz1));
            vst1q_u8(
                ptr.cast::<u8>(),
                vbslq_u8(wmask, vreinterpretq_u8_u32(out), px),
            );
        }
    }
    blit_alpha_row_scalar(dt, mt, op, rb, g, ta);
}

#[inline]
pub(crate) fn blit_alpha_row_scalar(
    dst: &mut [PixelArgb8888],
    mask: &[u8],
    op: PixelArgb8888,
    rb: u32,
    g: u32,
    ta: u32,
) {
    let n = dst.len().min(mask.len());
    let (dc, dt) = dst[..n].as_chunks_mut::<8>();
    let (mc, mt) = mask[..n].as_chunks::<8>();
    let mix = |d: &mut PixelArgb8888, m: u8| {
        if m == 0 {
            return;
        }
        let sa = if ta == 255 {
            m as u32
        } else {
            div255(m as u32 * ta)
        };
        if sa == 255 {
            *d = op;
        } else if sa > 0 {
            d.0 = swar_mix(d.0, rb, g, sa);
        }
    };
    for (d8, m8) in dc.iter_mut().zip(mc) {
        if u64::from_ne_bytes(*m8) != 0 {
            for (d, &m) in d8.iter_mut().zip(m8) {
                mix(d, m);
            }
        }
    }
    for (d, &m) in dt.iter_mut().zip(mt) {
        mix(d, m);
    }
}

pub fn blit_alpha_row(
    dst: &mut [PixelArgb8888],
    mask: &[u8],
    op: PixelArgb8888,
    rb: u32,
    g: u32,
    ta: u32,
) {
    #[cfg(target_arch = "x86_64")]
    if dst.len().min(mask.len()) >= 32 && std::is_x86_feature_detected!("avx2") {
        unsafe { blit_alpha_row_avx2(dst, mask, op, rb, g, ta) };
        return;
    }
    #[cfg(target_arch = "aarch64")]
    if dst.len().min(mask.len()) >= 16 {
        unsafe { blit_alpha_row_neon(dst, mask, op, rb, g, ta) };
        return;
    }
    #[allow(unreachable_code)]
    blit_alpha_row_scalar(dst, mask, op, rb, g, ta);
}

#[cfg(feature = "slint")]
mod slint_adapter {
    use super::*;
    use i_slint_core::api::{PhysicalPosition, PhysicalSize};
    use i_slint_core::{Brush, Color};
    use i_slint_renderer_software::{
        DrawRectangleArgs, DrawTextureArgs, PhysicalRegion, PremultipliedRgbaColor,
        RenderingRotation, TargetPixel, TargetPixelBuffer, TexturePixelFormat,
    };

    impl From<PremultipliedRgbaColor> for PremulColor {
        #[inline(always)]
        fn from(c: PremultipliedRgbaColor) -> Self {
            Self {
                red: c.red,
                green: c.green,
                blue: c.blue,
                alpha: c.alpha,
            }
        }
    }

    impl From<RenderingRotation> for Rotation {
        #[inline(always)]
        fn from(r: RenderingRotation) -> Self {
            match r {
                RenderingRotation::Rotate90 => Self::Deg90,
                RenderingRotation::Rotate180 => Self::Deg180,
                RenderingRotation::Rotate270 => Self::Deg270,
                _ => Self::Deg0,
            }
        }
    }

    impl From<Rotation> for RenderingRotation {
        #[inline(always)]
        fn from(r: Rotation) -> Self {
            match r {
                Rotation::Deg90 => Self::Rotate90,
                Rotation::Deg180 => Self::Rotate180,
                Rotation::Deg270 => Self::Rotate270,
                Rotation::Deg0 => Self::NoRotation,
            }
        }
    }

    impl TargetPixel for PixelArgb8888 {
        fn from_rgb(r: u8, g: u8, b: u8) -> Self {
            Self::from_rgb_u8(r, g, b)
        }
        fn background() -> Self {
            Self(0xff00_0000)
        }
        fn blend(&mut self, c: PremultipliedRgbaColor) {
            self.blend_premul(c.into());
        }
        fn blend_slice(s: &mut [Self], c: PremultipliedRgbaColor) {
            blend_span_premul(s, c.into());
        }
    }

    fn scale_c(c: Color, a: u8) -> PremulColor {
        if a == 255 {
            let pm: PremultipliedRgbaColor = c.into();
            return pm.into();
        }
        let pm: PremultipliedRgbaColor = Color::from_argb_u8(
            ((c.alpha() as u16 * a as u16) / 255) as u8,
            c.red(),
            c.green(),
            c.blue(),
        )
        .into();
        pm.into()
    }

    fn box_of(p: PhysicalPosition, s: PhysicalSize) -> [i32; 4] {
        [
            p.x,
            p.y,
            p.x.saturating_add(s.width as i32),
            p.y.saturating_add(s.height as i32),
        ]
    }

    fn hits(bx: [i32; 4], clip: &PhysicalRegion) -> bool {
        let sz = clip.bounding_box_size();
        sz.width > 0 && sz.height > 0 && isect(bx, box_of(clip.bounding_box_origin(), sz)).is_some()
    }

    /// Slint `TargetPixelBuffer` delegating directly to `Canvas2d` SWAR/AVX2 fast paths.
    pub struct SolionPixelBuffer<'a> {
        pub pixels: &'a mut [PixelArgb8888],
        pub stride: usize,
        pub width: i32,
        pub height: i32,
    }

    impl SolionPixelBuffer<'_> {
        fn canvas(&mut self) -> Canvas2d<'_> {
            Canvas2d::new(self.pixels, self.stride, self.width, self.height)
        }
    }

    impl TargetPixelBuffer for SolionPixelBuffer<'_> {
        type TargetPixel = PixelArgb8888;
        fn line_slice(&mut self, y: usize) -> &mut [Self::TargetPixel] {
            &mut self.pixels[y * self.stride..y * self.stride + self.width as usize]
        }
        fn num_lines(&self) -> usize {
            self.height.max(0) as usize
        }

        fn fill_background(&mut self, brush: &Brush, region: &PhysicalRegion) -> bool {
            let Brush::SolidColor(color) = brush else {
                return false;
            };
            let (mut bg, sz) = (PixelArgb8888::background(), region.bounding_box_size());
            if sz.width == 0 || sz.height == 0 {
                return true;
            }
            bg.blend((*color).into());
            for (p, s) in region.iter() {
                let Some([x0, y0, x1, y1]) = isect(box_of(p, s), [0, 0, self.width, self.height])
                else {
                    continue;
                };
                for y in y0 as usize..y1 as usize {
                    self.pixels[y * self.stride + x0 as usize..y * self.stride + x1 as usize]
                        .fill(bg);
                }
            }
            true
        }

        fn draw_rectangle(&mut self, a: &DrawRectangleArgs, clip: &PhysicalRegion) -> bool {
            if !a.x.is_finite()
                || !a.y.is_finite()
                || !a.width.is_finite()
                || !a.height.is_finite()
                || a.width <= 0.0
                || a.height <= 0.0
            {
                return true;
            }
            let rads = [
                a.top_left_radius,
                a.top_right_radius,
                a.bottom_right_radius,
                a.bottom_left_radius,
            ];
            let rounded = rads.iter().any(|&r| r > 0.0);
            let solid = matches!(a.background, Brush::SolidColor(_))
                && (a.border_width <= 0.0 || matches!(a.border, Brush::SolidColor(_)));
            if !solid {
                return false;
            }
            if rounded {
                let ints = [
                    a.x, a.y, a.width, a.height, rads[0], rads[1], rads[2], rads[3],
                ]
                .iter()
                .all(|v| v.is_finite() && v.fract() == 0.0);
                if a.border_width <= 0.0 && ints {
                    let (ox0, oy0, w, h) =
                        (a.x as i32, a.y as i32, a.width as i32, a.height as i32);
                    let [tl, tr, br, bl] = rads.map(|r| (r as i32).max(0));
                    if tl + tr <= w && bl + br <= w && tl.max(tr) + bl.max(br) <= h {
                        if a.alpha == 0 || !hits([ox0, oy0, ox0 + w, oy0 + h], clip) {
                            return true;
                        }
                        let pm = scale_c(a.background.color(), a.alpha);
                        let mut cv = self.canvas();
                        for (p, s) in clip.iter() {
                            cv.draw_rounded_clipped(
                                [ox0, oy0, ox0 + w, oy0 + h],
                                [tl, tr, br, bl],
                                pm,
                                box_of(p, s),
                            );
                        }
                        return true;
                    }
                }
                return false;
            }
            let [ox0, oy0, ox1, oy1] = [
                a.x.round() as i32,
                a.y.round() as i32,
                (a.x + a.width).round() as i32,
                (a.y + a.height).round() as i32,
            ];
            if a.alpha == 0 || !hits([ox0, oy0, ox1, oy1], clip) {
                return true;
            }
            let (f, mut bd) = (
                scale_c(a.background.color(), a.alpha),
                scale_c(a.border.color(), a.alpha),
            );
            let bw = if bd.alpha == 0 {
                0
            } else {
                (a.border_width.max(0.0) as i16) as i32
            };
            if bw > 0 && bd.alpha < 255 {
                let (ba, inv) = (bd.alpha as u16, 255 - bd.alpha as u16);
                bd = PremulColor {
                    red: (f.red as u16 * inv / 255) as u8 + bd.red,
                    green: (f.green as u16 * inv / 255) as u8 + bd.green,
                    blue: (f.blue as u16 * inv / 255) as u8 + bd.blue,
                    alpha: (f.alpha as u16 + ba - f.alpha as u16 * ba / 255) as u8,
                };
            }
            let [ix0, iy0, ix1, iy1] = [
                ox0.saturating_add(bw),
                oy0.saturating_add(bw),
                ox1.saturating_sub(bw),
                oy1.saturating_sub(bw),
            ];
            let mut cv = self.canvas();
            for (p, s) in clip.iter() {
                let cr = box_of(p, s);
                cv.fill_box_clipped([ix0, iy0, ix1, iy1], cr, f);
                if bw > 0 && bd.alpha > 0 {
                    for strip in [
                        [ox0, oy0, ox1, iy0],
                        [ox0, iy1, ox1, oy1],
                        [ox0, iy0, ix0, iy1],
                        [ix1, iy0, ox1, iy1],
                    ] {
                        cv.fill_box_clipped(strip, cr, bd);
                    }
                }
            }
            true
        }

        fn draw_texture(&mut self, t: &DrawTextureArgs, clip: &PhysicalRegion) -> bool {
            let src = t.source();
            let bpp = match src.pixel_format {
                TexturePixelFormat::AlphaMap => 1,
                TexturePixelFormat::Rgb if t.colorize.is_none() => 3,
                TexturePixelFormat::Rgba | TexturePixelFormat::RgbaPremultiplied
                    if t.colorize.is_none() =>
                {
                    4
                }
                _ => return false,
            };
            if t.rotation != RenderingRotation::NoRotation
                || t.tiling.is_some()
                || src.width as usize != t.dst_width
                || src.height as usize != t.dst_height
            {
                return false;
            }
            let (dx0, dy0) = (t.dst_x as i32, t.dst_y as i32);
            let dbox = [
                dx0,
                dy0,
                dx0.saturating_add(t.dst_width as i32),
                dy0.saturating_add(t.dst_height as i32),
            ];
            if t.alpha == 0 || !hits(dbox, clip) {
                return true;
            }
            let c = t.colorize.unwrap_or_default();
            for (p, s) in clip.iter() {
                let Some([x0, y0, x1, y1]) = isect(dbox, box_of(p, s))
                    .and_then(|r| isect(r, [0, 0, self.width, self.height]))
                else {
                    continue;
                };
                let (w, sx0) = ((x1 - x0) as usize, (x0 - dx0) as usize * bpp);
                for y in y0..y1 {
                    let off = (y - dy0) as usize * src.byte_stride + sx0;
                    if let Some(row) = src.data.get(off..off + w * bpp) {
                        blit_tex_row(
                            src.pixel_format,
                            &mut self.pixels[y as usize * self.stride + x0 as usize..][..w],
                            row,
                            c,
                            t.alpha,
                        );
                    }
                }
            }
            true
        }
    }

    fn blit_tex_row(
        fmt: TexturePixelFormat,
        dst: &mut [PixelArgb8888],
        src: &[u8],
        c: Color,
        alpha: u8,
    ) {
        match fmt {
            TexturePixelFormat::AlphaMap => {
                let op = PixelArgb8888::from_rgb_u8(c.red(), c.green(), c.blue());
                blit_alpha_row(
                    dst,
                    src,
                    op,
                    ((c.red() as u32) << 16) | c.blue() as u32,
                    c.green() as u32,
                    alpha as u32,
                );
            }
            TexturePixelFormat::Rgb => {
                for (d, s) in dst.iter_mut().zip(src.as_chunks::<3>().0) {
                    if alpha == 255 {
                        *d = PixelArgb8888::from_rgb_u8(s[0], s[1], s[2]);
                    } else {
                        d.0 = swar_mix(
                            d.0,
                            ((s[0] as u32) << 16) | s[2] as u32,
                            s[1] as u32,
                            alpha as u32,
                        );
                    }
                }
            }
            TexturePixelFormat::Rgba => {
                for (d, s) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
                    let sa = if alpha == 255 {
                        s[3] as u32
                    } else {
                        div255(s[3] as u32 * alpha as u32)
                    };
                    if sa == 255 {
                        *d = PixelArgb8888::from_rgb_u8(s[0], s[1], s[2]);
                    } else if sa > 0 {
                        d.0 = swar_mix(d.0, ((s[0] as u32) << 16) | s[2] as u32, s[1] as u32, sa);
                    }
                }
            }
            TexturePixelFormat::RgbaPremultiplied => {
                for (d, s) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
                    if s[3] == 0 {
                        continue;
                    }
                    let pm = PremulColor {
                        red: s[0],
                        green: s[1],
                        blue: s[2],
                        alpha: s[3],
                    }
                    .scale_alpha(alpha);
                    d.blend_premul(pm);
                }
            }
            _ => {}
        }
    }
}

#[cfg(feature = "slint")]
pub use slint_adapter::SolionPixelBuffer;

#[cfg(test)]
mod tests {
    use super::*;

    fn ref_blend(dst: u32, c: PremulColor) -> u32 {
        if c.alpha == 0 {
            return dst;
        }
        if c.alpha == 255 {
            return PixelArgb8888::from_rgb_u8(c.red, c.green, c.blue).0;
        }
        let (inv, sr, sg, sb) = (
            (255 - c.alpha) as u32,
            c.red.min(c.alpha) as u32,
            c.green.min(c.alpha) as u32,
            c.blue.min(c.alpha) as u32,
        );
        let ch = |v: u32| (((v & 0xff) * inv) as f32 / 255.0).round() as u32;
        0xff00_0000 | ((ch(dst >> 16) + sr) << 16) | ((ch(dst >> 8) + sg) << 8) | (ch(dst) + sb)
    }

    #[test]
    fn div255_and_swar_blend_exact() {
        for x in 0..=65025 {
            assert_eq!(div255(x), (x as f32 / 255.0).round() as u32);
        }
        for a in 0u8..=255 {
            for &dst in &[0xff00_0000, 0xffff_ffff, 0xfffe_01ff, 0xff01_80fe] {
                let c = PremulColor {
                    red: a / 2,
                    green: a / 3,
                    blue: a,
                    alpha: a,
                };
                let mut px = PixelArgb8888(dst);
                px.blend_premul(c);
                assert_eq!(px.0, ref_blend(dst, c));
            }
        }
        let (mut over, bad) = (
            PixelArgb8888(0xfffe_01ff),
            PremulColor {
                red: 255,
                green: 255,
                blue: 255,
                alpha: 10,
            },
        );
        over.blend_premul(bad);
        assert_eq!(over.0, ref_blend(0xfffe_01ff, bad));
    }

    #[test]
    fn blend_slice_4wide_matches_scalar_and_alpha_row_skips_zeros() {
        let c = PremulColor {
            red: 90,
            green: 40,
            blue: 120,
            alpha: 128,
        };
        let edges = [0xff00_0000u32, 0xffff_ffff, 0xfffe_01ff, 0xff01_80fe];
        for len in [0, 1, 3, 4, 7, 8, 9, 15, 16, 31, 32, 64, 257] {
            let base: Vec<_> = (0..len)
                .map(|i| {
                    PixelArgb8888(if i < 4 {
                        edges[i]
                    } else {
                        0xff00_0000 | ((i as u32 * 0x1337) & 0xff_ffff)
                    })
                })
                .collect();
            let (mut a, mut b) = (base.clone(), base);
            blend_span_premul(&mut a, c);
            b.iter_mut().for_each(|p| p.blend_premul(c));
            assert_eq!(a, b, "len={len}");
        }
        let (mut dst, mut mask) = (vec![PixelArgb8888(0xff10_2030); 20], vec![0u8; 20]);
        (mask[9], mask[17]) = (128, 255);
        blit_alpha_row(
            &mut dst,
            &mask,
            PixelArgb8888(0xffff_0000),
            0x00ff_0000,
            0,
            255,
        );
        assert!(
            dst[0].0 == 0xff10_2030
                && dst[8].0 == 0xff10_2030
                && dst[9].0 != 0xff10_2030
                && dst[17].0 == 0xffff_0000
        );
        let rgba = u32::from_le_bytes([0x12, 0x34, 0x56, 0x78]);
        assert_eq!(rgba_word_to_argb(rgba), 0xff12_3456);
        let bgra = u32::from_le_bytes([0x56, 0x34, 0x12, 0x78]);
        assert_eq!(bgra_word_to_argb(bgra), 0xff12_3456);
    }

    #[test]
    fn scroll_rect_expose_matches_reference_in_all_directions() {
        let (w, h) = (16usize, 12usize);
        let vp = Rect::new(2, 2, 10, 8);
        let make_buf = || {
            (0..w * h)
                .map(|i| PixelArgb8888(0xff00_0000 | (i as u32 * 13)))
                .collect::<Vec<_>>()
        };
        for (dx, dy) in [(0, 2), (0, -3), (2, 0), (-3, 0), (2, 1), (-1, -2)] {
            let orig = make_buf();
            let mut got = orig.clone();
            let mut cv = Canvas2d::new(&mut got, w, w as i32, h as i32);
            let exposed = cv.scroll_rect_expose(vp, dx, dy);
            assert!(!exposed.is_empty());
            for y in 0..h {
                for x in 0..w {
                    let in_vp = (2..12).contains(&x) && (2..10).contains(&y);
                    if !in_vp {
                        assert_eq!(got[y * w + x], orig[y * w + x], "outside vp ({dx},{dy})");
                        continue;
                    }
                    let sx = x as i32 - dx;
                    let sy = y as i32 - dy;
                    let from_overlap = (2..12).contains(&sx) && (2..10).contains(&sy);
                    if from_overlap {
                        assert_eq!(
                            got[y * w + x],
                            orig[sy as usize * w + sx as usize],
                            "overlap ({dx},{dy}) at ({x},{y})"
                        );
                    } else {
                        let covered = exposed.as_slice().iter().any(|r| {
                            x >= r.x as usize
                                && x < (r.x + r.width) as usize
                                && y >= r.y as usize
                                && y < (r.y + r.height) as usize
                        });
                        assert!(covered, "uncovered exposed pixel ({x},{y}) for ({dx},{dy})");
                    }
                }
            }
        }
    }
}
