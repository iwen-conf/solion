//! CPUI-style SWAR `0xAARRGGBB` pixel blending for Slint's `SoftwareRenderer`.
//!
//! Slint passes **premultiplied** colors into [`TargetPixel::blend`], unlike CPUI's
//! internal non-premultiplied `mix()` helper. This module packs red and blue into a
//! single 32-bit multiply, replaces `/ 255` with exact shift arithmetic (`div255`),
//! and adds the already-premultiplied source channels directly.

use i_slint_renderer_software::{PremultipliedRgbaColor, TargetPixel};

/// Native little-endian `0xAARRGGBB` pixel (memory order `[B, G, R, A]`).
///
/// Matches Allwinner Sunxi DE2 `DISP_FORMAT_ARGB_8888` directly without byte conversion.
#[repr(transparent)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct PixelArgb8888(pub u32);

impl PixelArgb8888 {
    /// Packs opaque RGB channels into `0xFFRRGGBB`.
    #[inline(always)]
    pub const fn from_rgb_u8(red: u8, green: u8, blue: u8) -> Self {
        Self(0xff00_0000 | ((red as u32) << 16) | ((green as u32) << 8) | (blue as u32))
    }

    /// Returns the raw `0xAARRGGBB` value.
    #[inline(always)]
    pub const fn as_u32(self) -> u32 {
        self.0
    }
}

/// Computes `round(x / 255)` with zero divisions. Exact for all `x` in `0..=65025`.
#[inline(always)]
pub const fn div255(x: u32) -> u32 {
    (x + 128 + ((x + 128) >> 8)) >> 8
}

/// Blends an already-premultiplied source color over `dst` using SWAR RB lane packing.
///
/// Callers must ensure `src_rb` and `src_g` contain premultiplied channels clamped to
/// `alpha` (`<= 255 - inv_a`) so neither 16-bit lane can overflow or bleed.
#[inline(always)]
pub const fn swar_blend_premultiplied(dst: u32, inv_a: u32, src_rb: u32, src_g: u32) -> u32 {
    let rb = (dst & 0x00ff_00ff) * inv_a + 0x0080_0080;
    let rb = (((rb + ((rb >> 8) & 0x00ff_00ff)) >> 8) & 0x00ff_00ff) + src_rb;
    let g_tmp = ((dst >> 8) & 0xff) * inv_a + 128;
    let g = ((g_tmp + (g_tmp >> 8)) >> 8) + src_g;
    0xff00_0000 | rb | (g << 8)
}

#[inline(always)]
const fn pack_premultiplied(color: PremultipliedRgbaColor) -> (u32, u32, u32) {
    let a = color.alpha;
    let r = if color.red > a { a } else { color.red } as u32;
    let g = if color.green > a { a } else { color.green } as u32;
    let b = if color.blue > a { a } else { color.blue } as u32;
    let inv_a = (u8::MAX - a) as u32;
    let src_rb = (r << 16) | b;
    (inv_a, src_rb, g)
}

#[inline(always)]
fn blend_span_scalar(slice: &mut [PixelArgb8888], inv_a: u32, src_rb: u32, src_g: u32) {
    for px in slice {
        px.0 = swar_blend_premultiplied(px.0, inv_a, src_rb, src_g);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn blend_span_avx2(slice: &mut [PixelArgb8888], inv_a: u32, src_rb: u32, src_g: u32) {
    blend_span_scalar(slice, inv_a, src_rb, src_g);
}

#[inline]
fn blend_span(slice: &mut [PixelArgb8888], inv_a: u32, src_rb: u32, src_g: u32) {
    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 availability was verified at runtime right above.
            unsafe {
                blend_span_avx2(slice, inv_a, src_rb, src_g);
            }
            return;
        }
    }
    blend_span_scalar(slice, inv_a, src_rb, src_g);
}

impl TargetPixel for PixelArgb8888 {
    #[inline(always)]
    fn from_rgb(red: u8, green: u8, blue: u8) -> Self {
        Self::from_rgb_u8(red, green, blue)
    }

    #[inline(always)]
    fn background() -> Self {
        Self(0xff00_0000)
    }

    #[inline(always)]
    fn blend(&mut self, color: PremultipliedRgbaColor) {
        if color.alpha == 0 {
            return;
        }
        if color.alpha == u8::MAX {
            *self = Self::from_rgb_u8(color.red, color.green, color.blue);
            return;
        }
        let (inv_a, src_rb, src_g) = pack_premultiplied(color);
        self.0 = swar_blend_premultiplied(self.0, inv_a, src_rb, src_g);
    }

