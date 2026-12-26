//! Window adapter binding Slint's `SoftwareRenderer` to `SolionPixelBuffer` & seqlock telemetry.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use i_slint_core::api::{PhysicalPosition, PhysicalSize, Window};
use i_slint_core::platform::WindowAdapter;
use i_slint_core::renderer::{Renderer, RendererSealed};
use i_slint_renderer_software::{PhysicalRegion, RepaintBufferType, SoftwareRenderer};

use crate::damage::{self, DamageRegion, Rect, SavedCursorPatch};
use crate::disp2::DisplaySurface;
use crate::error::Error;
use crate::pixel::{PixelArgb8888, SolionPixelBuffer};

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
        let s = std::env::var("SLINT_DISP2_PRESENT_MODE")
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

pub struct SolionWindowAdapter {
    pub window: Rc<Window>,
    pub renderer: SoftwareRenderer,
    pub surface: RefCell<Box<dyn DisplaySurface>>,
    pub present_mode: PresentMode,
    pub needs_redraw: Cell<bool>,
    render_buf: RefCell<Vec<PixelArgb8888>>,
    page_damage: Cell<[DamageRegion; 2]>,
    page_cursor: Cell<[Option<Rect>; 2]>,
    direct_unsynced: Cell<DamageRegion>,
    cursor_patches: RefCell<[Option<SavedCursorPatch>; 2]>,
    last_cursor: Cell<Option<PhysicalPosition>>,
    last_at: Cell<Option<Instant>>,
    init: Cell<bool>,
    frames: Cell<u64>,
}

impl SolionWindowAdapter {
    pub fn new(
        surface: Box<dyn DisplaySurface>,
        present_mode: PresentMode,
    ) -> Result<Rc<Self>, Error> {
        let (w, h) = (surface.width(), surface.height());
        let a = Rc::<Self>::new_cyclic(|wk| Self {
            window: Rc::new(Window::new(wk.clone())),
            renderer: SoftwareRenderer::new_with_repaint_buffer_type(
                RepaintBufferType::ReusedBuffer,
            ),
            surface: RefCell::new(surface),
            present_mode,
            needs_redraw: Cell::new(true),
            render_buf: RefCell::new(Vec::new()),
            page_damage: Cell::new([DamageRegion::full(w, h); 2]),
            page_cursor: Cell::new([None; 2]),
            direct_unsynced: Cell::new(DamageRegion::EMPTY),
            cursor_patches: RefCell::new([None, None]),
            last_cursor: Cell::new(None),
            last_at: Cell::new(None),
            init: Cell::new(false),
            frames: Cell::new(0),
        });
        a.renderer
            .set_window_adapter(&(a.clone() as Rc<dyn WindowAdapter>));
        Ok(a)
    }

    pub fn render_frame(&self, cur: Option<PhysicalPosition>) -> Result<FrameTelemetry, Error> {
        let now = Instant::now();
        let iv = self.last_at.replace(Some(now)).map_or(0, |p| {
            now.duration_since(p).as_micros().min(u64::MAX as u128) as u64
        });
        let mut t = match self.present_mode {
            PresentMode::ShadowDirty => self.render_shadow(cur)?,
            PresentMode::DirectDmaBuf => self.render_direct(cur)?,
        };
        t.frame_interval_us = iv;
        record_telemetry(t);
        Ok(t)
    }

    fn next_frame(&self) -> u64 {
        let n = self.frames.get().saturating_add(1);
        self.frames.set(n);
        n
    }

