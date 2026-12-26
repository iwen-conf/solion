//! Window adapter integrating Slint's `SoftwareRenderer` with `ShadowDirty` and `DirectDmaBuf`.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Mutex;
use std::time::Instant;

use i_slint_core::api::{PhysicalPosition, PhysicalSize, Window};
use i_slint_core::platform::WindowAdapter;
use i_slint_core::renderer::{Renderer, RendererSealed};
use i_slint_renderer_software::{RepaintBufferType, SoftwareRenderer};

use crate::cursor::{self, SavedCursorPatch};
use crate::damage::{Damage, Rect, build_copy_plan};
use crate::disp2::DisplaySurface;
use crate::error::Error;
use crate::pixel::PixelArgb8888;

static LAST_TELEMETRY: Mutex<Option<FrameTelemetry>> = Mutex::new(None);

/// Buffer submission strategy used by [`SolionWindowAdapter`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PresentMode {
    /// Renders into a CPU-cached `Vec<PixelArgb8888>` and copies only merged dirty rows
    /// to the back ION DMA-BUF (`RepaintBufferType::ReusedBuffer`).
    #[default]
    ShadowDirty,
    /// Renders directly into the mapped cached ION DMA-BUF with zero intermediate buffer
    /// copy (`RepaintBufferType::SwappedBuffers`).
    DirectDmaBuf,
}

impl PresentMode {
    /// Parses `SLINT_DISP2_PRESENT_MODE` (`"shadow"` or `"direct"`).
    pub fn from_env() -> Self {
        match std::env::var("SLINT_DISP2_PRESENT_MODE")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "direct" | "direct_dmabuf" | "zerocopy" => Self::DirectDmaBuf,
            _ => Self::ShadowDirty,
        }
    }
}

/// Per-frame timing and dirty-region telemetry emitted after each render attempt.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FrameTelemetry {
    /// Monotonically increasing frame counter (starts at 1).
    pub frame_index: u64,
    /// Active presentation mode.
    pub mode: PresentMode,
    /// `true` if a frame was flushed and flipped onto the display.
    pub presented: bool,
    /// Time spent inside Slint's software rasterizer in microseconds.
    pub render_us: u64,
    /// Time spent syncing/copying/flipping the display buffer in microseconds.
    pub present_us: u64,
    /// Number of dirty rectangles produced for this frame.
    pub dirty_rects: usize,
    /// Number of bytes copied (in `ShadowDirty`) or dirtied (in `DirectDmaBuf`).
    pub dirty_bytes: usize,
}

impl FrameTelemetry {
    /// Rasterizer duration in milliseconds.
    pub fn render_ms(&self) -> f32 {
        self.render_us as f32 / 1000.0
    }

    /// Presentation (copy/cache-sync/flip) duration in milliseconds.
    pub fn present_ms(&self) -> f32 {
        self.present_us as f32 / 1000.0
    }
}

/// Returns the most recently recorded [`FrameTelemetry`], if any frame has executed.
pub fn last_telemetry() -> Option<FrameTelemetry> {
    LAST_TELEMETRY.lock().ok().and_then(|guard| *guard)
}

pub(crate) fn record_telemetry(telemetry: FrameTelemetry) {
    if let Ok(mut guard) = LAST_TELEMETRY.lock() {
        *guard = Some(telemetry);
    }
}

/// Slint `WindowAdapter` backed by a [`DisplaySurface`] and SWAR [`PixelArgb8888`] renderer.
pub struct SolionWindowAdapter {
    /// Underlying Slint window instance.
    pub window: Rc<Window>,
    /// Slint software renderer bound to this window.
    pub renderer: SoftwareRenderer,
    /// Target double-buffered display surface (Disp2+ION or headless).
    pub surface: RefCell<Box<dyn DisplaySurface>>,
    /// Active presentation mode.
    pub present_mode: PresentMode,
    /// Set by Slint when content changes and a redraw should be scheduled.
    pub needs_redraw: Cell<bool>,
    render_buf: RefCell<Vec<PixelArgb8888>>,
    page_damage: RefCell<[Damage; 2]>,
    page_cursor: RefCell<[Option<Rect>; 2]>,
    cursor_patches: RefCell<[Option<SavedCursorPatch>; 2]>,
    last_cursor_pos: Cell<Option<PhysicalPosition>>,
    initialized: Cell<bool>,
    frame_counter: Cell<u64>,
}

