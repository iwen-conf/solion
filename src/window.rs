//! Framework-agnostic double-buffered [`FrameComposer`], seqlock telemetry, and optional Slint adapter.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use crate::damage::{self, DamageRegion, Point, Rect, SavedCursorPatch};
use crate::disp2::DisplaySurface;
use crate::error::Error;
use crate::pixel::{Canvas2d, PixelArgb8888};

static TEL_SEQ: AtomicU64 = AtomicU64::new(0);
static TEL: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PresentMode {
    ShadowDirty,
    #[default]
    DirectDmaBuf,
}

impl PresentMode {
    pub fn from_env() -> Self {
        let s = std::env::var("SOLION_PRESENT_MODE")
            .or_else(|_| std::env::var("SLINT_DISP2_PRESENT_MODE"))
            .unwrap_or_default()
            .to_ascii_lowercase();
        if matches!(s.as_str(), "shadow" | "shadow_dirty") {
            Self::ShadowDirty
        } else {
            Self::DirectDmaBuf
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FrameTelemetry {
    pub frame_index: u64,
    pub mode: PresentMode,
    pub presented: bool,
    pub render_us: u64,
    pub present_us: u64,
    pub frame_interval_us: u64,
    pub dirty_rects: usize,
    pub dirty_bytes: usize,
}

impl FrameTelemetry {
    pub fn render_ms(&self) -> f32 {
        self.render_us as f32 / 1000.0
    }
    pub fn present_ms(&self) -> f32 {
        self.present_us as f32 / 1000.0
    }
    fn skip(frame_index: u64, mode: PresentMode, render_us: u64) -> Self {
        Self {
            frame_index,
            mode,
            render_us,
            ..Default::default()
        }
    }
    fn done(i: u64, mode: PresentMode, r_us: u64, p_us: u64, dr: usize, db: usize) -> Self {
        Self {
            frame_index: i,
            mode,
            presented: true,
            render_us: r_us,
            present_us: p_us,
            frame_interval_us: 0,
            dirty_rects: dr,
            dirty_bytes: db,
        }
    }
}

fn elapsed_us(t: Instant) -> u64 {
    t.elapsed().as_micros().min(u64::MAX as u128) as u64
}

pub fn last_telemetry() -> Option<FrameTelemetry> {
    for _ in 0..8 {
        let s = TEL_SEQ.load(Ordering::Acquire);
        if s == 0 || !s.is_multiple_of(2) {
            continue;
        }
        let v = [0, 1, 2, 3].map(|i| TEL[i].load(Ordering::Relaxed));
        std::sync::atomic::fence(Ordering::Acquire);
        if TEL_SEQ.load(Ordering::Relaxed) == s {
            let mode = if v[2] & (1 << 62) != 0 {
                PresentMode::DirectDmaBuf
            } else {
                PresentMode::ShadowDirty
            };
            return Some(FrameTelemetry {
                frame_index: v[0],
                mode,
                presented: v[2] & (1 << 63) != 0,
                render_us: v[1] >> 32,
                present_us: v[1] & 0xffff_ffff,
                frame_interval_us: v[2] & 0xffff_ffff,
                dirty_rects: (v[3] >> 32) as usize,
                dirty_bytes: (v[3] & 0xffff_ffff) as usize,
            });
        }
    }
    None
}

pub(crate) fn record_telemetry(t: FrameTelemetry) {
    let s = TEL_SEQ.load(Ordering::Relaxed).wrapping_add(1) | 1;
    let m = u32::MAX as u64;
    TEL_SEQ.store(s, Ordering::Release);
    TEL[0].store(t.frame_index, Ordering::Relaxed);
    TEL[1].store(
        (t.render_us.min(m) << 32) | t.present_us.min(m),
        Ordering::Relaxed,
    );
    let fl =
        (u64::from(t.presented) << 63) | (u64::from(t.mode == PresentMode::DirectDmaBuf) << 62);
    TEL[2].store(fl | t.frame_interval_us.min(m), Ordering::Relaxed);
    TEL[3].store(
        ((t.dirty_rects as u64).min(m) << 32) | (t.dirty_bytes as u64).min(m),
        Ordering::Relaxed,
    );
    TEL_SEQ.store(s.wrapping_add(1), Ordering::Release);
}

fn validate_external_frame(
    bytes_len: usize,
    byte_stride: usize,
    width: u32,
    height: u32,
    dst_w: u32,
    dst_h: u32,
    damage: Option<&[Rect]>,
) -> Result<DamageRegion, Error> {
    if width == 0 || height == 0 {
        return Err(Error::Other("frame dimensions must be non-zero".into()));
    }
    let min_stride = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| Error::Other("frame stride overflow".into()))?;
    if byte_stride < min_stride {
        return Err(Error::Other("byte_stride smaller than width * 4".into()));
    }
    let needed = (height as usize - 1)
        .checked_mul(byte_stride)
        .and_then(|v| v.checked_add(min_stride))
        .ok_or_else(|| Error::Other("frame buffer length overflow".into()))?;
    if bytes_len < needed {
        return Err(Error::Other("frame buffer too small".into()));
    }
    let (cw, ch) = (width.min(dst_w), height.min(dst_h));
    let mut reg = DamageRegion::EMPTY;
    match damage {
        None | Some([]) => return Ok(DamageRegion::full(cw, ch)),
        Some(rects) => {
            for r in rects {
                if let Some(clipped) =
                    Rect::clip_to_canvas(r.x as i32, r.y as i32, r.width, r.height, cw, ch)
                {
                    reg.add(clipped);
                }
            }
        }
    }
    Ok(reg)
}

/// Framework-agnostic double-buffered compositor supporting zero-copy `DirectDmaBuf` delta sync
/// and `ShadowDirty` prefix/suffix trimmed uploads for Rust, Mygo, Slint, and C/C++ UIs.
pub struct FrameComposer {
    surface: Box<dyn DisplaySurface>,
    present_mode: PresentMode,
    render_buf: Vec<PixelArgb8888>,
    page_damage: [DamageRegion; 2],
    page_cursor: [Option<Rect>; 2],
    direct_unsynced: DamageRegion,
    cursor_patches: [Option<SavedCursorPatch>; 2],
    last_cursor: Option<Point>,
    last_at: Option<Instant>,
    init: bool,
    frames: u64,
}

impl FrameComposer {
    pub fn new(surface: Box<dyn DisplaySurface>, present_mode: PresentMode) -> Self {
        let (w, h) = (surface.width(), surface.height());
        Self {
            surface,
            present_mode,
            render_buf: Vec::new(),
            page_damage: [DamageRegion::full(w, h); 2],
            page_cursor: [None; 2],
            direct_unsynced: DamageRegion::EMPTY,
            cursor_patches: [None, None],
            last_cursor: None,
            last_at: None,
            init: false,
            frames: 0,
        }
    }

    pub fn width(&self) -> u32 {
        self.surface.width()
    }
    pub fn height(&self) -> u32 {
        self.surface.height()
    }
    pub fn stride_pixels(&self) -> usize {
        self.surface.stride_pixels()
    }
    pub fn backend_name(&self) -> &'static str {
        self.surface.backend_name()
    }
    pub fn present_mode(&self) -> PresentMode {
        self.present_mode
    }
    pub fn front_pixels(&self) -> Option<Vec<u32>> {
        self.surface.front_pixels()
    }
    pub fn flip_count(&self) -> u64 {
        self.surface.flip_count()
    }
    pub fn surface(&self) -> &dyn DisplaySurface {
        self.surface.as_ref()
    }
    pub fn surface_mut(&mut self) -> &mut dyn DisplaySurface {
        self.surface.as_mut()
    }

    fn next_interval(&mut self) -> u64 {
        let now = Instant::now();
        self.last_at.replace(now).map_or(0, |p| {
            now.duration_since(p).as_micros().min(u64::MAX as u128) as u64
        })
    }

    fn next_frame(&mut self) -> u64 {
        self.frames = self.frames.saturating_add(1);
        self.frames
    }

    /// Renders a frame via a user callback returning `(damage_region, reported_dirty_count, reported_bytes)`.
    pub fn render_with<F>(&mut self, cur: Option<Point>, draw: F) -> Result<FrameTelemetry, Error>
    where
        F: FnOnce(&mut [PixelArgb8888], usize, u32, u32) -> (DamageRegion, usize, usize),
    {
        let iv = self.next_interval();
        let mut t = match self.present_mode {
            PresentMode::ShadowDirty => self.render_shadow_with(cur, draw)?,
            PresentMode::DirectDmaBuf => self.render_direct_with(cur, draw)?,
        };
        t.frame_interval_us = iv;
        record_telemetry(t);
        Ok(t)
    }

    /// Renders a frame using the built-in SWAR/AVX2 [`Canvas2d`] immediate 2D rasterizer.
    pub fn render_canvas<F>(&mut self, cur: Option<Point>, draw: F) -> Result<FrameTelemetry, Error>
    where
        F: FnOnce(&mut Canvas2d<'_>) -> DamageRegion,
    {
        self.render_with(cur, |pixels, stride, w, h| {
            let mut cv = Canvas2d::new(pixels, stride, w as i32, h as i32);
            let reg = draw(&mut cv);
            let cnt = reg.rect_count();
            let bytes = reg
                .as_slice()
                .iter()
                .fold(0usize, |acc, r| acc.saturating_add(r.area() as usize * 4));
            (reg, cnt, bytes)
        })
    }

    /// Diff-presents an external RGBA (`[R, G, B, A]`, Mygo `*image.RGBA`) buffer.
    pub fn present_rgba(
        &mut self,
        rgba: &[u8],
        byte_stride: usize,
        width: u32,
        height: u32,
        damage: Option<&[Rect]>,
        cur: Option<Point>,
    ) -> Result<FrameTelemetry, Error> {
        self.present_packed(rgba, byte_stride, width, height, damage, cur, true)
    }

    /// Diff-presents an external premultiplied BGRA (`[B, G, R, A]`, Mygo `DamageSurface`) buffer.
    pub fn present_bgra(
        &mut self,
        bgra: &[u8],
        byte_stride: usize,
        width: u32,
        height: u32,
        damage: Option<&[Rect]>,
        cur: Option<Point>,
    ) -> Result<FrameTelemetry, Error> {
        self.present_packed(bgra, byte_stride, width, height, damage, cur, false)
    }

    #[allow(clippy::too_many_arguments)]
    fn present_packed(
        &mut self,
        src: &[u8],
        byte_stride: usize,
        width: u32,
        height: u32,
        damage: Option<&[Rect]>,
        cur: Option<Point>,
        is_rgba: bool,
    ) -> Result<FrameTelemetry, Error> {
        let (w, h) = (self.surface.width(), self.surface.height());
        let is_init = self.init;
        let req = validate_external_frame(src.len(), byte_stride, width, height, w, h, damage)?;
        self.render_with(cur, |dst, stride, dw, dh| {
            let region = if !is_init {
                DamageRegion::full(width.min(dw), height.min(dh))
            } else {
                req
            };
            let (actual, bytes) = if is_rgba {
                region.diff_copy_rgba_bytes(src, byte_stride, dst, stride)
            } else {
                region.diff_copy_bgra_bytes(src, byte_stride, dst, stride)
            };
            let cnt = actual.rect_count();
            (actual, cnt, bytes)
        })
    }

    fn render_shadow_with<F>(
        &mut self,
        cur: Option<Point>,
        draw: F,
    ) -> Result<FrameTelemetry, Error>
    where
        F: FnOnce(&mut [PixelArgb8888], usize, u32, u32) -> (DamageRegion, usize, usize),
    {
        let (w, h, stride) = (
            self.surface.width(),
            self.surface.height(),
            self.surface.stride_pixels(),
        );
        let px = (w as usize)
            .checked_mul(h as usize)
            .ok_or_else(|| Error::Other("size overflow".into()))?;
        let full = !self.init || self.render_buf.len() != px;
        let t_r = Instant::now();
        if self.render_buf.len() != px {
            let need = px.saturating_sub(self.render_buf.len());
            self.render_buf
                .try_reserve_exact(need)
                .map_err(|_| Error::Other("OOM".into()))?;
            self.render_buf.resize(px, PixelArgb8888::default());
        }
        let (dirty_reg, _, _) = draw(&mut self.render_buf, w as usize, w, h);
        let scene = if full {
            DamageRegion::full(w, h)
        } else {
            dirty_reg
        };
        let r_us = elapsed_us(t_r);
        if full {
            self.page_damage = [DamageRegion::full(w, h); 2];
            self.page_cursor = [None; 2];
        } else {
            for p in &mut self.page_damage {
                for &r in scene.as_slice() {
                    p.add(r);
                }
            }
        }
        let (pg, crect) = (
            self.surface.back_index() & 1,
            damage::cursor_rect(cur, w, h),
        );
        let cur_chg = self.page_cursor[pg] != crect || self.last_cursor != cur;
        let fi = self.next_frame();
        if !full && scene.is_empty() && !cur_chg {
            self.init = true;
            return Ok(FrameTelemetry::skip(fi, PresentMode::ShadowDirty, r_us));
        }
        if cur_chg {
            if let Some(o) = self.page_cursor[pg] {
                self.page_damage[pg].add(o);
            }
            if let Some(n) = crect {
                self.page_damage[pg].add(n);
            }
            self.page_cursor[pg] = crect;
        }
        let t_p = Instant::now();
        let back = self.surface.begin_back_write()?;
        let bytes = self.page_damage[pg].diff_copy_to_surface(&self.render_buf, w, back, stride);
        if !full && !cur_chg && bytes == 0 {
            self.page_damage[pg].clear();
            self.surface.abort_back_write();
            return Ok(FrameTelemetry::skip(fi, PresentMode::ShadowDirty, r_us));
        }
        if let Some(pos) = cur {
            let _ = damage::save_patch_and_draw(back, stride, w, h, pos);
        }
        self.surface.end_back_write_and_flip()?;
        let dr = self.page_damage[pg].rect_count();
        self.page_damage[pg].clear();
        self.last_cursor = cur;
        self.init = true;
        Ok(FrameTelemetry::done(
            fi,
            PresentMode::ShadowDirty,
            r_us,
            elapsed_us(t_p),
            dr,
            bytes,
        ))
    }

    fn render_direct_with<F>(
        &mut self,
        cur: Option<Point>,
        draw: F,
    ) -> Result<FrameTelemetry, Error>
    where
        F: FnOnce(&mut [PixelArgb8888], usize, u32, u32) -> (DamageRegion, usize, usize),
    {
        let (w, h, stride) = (
            self.surface.width(),
            self.surface.height(),
            self.surface.stride_pixels(),
        );
        let (full, pg, fi) = (!self.init, self.surface.back_index() & 1, self.next_frame());
        let t_r = Instant::now();
        let mut old_patch = self.cursor_patches[pg].take();
        let had = old_patch.is_some();
        if full {
            self.cursor_patches = [None, None];
            old_patch = None;
        }
        let unsynced = if full {
            DamageRegion::EMPTY
        } else {
            self.direct_unsynced
        };
        if !unsynced.is_empty() {
            self.surface.begin_back_write()?;
            let front_p = self.cursor_patches[pg ^ 1].clone();
            if let Err(e) = self.surface.sync_from_front(&unsynced, front_p.as_ref()) {
                self.surface.abort_back_write();
                return Err(e.into());
            }
            self.direct_unsynced = DamageRegion::EMPTY;
        }
        let (scene, dr, db) = {
            let back = self.surface.begin_back_write()?;
            if let Some(ref p) = old_patch {
                damage::restore_patch(back, stride, p);
            }
            let (reg, c, b) = draw(back, stride, w, h);
            if full {
                (DamageRegion::full(w, h), 1, (w as usize) * (h as usize) * 4)
            } else {
                (reg, c, b)
            }
        };
        let r_us = elapsed_us(t_r);
        let cur_chg = self.last_cursor != cur || (had && cur.is_none());
        if !full && dr == 0 && !cur_chg {
            self.surface.abort_back_write();
            return Ok(FrameTelemetry::skip(fi, PresentMode::DirectDmaBuf, r_us));
        }
        let t_p = Instant::now();
        if let Some(pos) = cur {
            let back = self.surface.begin_back_write()?;
            self.cursor_patches[pg] = damage::save_patch_and_draw(back, stride, w, h, pos);
        }
        self.surface.end_back_write_and_flip()?;
        self.direct_unsynced = scene;
        self.last_cursor = cur;
        self.init = true;
        Ok(FrameTelemetry::done(
            fi,
            PresentMode::DirectDmaBuf,
            r_us,
            elapsed_us(t_p),
            dr,
            db,
        ))
    }
}

#[cfg(feature = "slint")]
mod slint_adapter {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use i_slint_core::api::{PhysicalPosition, PhysicalSize, Window};
    use i_slint_core::platform::WindowAdapter;
    use i_slint_core::renderer::{Renderer, RendererSealed};
    use i_slint_renderer_software::{PhysicalRegion, RepaintBufferType, SoftwareRenderer};

    use super::*;
    use crate::pixel::SolionPixelBuffer;

    fn collect_dirty(dirty: &PhysicalRegion, w: u32, h: u32) -> (DamageRegion, usize, usize) {
        let (mut reg, mut cnt, mut px) = (DamageRegion::EMPTY, 0usize, 0usize);
        for (p, s) in dirty.iter() {
            if let Some(r) = Rect::clip_to_canvas(p.x, p.y, s.width, s.height, w, h) {
                reg.add(r);
                cnt += 1;
                px = px.saturating_add(r.width as usize * r.height as usize);
            }
        }
        (reg, cnt, px * 4)
    }

    pub struct SolionWindowAdapter {
        pub window: Rc<Window>,
        pub renderer: SoftwareRenderer,
        pub composer: RefCell<FrameComposer>,
        pub present_mode: PresentMode,
        pub needs_redraw: Cell<bool>,
    }

    impl SolionWindowAdapter {
        pub fn new(
            surface: Box<dyn DisplaySurface>,
            present_mode: PresentMode,
        ) -> Result<Rc<Self>, Error> {
            let a = Rc::<Self>::new_cyclic(|wk| Self {
                window: Rc::new(Window::new(wk.clone())),
                renderer: SoftwareRenderer::new_with_repaint_buffer_type(
                    RepaintBufferType::ReusedBuffer,
                ),
                composer: RefCell::new(FrameComposer::new(surface, present_mode)),
                present_mode,
                needs_redraw: Cell::new(true),
            });
            a.renderer
                .set_window_adapter(&(a.clone() as Rc<dyn WindowAdapter>));
            Ok(a)
        }

        pub fn render_frame(&self, cur: Option<PhysicalPosition>) -> Result<FrameTelemetry, Error> {
            let renderer = &self.renderer;
            self.composer
                .borrow_mut()
                .render_with(cur.map(Point::from), |pixels, stride, w, h| {
                    let mut tgt = SolionPixelBuffer {
                        pixels,
                        stride,
                        width: w as i32,
                        height: h as i32,
                    };
                    let dirty = renderer.render_into_buffer(&mut tgt);
                    collect_dirty(&dirty, w, h)
                })
        }

        pub fn front_pixels(&self) -> Option<Vec<u32>> {
            self.composer.borrow().front_pixels()
        }
        pub fn flip_count(&self) -> u64 {
            self.composer.borrow().flip_count()
        }
    }

    impl WindowAdapter for SolionWindowAdapter {
        fn window(&self) -> &Window {
            &self.window
        }
        fn renderer(&self) -> &dyn Renderer {
            &self.renderer
        }
        fn request_redraw(&self) {
            self.needs_redraw.set(true);
        }
        fn size(&self) -> PhysicalSize {
            let c = self.composer.borrow();
            PhysicalSize::new(c.width(), c.height())
        }
    }
}

#[cfg(feature = "slint")]
pub use slint_adapter::SolionWindowAdapter;