    #[inline]
    fn blend_slice(slice: &mut [Self], color: PremultipliedRgbaColor) {
        if slice.is_empty() || color.alpha == 0 {
            return;
        }
        if color.alpha == u8::MAX {
            slice.fill(Self::from_rgb_u8(color.red, color.green, color.blue));
            return;
        }
        let (inv_a, src_rb, src_g) = pack_premultiplied(color);
        blend_span(slice, inv_a, src_rb, src_g);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_blend(dst: u32, color: PremultipliedRgbaColor) -> u32 {
        if color.alpha == 0 {
            return dst;
        }
        if color.alpha == u8::MAX {
            return 0xff00_0000
                | ((color.red as u32) << 16)
                | ((color.green as u32) << 8)
                | (color.blue as u32);
        }
        let a = color.alpha;
        let inv_a = (u8::MAX - a) as u32;
        let dr = (dst >> 16) & 0xff;
        let dg = (dst >> 8) & 0xff;
        let db = dst & 0xff;
        let sr = color.red.min(a) as u32;
        let sg = color.green.min(a) as u32;
        let sb = color.blue.min(a) as u32;
        let r = ((dr * inv_a) as f32 / 255.0).round() as u32 + sr;
        let g = ((dg * inv_a) as f32 / 255.0).round() as u32 + sg;
        let b = ((db * inv_a) as f32 / 255.0).round() as u32 + sb;
        0xff00_0000 | (r << 16) | (g << 8) | b
    }

    #[test]
    fn div255_is_exact_over_full_domain() {
        for x in 0..=255 * 255 {
            assert_eq!(div255(x), (x as f32 / 255.0).round() as u32, "x={x}");
        }
    }

    #[test]
    fn swar_blend_matches_reference_across_alphas_and_channels() {
        let mut seed = 0x1357_9bdf_u32;
        let mut next = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            seed
        };

        let boundary_dsts = [
            0xff00_0000,
            0xffff_ffff,
            0xffff_0000,
            0xff00_ff00,
            0xff00_00ff,
            0xff01_80fe,
            0xfffe_7f01,
        ];

        for alpha in 0u8..=255 {
            for &dst in &boundary_dsts {
                let sample_levels = [0u8, alpha / 2, alpha];
                for &sr in &sample_levels {
                    for &sb in &sample_levels {
                        let sg = (alpha / 3).min(alpha);
                        let color = PremultipliedRgbaColor {
                            red: sr,
                            green: sg,
                            blue: sb,
                            alpha,
                        };
                        let mut px = PixelArgb8888(dst);
                        px.blend(color);
                        assert_eq!(
                            px.0,
                            reference_blend(dst, color),
                            "dst={dst:#010x} color={color:?}"
                        );
                    }
                }
            }

            for _ in 0..32 {
                let dst = 0xff00_0000 | (next() & 0x00ff_ffff);
                let a = alpha as u16;
                let color = PremultipliedRgbaColor {
                    red: (((next() & 0xff) * a as u32) / 255) as u8,
                    green: (((next() & 0xff) * a as u32) / 255) as u8,
                    blue: (((next() & 0xff) * a as u32) / 255) as u8,
                    alpha,
                };
                let mut px = PixelArgb8888(dst);
                px.blend(color);
                assert_eq!(px.0, reference_blend(dst, color));
            }
        }
    }

    #[test]
    fn overbright_premultiplied_color_never_overflows_lanes() {
        let mut px = PixelArgb8888(0xffff_ffff);
        let invalid = PremultipliedRgbaColor {
            red: 255,
            green: 255,
            blue: 255,
            alpha: 10,
        };
        px.blend(invalid);
        assert_eq!(px.0, 0xffff_ffff);

        let mut px2 = PixelArgb8888(0xfffe_01ff);
        let invalid2 = PremultipliedRgbaColor {
            red: 240,
            green: 200,
            blue: 250,
            alpha: 12,
        };
        px2.blend(invalid2);
        assert_eq!(px2.0, reference_blend(0xfffe_01ff, invalid2));
    }

    #[test]
    fn blend_slice_matches_per_pixel_blend_on_simd_boundaries() {
        let lengths = [0usize, 1, 3, 7, 8, 15, 16, 31, 64, 257];
        let colors = [
            PremultipliedRgbaColor {
                red: 0,
                green: 0,
                blue: 0,
                alpha: 0,
            },
            PremultipliedRgbaColor {
                red: 120,
                green: 40,
                blue: 90,
                alpha: 128,
            },
            PremultipliedRgbaColor {
                red: 18,
                green: 180,
                blue: 240,
                alpha: 255,
            },
        ];

        for &len in &lengths {
            let base: Vec<PixelArgb8888> = (0..len)
                .map(|i| {
                    let v = (i as u32).wrapping_mul(0x0013_3729) & 0x00ff_ffff;
                    PixelArgb8888(0xff00_0000 | v)
                })
                .collect();
            for &color in &colors {
                let mut via_slice = base.clone();
                let mut via_scalar = base.clone();
                PixelArgb8888::blend_slice(&mut via_slice, color);
                for px in &mut via_scalar {
                    px.blend(color);
                }
                assert_eq!(via_slice, via_scalar, "len={len} color={color:?}");
            }
        }
    }
}