impl SolionWindowAdapter {
    /// Creates a new adapter wrapped in `Rc` so the Slint `Window` holds its weak reference.
    pub fn new(
        surface: Box<dyn DisplaySurface>,
        present_mode: PresentMode,
    ) -> Result<Rc<Self>, Error> {
        let width = surface.width();
        let height = surface.height();
        let d0 = Damage::full(width, height)?;
        let d1 = Damage::full(width, height)?;
        let repaint_type = match present_mode {
            PresentMode::ShadowDirty => RepaintBufferType::ReusedBuffer,
            PresentMode::DirectDmaBuf => RepaintBufferType::SwappedBuffers,
        };

        let adapter = Rc::<Self>::new_cyclic(|weak| {
            let window = Rc::new(Window::new(weak.clone()));
            let renderer = SoftwareRenderer::new_with_repaint_buffer_type(repaint_type);
            Self {
                window,
                renderer,
                surface: RefCell::new(surface),
                present_mode,
                needs_redraw: Cell::new(true),
                render_buf: RefCell::new(Vec::new()),
                page_damage: RefCell::new([d0, d1]),
                page_cursor: RefCell::new([None, None]),
                cursor_patches: RefCell::new([None, None]),
                last_cursor_pos: Cell::new(None),
                initialized: Cell::new(false),
                frame_counter: Cell::new(0),
            }
        });
        adapter
            .renderer
            .set_window_adapter(&(adapter.clone() as Rc<dyn WindowAdapter>));
        Ok(adapter)
    }

    /// Renders one frame using the configured [`PresentMode`] and returns timing telemetry.
    pub fn render_frame(
        &self,
        cursor_pos: Option<PhysicalPosition>,
    ) -> Result<FrameTelemetry, Error> {
        let telemetry = match self.present_mode {
            PresentMode::ShadowDirty => self.render_shadow_dirty(cursor_pos)?,
            PresentMode::DirectDmaBuf => self.render_direct_dmabuf(cursor_pos)?,
        };
        record_telemetry(telemetry);
        Ok(telemetry)
    }

    fn next_frame_index(&self) -> u64 {
        let next = self.frame_counter.get().saturating_add(1);
        self.frame_counter.set(next);
        next
    }

    fn render_shadow_dirty(
        &self,
        cursor_pos: Option<PhysicalPosition>,
    ) -> Result<FrameTelemetry, Error> {
        let mut surface = self.surface.borrow_mut();
        let width = surface.width();
        let height = surface.height();
        let stride_bytes = surface.stride_bytes();
        let pixel_count = usize::try_from(width)
            .ok()
            .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
            .ok_or_else(|| Error::Other("framebuffer pixel count overflow".into()))?;
        let force_full = !self.initialized.get() || self.render_buf.borrow().len() != pixel_count;

        let t_render = Instant::now();
        let scene_rects = {
            let mut render_buf = self.render_buf.borrow_mut();
            if render_buf.len() != pixel_count {
                render_buf.resize(pixel_count, PixelArgb8888::default());
            }
            // Keep ReusedBuffer active even on frame 1 so Slint populates its
            // partial-rendering cache immediately and frame 2 is already partial.
            let dirty = self.renderer.render(&mut render_buf[..], width as usize);
            if force_full {
                vec![Rect::new(0, 0, width, height)]
            } else {
                collect_scene_rects(dirty.iter(), width, height)
            }
        };
        let render_us = t_render.elapsed().as_micros().min(u64::MAX as u128) as u64;

        let mut page_damage = self.page_damage.borrow_mut();
        if force_full {
            page_damage[0] = Damage::full(width, height)?;
            page_damage[1] = Damage::full(width, height)?;
            *self.page_cursor.borrow_mut() = [None, None];
        } else {
            for rect in &scene_rects {
                page_damage[0].add_rect(*rect)?;
                page_damage[1].add_rect(*rect)?;
            }
        }

        let target_page = surface.back_index() & 1;
        let current_cursor = cursor::cursor_rect(cursor_pos, width, height);
        let cursor_changed = {
            let mut page_cursor = self.page_cursor.borrow_mut();
            let old_cursor = page_cursor[target_page];
            let changed = old_cursor != current_cursor || self.last_cursor_pos.get() != cursor_pos;
            if changed {
                if let Some(rect) = old_cursor {
                    page_damage[target_page].add_rect(rect)?;
                }
                if let Some(rect) = current_cursor {
                    page_damage[target_page].add_rect(rect)?;
                }
                page_cursor[target_page] = current_cursor;
            }
            changed
        };

        let frame_index = self.next_frame_index();
        if page_damage[target_page].is_empty() && !cursor_changed {
            self.initialized.set(true);
            return Ok(FrameTelemetry {
                frame_index,
                mode: PresentMode::ShadowDirty,
                presented: false,
                render_us,
                present_us: 0,
                dirty_rects: 0,
                dirty_bytes: 0,
            });
        }

        let t_present = Instant::now();
        let copy_bytes = {
            let render_buf = self.render_buf.borrow();
            let cpu_bytes: &[u8] = bytemuck::cast_slice(&render_buf[..]);
            let back = surface.begin_back_write()?;
            let plan = build_copy_plan(
                &page_damage[target_page],
                width,
                height,
                4,
                stride_bytes,
                back.len(),
                cpu_bytes.len(),
            )?;
            for range in &plan.ranges {
                back[range.target.clone()].copy_from_slice(&cpu_bytes[range.source.clone()]);
            }
            if let Some(pos) = cursor_pos {
                let _ = cursor::save_patch_and_draw(back, stride_bytes, width, height, pos);
            }
            plan.bytes
        };
        surface.end_back_write_and_flip()?;
        let present_us = t_present.elapsed().as_micros().min(u64::MAX as u128) as u64;

        let dirty_rects = page_damage[target_page].dirty_rect_count();
        page_damage[target_page].clear();
        self.last_cursor_pos.set(cursor_pos);
        self.initialized.set(true);

        Ok(FrameTelemetry {
            frame_index,
            mode: PresentMode::ShadowDirty,
            presented: true,
            render_us,
            present_us,
            dirty_rects,
            dirty_bytes: copy_bytes,
        })
    }

