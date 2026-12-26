//! Wide SWAR/AVX2 `0xAARRGGBB` blending & Slint `TargetPixelBuffer` fast paths.

use i_slint_core::api::{PhysicalPosition, PhysicalSize};
use i_slint_core::{Brush, Color};
use i_slint_renderer_software::{
    DrawRectangleArgs, DrawTextureArgs, PhysicalRegion, PremultipliedRgbaColor, RenderingRotation,
    TargetPixel, TargetPixelBuffer, TexturePixelFormat,
};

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
}

#[inline(always)]
pub const fn div255(x: u32) -> u32 {
    (x + 128 + ((x + 128) >> 8)) >> 8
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
fn pack_pm(c: PremultipliedRgbaColor) -> (u32, u32, u32) {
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

fn blend_span(s: &mut [PixelArgb8888], inv: u32, rb: u32, g: u32) {
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx2") {
        unsafe { blend_avx2(s, inv, rb, g) };
        return;
    }
    blend_4wide(s, inv, rb, g);
}

impl TargetPixel for PixelArgb8888 {
    fn from_rgb(r: u8, g: u8, b: u8) -> Self {
        Self::from_rgb_u8(r, g, b)
    }
    fn background() -> Self {
        Self(0xff00_0000)
    }
    fn blend(&mut self, c: PremultipliedRgbaColor) {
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
    fn blend_slice(s: &mut [Self], c: PremultipliedRgbaColor) {
        if s.is_empty() || c.alpha == 0 {
            return;
        }
        if c.alpha == 255 {
            s.fill(Self::from_rgb_u8(c.red, c.green, c.blue));
            return;
        }
        let (inv, rb, g) = pack_pm(c);
        blend_span(s, inv, rb, g);
    }
}

fn scale_c(c: Color, a: u8) -> PremultipliedRgbaColor {
    if a == 255 {
        return c.into();
    }
    Color::from_argb_u8(
        ((c.alpha() as u16 * a as u16) / 255) as u8,
        c.red(),
        c.green(),
        c.blue(),
    )
    .into()
}
fn box_of(p: PhysicalPosition, s: PhysicalSize) -> [i32; 4] {
    [
        p.x,
        p.y,
        p.x.saturating_add(s.width as i32),
        p.y.saturating_add(s.height as i32),
    ]
}
fn isect(a: [i32; 4], b: [i32; 4]) -> Option<[i32; 4]> {
    let r = [
        a[0].max(b[0]),
        a[1].max(b[1]),
        a[2].min(b[2]),
        a[3].min(b[3]),
    ];
    (r[0] < r[2] && r[1] < r[3]).then_some(r)
}
fn hits(bx: [i32; 4], clip: &PhysicalRegion) -> bool {
    let sz = clip.bounding_box_size();
    sz.width > 0 && sz.height > 0 && isect(bx, box_of(clip.bounding_box_origin(), sz)).is_some()
}

pub struct SolionPixelBuffer<'a> {
    pub pixels: &'a mut [PixelArgb8888],
    pub stride: usize,
    pub width: i32,
    pub height: i32,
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

impl SolionPixelBuffer<'_> {
    fn blend_aa(&mut self, x: i32, y: i32, pm: PremultipliedRgbaColor, cov: u32) {
        if cov == 0 {
            return;
        }
        let c = PremultipliedRgbaColor {
            alpha: ((pm.alpha as u32 * cov) / 255) as u8,
            red: ((pm.red as u32 * cov) / 255) as u8,
            green: ((pm.green as u32 * cov) / 255) as u8,
            blue: ((pm.blue as u32 * cov) / 255) as u8,
        };
        self.pixels[y as usize * self.stride + x as usize].blend(c);
    }

    fn draw_rounded_solid(
        &mut self,
        outer: [i32; 4],
        rad: [i32; 4],
        pm: PremultipliedRgbaColor,
        clip: &PhysicalRegion,
    ) {
        let ([ox0, oy0, ox1, oy1], [tl, tr, br, bl]) = (outer, rad);
        let (top_h, bot_h) = (tl.max(tr), bl.max(br));
        if pm.alpha == 0 {
            return;
        }
        for (p, s) in clip.iter() {
            let cr = box_of(p, s);
            if top_h + bot_h < oy1 - oy0 {
                self.fill_box([ox0, oy0 + top_h, ox1, oy1 - bot_h], cr, pm);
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
                    self.fill_box([ox0 + le, y, ox1 - re, y + 1], cr, pm);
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
    }

    fn fill_box(&mut self, bx: [i32; 4], clip: [i32; 4], pm: PremultipliedRgbaColor) {
        if pm.alpha == 0 {
            return;
        }
        let Some([x0, y0, x1, y1]) =
            isect(bx, clip).and_then(|r| isect(r, [0, 0, self.width, self.height]))
        else {
            return;
        };
        let (x0, y0, x1, y1) = (x0 as usize, y0 as usize, x1 as usize, y1 as usize);
        if x0 == 0 && x1 == self.width as usize && self.stride == x1 {
            PixelArgb8888::blend_slice(&mut self.pixels[y0 * self.stride..y1 * self.stride], pm);
            return;
        }
        let ((inv, rb, g), px) = (
            pack_pm(pm),
            PixelArgb8888::from_rgb_u8(pm.red, pm.green, pm.blue),
        );
        for y in y0..y1 {
            let row = &mut self.pixels[y * self.stride + x0..y * self.stride + x1];
            if pm.alpha == 255 {
                row.fill(px);
            } else {
                blend_span(row, inv, rb, g);
            }
        }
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
                self.pixels[y * self.stride + x0 as usize..y * self.stride + x1 as usize].fill(bg);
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
                let (ox0, oy0, w, h) = (a.x as i32, a.y as i32, a.width as i32, a.height as i32);
                let [tl, tr, br, bl] = rads.map(|r| (r as i32).max(0));
                if tl + tr <= w && bl + br <= w && tl.max(tr) + bl.max(br) <= h {
                    if a.alpha == 0 || !hits([ox0, oy0, ox0 + w, oy0 + h], clip) {
                        return true;
                    }
                    self.draw_rounded_solid(
                        [ox0, oy0, ox0 + w, oy0 + h],
                        [tl, tr, br, bl],
                        scale_c(a.background.color(), a.alpha),
                        clip,
                    );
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
            bd = PremultipliedRgbaColor {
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
        for (p, s) in clip.iter() {
            let cr = box_of(p, s);
            self.fill_box([ix0, iy0, ix1, iy1], cr, f);
            if bw > 0 && bd.alpha > 0 {
                for strip in [
                    [ox0, oy0, ox1, iy0],
                    [ox0, iy1, ox1, oy1],
                    [ox0, iy0, ix0, iy1],
                    [ix1, iy0, ox1, iy1],
                ] {
                    self.fill_box(strip, cr, bd);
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
            let Some([x0, y0, x1, y1]) =
                isect(dbox, box_of(p, s)).and_then(|r| isect(r, [0, 0, self.width, self.height]))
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
                let pm = if alpha == 255 {
                    PremultipliedRgbaColor {
                        red: s[0],
                        green: s[1],
                        blue: s[2],
                        alpha: s[3],
                    }
                } else {
                    let a = alpha as u32;
                    PremultipliedRgbaColor {
                        red: div255(s[0] as u32 * a) as u8,
                        green: div255(s[1] as u32 * a) as u8,
                        blue: div255(s[2] as u32 * a) as u8,
                        alpha: div255(s[3] as u32 * a) as u8,
                    }
                };
                d.blend(pm);
            }
        }
        _ => {}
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

#[cfg(test)]
mod tests {
    use super::*;

    fn ref_blend(dst: u32, c: PremultipliedRgbaColor) -> u32 {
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
                let c = PremultipliedRgbaColor {
                    red: a / 2,
                    green: a / 3,
                    blue: a,
                    alpha: a,
                };
                let mut px = PixelArgb8888(dst);
                px.blend(c);
                assert_eq!(px.0, ref_blend(dst, c));
            }
        }
        let (mut over, bad) = (
            PixelArgb8888(0xfffe_01ff),
            PremultipliedRgbaColor {
                red: 255,
                green: 255,
                blue: 255,
                alpha: 10,
            },
        );
        over.blend(bad);
        assert_eq!(over.0, ref_blend(0xfffe_01ff, bad));
    }

    #[test]
    fn blend_slice_4wide_matches_scalar_and_alpha_row_skips_zeros() {
        let c = PremultipliedRgbaColor {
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
            PixelArgb8888::blend_slice(&mut a, c);
            b.iter_mut().for_each(|p| p.blend(c));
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
    }
}