    fn render_shadow(&self, cur: Option<PhysicalPosition>) -> Result<FrameTelemetry, Error> {
        let mut s = self.surface.borrow_mut();
        let (w, h, stride) = (s.width(), s.height(), s.stride_pixels());
        let px = (w as usize)
            .checked_mul(h as usize)
            .ok_or_else(|| Error::Other("size overflow".into()))?;
        let full = !self.init.get() || self.render_buf.borrow().len() != px;
        let t_r = Instant::now();
        let scene = {
            let mut rb = self.render_buf.borrow_mut();
            if rb.len() != px {
                let need = px.saturating_sub(rb.len());
                rb.try_reserve_exact(need)
                    .map_err(|_| Error::Other("OOM".into()))?;
                rb.resize(px, PixelArgb8888::default());
            }
            let mut tgt = SolionPixelBuffer {
                pixels: &mut rb,
                stride: w as usize,
                width: w as i32,
                height: h as i32,
            };
            let dirty = self.renderer.render_into_buffer(&mut tgt);
            if full {
                DamageRegion::full(w, h)
            } else {
                collect_dirty(&dirty, w, h).0
            }
        };
        let r_us = elapsed_us(t_r);
        let (mut dmgs, mut curs) = (self.page_damage.get(), self.page_cursor.get());
        if full {
            (dmgs, curs) = ([DamageRegion::full(w, h); 2], [None; 2]);
        } else {
            dmgs.iter_mut()
                .for_each(|p| scene.as_slice().iter().for_each(|&r| p.add(r)));
        }
        let (pg, crect) = (s.back_index() & 1, damage::cursor_rect(cur, w, h));
        let cur_chg = curs[pg] != crect || self.last_cursor.get() != cur;
        let fi = self.next_frame();
        if !full && scene.is_empty() && !cur_chg {
            self.init.set(true);
            return Ok(FrameTelemetry::skip(fi, PresentMode::ShadowDirty, r_us));
        }
        if cur_chg {
            if let Some(o) = curs[pg] {
                dmgs[pg].add(o);
            }
            if let Some(n) = crect {
                dmgs[pg].add(n);
            }
            curs[pg] = crect;
        }
        let t_p = Instant::now();
        let bytes = {
            let rb = self.render_buf.borrow();
            let back = s.begin_back_write()?;
            let b = dmgs[pg].diff_copy_to_surface(&rb, w, back, stride);
            if !full && !cur_chg && b == 0 {
                dmgs[pg].clear();
                self.page_damage.set(dmgs);
                s.abort_back_write();
                return Ok(FrameTelemetry::skip(fi, PresentMode::ShadowDirty, r_us));
            }
            if let Some(pos) = cur {
                let _ = damage::save_patch_and_draw(back, stride, w, h, pos);
            }
            b
        };
        s.end_back_write_and_flip()?;
        let dr = dmgs[pg].rect_count();
        dmgs[pg].clear();
        self.page_damage.set(dmgs);
        self.page_cursor.set(curs);
        self.last_cursor.set(cur);
        self.init.set(true);
        Ok(FrameTelemetry::done(
            fi,
            PresentMode::ShadowDirty,
            r_us,
            elapsed_us(t_p),
            dr,
            bytes,
        ))
    }

    fn render_direct(&self, cur: Option<PhysicalPosition>) -> Result<FrameTelemetry, Error> {
        let mut s = self.surface.borrow_mut();
        let (w, h, stride) = (s.width(), s.height(), s.stride_pixels());
        let (full, pg, fi) = (!self.init.get(), s.back_index() & 1, self.next_frame());
        let t_r = Instant::now();
        let (scene, dr, db, had) = {
            let mut old_patch = self.cursor_patches.borrow_mut()[pg].take();
            let had = old_patch.is_some();
            if full {
                *self.cursor_patches.borrow_mut() = [None, None];
                old_patch = None;
            }
            let unsynced = if full {
                DamageRegion::EMPTY
            } else {
                self.direct_unsynced.get()
            };
            if !unsynced.is_empty() {
                s.begin_back_write()?;
                let front_p = self.cursor_patches.borrow()[pg ^ 1].clone();
                if let Err(e) = s.sync_from_front(&unsynced, front_p.as_ref()) {
                    s.abort_back_write();
                    return Err(e.into());
                }
                self.direct_unsynced.set(DamageRegion::EMPTY);
            }
            let back = s.begin_back_write()?;
            if let Some(ref p) = old_patch {
                damage::restore_patch(back, stride, p);
            }
            let mut tgt = SolionPixelBuffer {
                pixels: back,
                stride,
                width: w as i32,
                height: h as i32,
            };
            let dirty = self.renderer.render_into_buffer(&mut tgt);
            if full {
                (
                    DamageRegion::full(w, h),
                    1,
                    (w as usize) * (h as usize) * 4,
                    had,
                )
            } else {
                let (reg, c, b) = collect_dirty(&dirty, w, h);
                (reg, c, b, had)
            }
        };
        let r_us = elapsed_us(t_r);
        let cur_chg = self.last_cursor.get() != cur || (had && cur.is_none());
        if !full && dr == 0 && !cur_chg {
            s.abort_back_write();
            return Ok(FrameTelemetry::skip(fi, PresentMode::DirectDmaBuf, r_us));
        }
        let t_p = Instant::now();
        if let Some(pos) = cur {
            let back = s.begin_back_write()?;
            self.cursor_patches.borrow_mut()[pg] =
                damage::save_patch_and_draw(back, stride, w, h, pos);
        }
        s.end_back_write_and_flip()?;
        self.direct_unsynced.set(scene);
        self.last_cursor.set(cur);
        self.init.set(true);
        Ok(FrameTelemetry::done(
            fi,
            PresentMode::DirectDmaBuf,
            r_us,
            elapsed_us(t_p),
            dr,
            db,
        ))
    }

    pub fn front_pixels(&self) -> Option<Vec<u32>> {
        self.surface.borrow().front_pixels()
    }
    pub fn flip_count(&self) -> u64 {
        self.surface.borrow().flip_count()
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
        let s = self.surface.borrow();
        PhysicalSize::new(s.width(), s.height())
    }
}