    fn render_direct_dmabuf(
        &self,
        cursor_pos: Option<PhysicalPosition>,
    ) -> Result<FrameTelemetry, Error> {
        let mut surface = self.surface.borrow_mut();
        let width = surface.width();
        let height = surface.height();
        let stride_bytes = surface.stride_bytes();
        if !stride_bytes.is_multiple_of(4) {
            return Err(Error::Other(format!(
                "DirectDmaBuf stride ({stride_bytes}) must be 4-byte aligned"
            )));
        }
        let line_pixels = stride_bytes / 4;
        let needed_bytes = stride_bytes
            .checked_mul(
                usize::try_from(height).map_err(|_| Error::Other("height overflow".into()))?,
            )
            .ok_or_else(|| Error::Other("buffer size overflow".into()))?;
        let force_full = !self.initialized.get();
        let back_idx = surface.back_index() & 1;
        let frame_index = self.next_frame_index();

        let t_render = Instant::now();
        let (scene_rects, old_cursor_had_patch, render_us) = {
            let back = surface.begin_back_write()?;
            if back.len() < needed_bytes {
                surface.abort_back_write();
                return Err(Error::Other(
                    "DMA-BUF back buffer smaller than required frame size".into(),
                ));
            }
            let old_patch = self.cursor_patches.borrow_mut()[back_idx].take();
            let had_patch = old_patch.is_some();
            if let Some(patch) = &old_patch {
                cursor::restore_patch(back, stride_bytes, patch);
            }

            // Keep SwappedBuffers active even on frame 1 so Slint populates its
            // partial-rendering cache immediately and frame 2 is already partial.
            let pixel_slice: &mut [PixelArgb8888] =
                bytemuck::cast_slice_mut(&mut back[..needed_bytes]);
            let dirty = self.renderer.render(pixel_slice, line_pixels);
            let rects = if force_full {
                vec![Rect::new(0, 0, width, height)]
            } else {
                collect_scene_rects(dirty.iter(), width, height)
            };
            (
                rects,
                had_patch,
                t_render.elapsed().as_micros().min(u64::MAX as u128) as u64,
            )
        };

        let cursor_moved = self.last_cursor_pos.get() != cursor_pos;
        if !force_full
            && scene_rects.is_empty()
            && !cursor_moved
            && !(old_cursor_had_patch && cursor_pos.is_none())
        {
            surface.abort_back_write();
            return Ok(FrameTelemetry {
                frame_index,
                mode: PresentMode::DirectDmaBuf,
                presented: false,
                render_us,
                present_us: 0,
                dirty_rects: 0,
                dirty_bytes: 0,
            });
        }

        let t_present = Instant::now();
        if force_full {
            // Seed both DMA-BUFs with the exact initial frame (cursor-free) so
            // SwappedBuffers tracking is mathematically exact from frame 2 onward.
            surface.mirror_back_to_other()?;
            *self.cursor_patches.borrow_mut() = [None, None];
        }
        if let Some(pos) = cursor_pos {
            let back = surface.begin_back_write()?;
            let patch = cursor::save_patch_and_draw(back, stride_bytes, width, height, pos);
            self.cursor_patches.borrow_mut()[back_idx] = patch;
        }
        surface.end_back_write_and_flip()?;
        let present_us = t_present.elapsed().as_micros().min(u64::MAX as u128) as u64;

        let dirty_bytes = scene_rects.iter().fold(0usize, |acc, r| {
            acc.saturating_add((r.width as usize) * (r.height as usize) * 4)
        });
        self.last_cursor_pos.set(cursor_pos);
        self.initialized.set(true);

        Ok(FrameTelemetry {
            frame_index,
            mode: PresentMode::DirectDmaBuf,
            presented: true,
            render_us,
            present_us,
            dirty_rects: scene_rects.len(),
            dirty_bytes,
        })
    }

    /// Reads back the current front buffer pixels when supported (headless tests & benchmarks).
    pub fn front_pixels(&self) -> Option<Vec<u32>> {
        self.surface.borrow().front_pixels()
    }

    /// Number of successful hardware/headless flips performed by the underlying surface.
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
        let surface = self.surface.borrow();
        PhysicalSize::new(surface.width(), surface.height())
    }
}

fn collect_scene_rects<I>(dirty: I, width: u32, height: u32) -> Vec<Rect>
where
    I: IntoIterator<Item = (PhysicalPosition, PhysicalSize)>,
{
    let mut rects = Vec::new();
    for (pos, size) in dirty {
        if let Some(rect) =
            Rect::clip_to_canvas(pos.x, pos.y, size.width, size.height, width, height)
        {
            rects.push(rect);
        }
    }
    rects
}
