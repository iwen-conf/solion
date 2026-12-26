//! Panic-safe, scalar/pointer-only C-ABI for `Mygo` (`purego`, zero-CGO), Go, C/C++, and Zig.
//! Compatible with 32-bit `linux/arm` (T113), 64-bit `linux/arm64` (A133/RK3506), `amd64`, and macOS.

use std::cell::RefCell;
use std::ffi::CString;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::ptr;
use std::sync::Mutex;

use crate::damage::Rect;
use crate::disp2::{DisplayBackend, VsyncMode};
use crate::input::{InputEvent, KeyCode, PointerButton, PointerSource, RawInputEvent};
use crate::pipeline::{PipeReader, PipeWriter, data_pipe};
use crate::pixel::Rotation;
use crate::platform::{SolionConfig, SolionRunner};
use crate::window::{FrameTelemetry, PresentMode};

pub const SOLION_ABI_VERSION: u32 = 2;

/// ANSI C header reference matching all exported `solion_*` symbols (no separate `.h` file needed).
pub const C_HEADER: &str = r#"#ifndef SOLION_H
#define SOLION_H
#include <stdint.h>
#include <stddef.h>
#ifdef __cplusplus
extern "C" {
#endif

#define SOLION_ABI_VERSION 2u

typedef struct SolionHandle SolionHandle;
typedef struct SolionBytePipe SolionBytePipe;

typedef struct SolionCConfig {
    uint32_t backend;       /* 0=auto, 1=disp2, 2=drm, 3=fbdev, 4=headless */
    uint32_t present_mode;  /* 0=direct_dmabuf, 1=shadow_dirty */
    uint32_t rotation_deg;  /* 0, 90, 180, 270 */
    uint32_t target_fps;    /* default 60 */
    uint32_t width;         /* headless override (0=default 1024) */
    uint32_t height;        /* headless override (0=default 600) */
    uint8_t  show_cursor;
    uint8_t  swap_xy;
    uint8_t  invert_x;
    uint8_t  invert_y;
    uint8_t  vsync_mode;    /* 0=auto (demand-gated), 1=on, 2=off */
    uint8_t  reserved[3];
} SolionCConfig;

typedef struct SolionCRect {
    uint32_t x, y, width, height;
} SolionCRect;

typedef struct SolionCInputEvent {
    uint8_t  kind;     /* 1=move, 2=press, 3=release, 4=exit, 5=scroll, 6=key_down, 7=key_repeat, 8=key_up */
    uint8_t  button;   /* 0=left, 1=right, 2=middle */
    uint8_t  source;   /* 0=touch, 1=mouse, 2=keyboard */
    uint8_t  reserved;
    uint32_t code;     /* Unicode scalar or special key ID */
    float    x, y, dx, dy;
} SolionCInputEvent;

typedef struct SolionCTelemetry {
    uint64_t frame_index;
    uint64_t render_us;
    uint64_t present_us;
    uint64_t dirty_bytes;
    uint64_t vsync_wait_us;
    uint64_t dma_sync_errors;
    uint32_t dirty_rects;
    uint8_t  presented;
    uint8_t  mode;
    uint16_t reserved;
} SolionCTelemetry;

uint32_t solion_abi_version(void);
SolionHandle *solion_open(const SolionCConfig *cfg);
void solion_close(SolionHandle *h);
int32_t solion_dimensions(const SolionHandle *h, uint32_t *out_w, uint32_t *out_h, uint32_t *out_stride_px);
const char *solion_backend_name(const SolionHandle *h);
int32_t solion_wake(const SolionHandle *h);
int32_t solion_request_quit(const SolionHandle *h);
int32_t solion_poll_events(SolionHandle *h, SolionCInputEvent *out_events, size_t cap);
int32_t solion_wait_and_poll(SolionHandle *h, int64_t next_timer_ns, SolionCInputEvent *out_events, size_t cap);
int32_t solion_present_rgba(SolionHandle *h, const uint8_t *rgba, size_t rgba_len, size_t byte_stride, uint32_t width, uint32_t height, const SolionCRect *damage, size_t damage_len, SolionCTelemetry *out_tel);
int32_t solion_present_bgra(SolionHandle *h, const uint8_t *bgra, size_t bgra_len, size_t byte_stride, uint32_t width, uint32_t height, const SolionCRect *damage, size_t damage_len, SolionCTelemetry *out_tel);
int32_t solion_front_pixels_copy(const SolionHandle *h, uint32_t *out_argb, size_t cap_px);
uint64_t solion_flip_count(const SolionHandle *h);
int32_t solion_write_stats_json(const SolionHandle *h, const uint8_t *path_utf8, size_t path_len);
int32_t solion_telemetry_json(SolionHandle *h, uint8_t *out_buf, size_t cap);
int32_t solion_doctor_json(uint8_t *out_buf, size_t cap);
int32_t solion_logs_json(uint8_t *out_buf, size_t cap, uint32_t max_entries);
int32_t solion_log_write(uint8_t level, const uint8_t *tag_utf8, size_t tag_len, const uint8_t *msg_utf8, size_t msg_len);
int32_t solion_capture_front_ppm(const SolionHandle *h, const uint8_t *path_utf8, size_t path_len);
SolionBytePipe *solion_pipe_create(const SolionHandle *h);
void solion_pipe_destroy(SolionBytePipe *pipe);
int32_t solion_pipe_publish(SolionBytePipe *pipe, const uint8_t *data, size_t len, uint8_t dedup);
int32_t solion_pipe_publish_debounced(SolionBytePipe *pipe, const uint8_t *data, size_t len, uint32_t min_interval_ms);
void solion_pipe_set_active(SolionBytePipe *pipe, uint8_t active);
int32_t solion_pipe_poll(SolionBytePipe *pipe, uint8_t *out_buf, size_t cap);
int32_t solion_inject_touch_test(SolionHandle *h, uint8_t phase, int32_t raw_x, int32_t raw_y);
size_t solion_last_error(uint8_t *out_buf, size_t cap);

#ifdef __cplusplus
}
#endif
#endif
"#;

thread_local! {
    static LAST_ERR: RefCell<String> = const { RefCell::new(String::new()) };
}

fn set_last_error(msg: impl Into<String>) {
    LAST_ERR.with(|e| *e.borrow_mut() = msg.into());
}

fn clear_last_error() {
    LAST_ERR.with(|e| e.borrow_mut().clear());
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SolionCConfig {
    pub backend: u32,
    pub present_mode: u32,
    pub rotation_deg: u32,
    pub target_fps: u32,
    pub width: u32,
    pub height: u32,
    pub show_cursor: u8,
    pub swap_xy: u8,
    pub invert_x: u8,
    pub invert_y: u8,
    pub vsync_mode: u8,
    pub reserved: [u8; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SolionCRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SolionCInputEvent {
    pub kind: u8,
    pub button: u8,
    pub source: u8,
    pub reserved: u8,
    pub code: u32,
    pub x: f32,
    pub y: f32,
    pub dx: f32,
    pub dy: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SolionCTelemetry {
    pub frame_index: u64,
    pub render_us: u64,
    pub present_us: u64,
    pub dirty_bytes: u64,
    pub vsync_wait_us: u64,
    pub dma_sync_errors: u64,
    pub dirty_rects: u32,
    pub presented: u8,
    pub mode: u8,
    pub reserved: u16,
}

pub struct SolionHandle {
    runner: SolionRunner,
    events_scratch: Vec<InputEvent>,
    damage_scratch: Vec<Rect>,
    virtual_touch: Option<usize>,
    pending_test_touches: Mutex<Vec<(u8, i32, i32)>>,
    backend_cstr: CString,
}

impl SolionHandle {
    fn drain_test_touches(&mut self) -> bool {
        let queued = match self.pending_test_touches.lock() {
            Ok(mut q) if !q.is_empty() => std::mem::take(&mut *q),
            _ => return false,
        };
        let w = self.runner.width().saturating_sub(1) as i32;
        let h_max = self.runner.height().saturating_sub(1) as i32;
        let idx = *self
            .virtual_touch
            .get_or_insert_with(|| self.runner.input.add_virtual_touch(0, w, 0, h_max));
        let send = |mgr: &mut crate::input::InputManager, ev_type: u16, code: u16, value: i32| {
            mgr.inject_raw(
                idx,
                RawInputEvent {
                    ev_type,
                    code,
                    value,
                    ..Default::default()
                },
            );
        };
        for (phase, raw_x, raw_y) in queued {
            send(&mut self.runner.input, 3, 0x2f, 0); // ABS_MT_SLOT = 0
            match phase {
                1 => {
                    send(&mut self.runner.input, 3, 0x39, 1); // ABS_MT_TRACKING_ID = 1
                    send(&mut self.runner.input, 3, 0x35, raw_x);
                    send(&mut self.runner.input, 3, 0x36, raw_y);
                }
                2 => {
                    send(&mut self.runner.input, 3, 0x35, raw_x);
                    send(&mut self.runner.input, 3, 0x36, raw_y);
                }
                3 => {
                    send(&mut self.runner.input, 3, 0x39, -1); // lift
                }
                _ => continue,
            }
            send(&mut self.runner.input, 0, 0, 0); // SYN_REPORT
        }
        true
    }
}

/// Independent thread-safe byte triple-buffer pipe wired to a [`SolionHandle`]'s coalescing waker.
pub struct SolionBytePipe {
    tx: Mutex<PipeWriter<Vec<u8>>>,
    rx: Mutex<PipeReader<Vec<u8>>>,
}

fn encode_key(k: KeyCode) -> u32 {
    match k {
        KeyCode::Char(c) => c as u32,
        KeyCode::Escape => 0x1001,
        KeyCode::Backspace => 0x1002,
        KeyCode::Tab => 0x1003,
        KeyCode::Return => 0x1004,
        KeyCode::Delete => 0x1005,
        KeyCode::Home => 0x1006,
        KeyCode::End => 0x1007,
        KeyCode::PageUp => 0x1008,
        KeyCode::PageDown => 0x1009,
        KeyCode::UpArrow => 0x100a,
        KeyCode::DownArrow => 0x100b,
        KeyCode::LeftArrow => 0x100c,
        KeyCode::RightArrow => 0x100d,
        KeyCode::F(n) => 0x1100 + u32::from(n),
    }
}

fn encode_event(ev: InputEvent) -> SolionCInputEvent {
    let map_btn = |b: PointerButton| match b {
        PointerButton::Left => 0,
        PointerButton::Right => 1,
        PointerButton::Middle => 2,
    };
    let map_src = |s: PointerSource| match s {
        PointerSource::Touch => 0,
        PointerSource::Mouse => 1,
    };
    match ev {
        InputEvent::PointerMoved { position, source } => SolionCInputEvent {
            kind: 1,
            source: map_src(source),
            x: position.x,
            y: position.y,
            ..Default::default()
        },
        InputEvent::PointerPressed {
            position,
            button,
            source,
        } => SolionCInputEvent {
            kind: 2,
            button: map_btn(button),
            source: map_src(source),
            x: position.x,
            y: position.y,
            ..Default::default()
        },
        InputEvent::PointerReleased {
            position,
            button,
            source,
        } => SolionCInputEvent {
            kind: 3,
            button: map_btn(button),
            source: map_src(source),
            x: position.x,
            y: position.y,
            ..Default::default()
        },
        InputEvent::PointerExited { source } => SolionCInputEvent {
            kind: 4,
            source: map_src(source),
            ..Default::default()
        },
        InputEvent::PointerScrolled {
            position,
            delta_x,
            delta_y,
            source,
        } => SolionCInputEvent {
            kind: 5,
            source: map_src(source),
            x: position.x,
            y: position.y,
            dx: delta_x,
            dy: delta_y,
            ..Default::default()
        },
        InputEvent::KeyPressed { key } => SolionCInputEvent {
            kind: 6,
            source: 2,
            code: encode_key(key),
            ..Default::default()
        },
        InputEvent::KeyRepeated { key } => SolionCInputEvent {
            kind: 7,
            source: 2,
            code: encode_key(key),
            ..Default::default()
        },
        InputEvent::KeyReleased { key } => SolionCInputEvent {
            kind: 8,
            source: 2,
            code: encode_key(key),
            ..Default::default()
        },
    }
}

fn encode_tel(t: FrameTelemetry) -> SolionCTelemetry {
    SolionCTelemetry {
        frame_index: t.frame_index,
        render_us: t.render_us,
        present_us: t.present_us,
        dirty_bytes: t.dirty_bytes as u64,
        vsync_wait_us: t.vsync_wait_us,
        dma_sync_errors: t.dma_sync_errors,
        dirty_rects: t.dirty_rects as u32,
        presented: u8::from(t.presented),
        mode: u8::from(t.mode == PresentMode::ShadowDirty),
        reserved: 0,
    }
}

unsafe fn copy_events_out(
    evs: &[InputEvent],
    out_events: *mut SolionCInputEvent,
    cap: usize,
) -> i32 {
    if out_events.is_null() || cap == 0 {
        return 0;
    }
    let n = evs.len().min(cap).min(i32::MAX as usize);
    for (i, &ev) in evs.iter().take(n).enumerate() {
        unsafe { out_events.add(i).write(encode_event(ev)) };
    }
    n as i32
}

#[unsafe(no_mangle)]
pub extern "C" fn solion_abi_version() -> u32 {
    SOLION_ABI_VERSION
}

/// Opens a Solion display/input runner from `cfg` (null uses defaults). Returns null on error.
///
/// # Safety
/// If `cfg` is non-null, it must point to a valid [`SolionCConfig`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn solion_open(cfg: *const SolionCConfig) -> *mut SolionHandle {
    let res = catch_unwind(AssertUnwindSafe(|| {
        clear_last_error();
        let mut sc = SolionConfig::default();
        if !cfg.is_null() {
            let c = unsafe { *cfg };
            sc.backend = match c.backend {
                1 => DisplayBackend::Disp2,
                2 => DisplayBackend::Drm,
                3 => DisplayBackend::LinuxFb,
                4 => DisplayBackend::Headless,
                _ => DisplayBackend::Auto,
            };
            sc.present_mode = if c.present_mode == 1 {
                PresentMode::ShadowDirty
            } else {
                PresentMode::DirectDmaBuf
            };
            sc.vsync_mode = match c.vsync_mode {
                1 => VsyncMode::On,
                2 => VsyncMode::Off,
                _ => VsyncMode::Auto,
            };
            sc.rotation = Rotation::from_degrees(c.rotation_deg as u16);
            if c.target_fps > 0 {
                sc.target_fps = c.target_fps;
            }
            if c.backend == 4 || (c.width > 0 && c.height > 0) {
                let w = if c.width > 0 { c.width } else { 1024 };
                let h = if c.height > 0 { c.height } else { 600 };
                sc.headless_size = Some((w, h));
            }
            sc.show_cursor = c.show_cursor != 0;
            sc.input.swap_xy = c.swap_xy != 0;
            sc.input.invert_x = c.invert_x != 0;
            sc.input.invert_y = c.invert_y != 0;
        }
        let runner = SolionRunner::open(sc)?;
        let backend_cstr = CString::new(runner.backend_name()).unwrap_or_default();
        Ok::<_, crate::Error>(Box::into_raw(Box::new(SolionHandle {
            runner,
            events_scratch: Vec::with_capacity(32),
            damage_scratch: Vec::with_capacity(8),
            virtual_touch: None,
            pending_test_touches: Mutex::new(Vec::new()),
            backend_cstr,
        })))
    }));
    match res {
        Ok(Ok(ptr)) => ptr,
        Ok(Err(e)) => {
            set_last_error(e.to_string());
            ptr::null_mut()
        }
        Err(_) => {
            set_last_error("panic in solion_open");
            ptr::null_mut()
        }
    }
}

/// Closes and frees a handle returned by [`solion_open`].
///
/// # Safety
/// `h` must be null or a live pointer returned by [`solion_open`] not previously closed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn solion_close(h: *mut SolionHandle) {
    if !h.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| unsafe { drop(Box::from_raw(h)) }));
    }
}

/// Writes the surface width, height, and pixel stride. Returns `0` on success, `-1` on error.
///
/// # Safety
/// Non-null pointers must be valid and properly aligned.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn solion_dimensions(
    h: *const SolionHandle,
    out_w: *mut u32,
    out_h: *mut u32,
    out_stride_px: *mut u32,
) -> i32 {
    if h.is_null() {
        set_last_error("null handle");
        return -1;
    }
    let handle = unsafe { &*h };
    if !out_w.is_null() {
        unsafe { out_w.write(handle.runner.width()) };
    }
    if !out_h.is_null() {
        unsafe { out_h.write(handle.runner.height()) };
    }
    if !out_stride_px.is_null() {
        unsafe { out_stride_px.write(handle.runner.stride_pixels() as u32) };
    }
    0
}

/// Returns a NUL-terminated backend name (`"disp2"`, `"drm"`, `"fbdev"`, `"headless"`).
///
/// # Safety
/// `h` must be null or a valid [`SolionHandle`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn solion_backend_name(h: *const SolionHandle) -> *const libc::c_char {
    if h.is_null() {
        return c"".as_ptr();
    }
    unsafe { (*h).backend_cstr.as_ptr() }
}

/// Wakes a thread blocked inside [`solion_wait_and_poll`]. Thread-safe.
///
/// # Safety
/// `h` must be a valid live [`SolionHandle`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn solion_wake(h: *const SolionHandle) -> i32 {
    if h.is_null() {
        return -1;
    }
    match unsafe { (*h).runner.waker().wake() } {
        Ok(()) => 0,
        Err(e) => {
            set_last_error(e.to_string());
            -1
        }
    }
}

/// Requests shutdown and wakes any blocked [`solion_wait_and_poll`] caller. Thread-safe.
///
/// # Safety
/// `h` must be a valid live [`SolionHandle`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn solion_request_quit(h: *const SolionHandle) -> i32 {
    if h.is_null() {
        return -1;
    }
    match unsafe { (*h).runner.waker().request_quit() } {
        Ok(()) => 0,
        Err(e) => {
            set_last_error(e.to_string());
            -1
        }
    }
}

/// Non-blockingly polls up to `cap` input events into `out_events`. Returns event count or `-1`.
///
/// # Safety
/// `h` must be valid; if `cap > 0`, `out_events` must point to `cap` writable elements.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn solion_poll_events(
    h: *mut SolionHandle,
    out_events: *mut SolionCInputEvent,
    cap: usize,
) -> i32 {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if h.is_null() {
            set_last_error("null handle");
            return -1;
        }
        let handle = unsafe { &mut *h };
        handle.drain_test_touches();
        handle.runner.poll_events(&mut handle.events_scratch);
        unsafe { copy_events_out(&handle.events_scratch, out_events, cap) }
    }));
    res.unwrap_or_else(|_| {
        set_last_error("panic in solion_poll_events");
        -1
    })
}

/// Waits via `ppoll` until input, wake, VSync, or `next_timer_ns` (`< 0` = infinite), then drains events.
///
/// # Safety
/// `h` must be valid; if `cap > 0`, `out_events` must point to `cap` writable elements.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn solion_wait_and_poll(
    h: *mut SolionHandle,
    next_timer_ns: i64,
    out_events: *mut SolionCInputEvent,
    cap: usize,
) -> i32 {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if h.is_null() {
            set_last_error("null handle");
            return -1;
        }
        let handle = unsafe { &mut *h };
        let timeout = (next_timer_ns >= 0).then_some(next_timer_ns as u64);
        let _keep = handle
            .runner
            .wait_and_poll(timeout, &mut handle.events_scratch);
        if handle.drain_test_touches() {
            let mut extra = Vec::with_capacity(16);
            handle.runner.poll_events(&mut extra);
            handle.events_scratch.append(&mut extra);
        }
        unsafe { copy_events_out(&handle.events_scratch, out_events, cap) }
    }));
    res.unwrap_or_else(|_| {
        set_last_error("panic in solion_wait_and_poll");
        -1
    })
}

#[allow(clippy::too_many_arguments)]
unsafe fn present_impl(
    h: *mut SolionHandle,
    src: *const u8,
    src_len: usize,
    byte_stride: usize,
    width: u32,
    height: u32,
    damage: *const SolionCRect,
    damage_len: usize,
    out_tel: *mut SolionCTelemetry,
    is_rgba: bool,
) -> i32 {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if h.is_null() || src.is_null() {
            set_last_error("null handle or pixel buffer");
            return -1;
        }
        let handle = unsafe { &mut *h };
        let slice = unsafe { core::slice::from_raw_parts(src, src_len) };
        let dmg_opt = if !damage.is_null() && damage_len > 0 {
            handle.damage_scratch.clear();
            let raw = unsafe { core::slice::from_raw_parts(damage, damage_len) };
            for r in raw {
                handle
                    .damage_scratch
                    .push(Rect::new(r.x, r.y, r.width, r.height));
            }
            Some(handle.damage_scratch.as_slice())
        } else {
            None
        };
        let tel = if is_rgba {
            handle
                .runner
                .present_rgba(slice, byte_stride, width, height, dmg_opt)
        } else {
            handle
                .runner
                .present_bgra(slice, byte_stride, width, height, dmg_opt)
        };
        match tel {
            Ok(t) => {
                if !out_tel.is_null() {
                    unsafe { out_tel.write(encode_tel(t)) };
                }
                0
            }
            Err(e) => {
                set_last_error(e.to_string());
                -1
            }
        }
    }));
    res.unwrap_or_else(|_| {
        set_last_error("panic in solion_present");
        -1
    })
}

/// Diff-presents RGBA bytes (`[R, G, B, A]`, Mygo `*image.RGBA`). Returns `0` on success, `-1` on error.
///
/// # Safety
/// Pointer/length pairs must refer to valid readable memory; `out_tel` may be null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn solion_present_rgba(
    h: *mut SolionHandle,
    rgba: *const u8,
    rgba_len: usize,
    byte_stride: usize,
    width: u32,
    height: u32,
    damage: *const SolionCRect,
    damage_len: usize,
    out_tel: *mut SolionCTelemetry,
) -> i32 {
    unsafe {
        present_impl(
            h,
            rgba,
            rgba_len,
            byte_stride,
            width,
            height,
            damage,
            damage_len,
            out_tel,
            true,
        )
    }
}

/// Diff-presents BGRA bytes (`[B, G, R, A]`, Mygo `DamageSurface`). Returns `0` on success, `-1` on error.
///
/// # Safety
/// Pointer/length pairs must refer to valid readable memory; `out_tel` may be null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn solion_present_bgra(
    h: *mut SolionHandle,
    bgra: *const u8,
    bgra_len: usize,
    byte_stride: usize,
    width: u32,
    height: u32,
    damage: *const SolionCRect,
    damage_len: usize,
    out_tel: *mut SolionCTelemetry,
) -> i32 {
    unsafe {
        present_impl(
            h,
            bgra,
            bgra_len,
            byte_stride,
            width,
            height,
            damage,
            damage_len,
            out_tel,
            false,
        )
    }
}

/// Copies the current front buffer (`ARGB8888`) into `out_argb`. Returns copied pixels or `-1`.
///
/// # Safety
/// `h` must be valid; `out_argb` must hold at least `cap_px` writable `u32` elements.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn solion_front_pixels_copy(
    h: *const SolionHandle,
    out_argb: *mut u32,
    cap_px: usize,
) -> i32 {
    if h.is_null() || out_argb.is_null() {
        set_last_error("null handle or output buffer");
        return -1;
    }
    let handle = unsafe { &*h };
    let Some(px) = handle.runner.composer.front_pixels() else {
        set_last_error("front buffer readback unsupported on this backend");
        return -1;
    };
    let n = px.len().min(cap_px).min(i32::MAX as usize);
    unsafe { ptr::copy_nonoverlapping(px.as_ptr(), out_argb, n) };
    n as i32
}

/// Returns total committed display page flips.
///
/// # Safety
/// `h` must be null or a valid [`SolionHandle`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn solion_flip_count(h: *const SolionHandle) -> u64 {
    if h.is_null() {
        return 0;
    }
    unsafe { (*h).runner.composer.flip_count() }
}

/// Writes rolling P50/P95/Max telemetry JSON atomically to `path_utf8`.
///
/// # Safety
/// `h` must be valid; `path_utf8` must point to `path_len` readable UTF-8 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn solion_write_stats_json(
    h: *const SolionHandle,
    path_utf8: *const u8,
    path_len: usize,
) -> i32 {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if h.is_null() || path_utf8.is_null() || path_len == 0 {
            set_last_error("null handle or empty path");
            return -1;
        }
        let handle = unsafe { &*h };
        let bytes = unsafe { core::slice::from_raw_parts(path_utf8, path_len) };
        let Ok(path) = core::str::from_utf8(bytes) else {
            set_last_error("invalid utf-8 path");
            return -1;
        };
        match handle.runner.composer.write_stats_json(Path::new(path)) {
            Ok(()) => 0,
            Err(e) => {
                set_last_error(e.to_string());
                -1
            }
        }
    }));
    res.unwrap_or(-1)
}

unsafe fn write_json_out(json: &str, out_buf: *mut u8, cap: usize) -> i32 {
    let bytes = json.as_bytes();
    if bytes.len() > i32::MAX as usize {
        set_last_error("json payload too large");
        return -1;
    }
    if out_buf.is_null() || cap == 0 {
        return bytes.len() as i32;
    }
    if cap < bytes.len() {
        set_last_error("output buffer too small");
        return -1;
    }
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), out_buf, bytes.len());
        if cap > bytes.len() {
            out_buf.add(bytes.len()).write(0);
        }
    }
    bytes.len() as i32
}

/// Serializes the live enriched [`crate::TelemetrySnapshot`] JSON into `out_buf`.
/// Pass `out_buf = NULL` or `cap = 0` to query the required byte length.
///
/// # Safety
/// `h` must be valid; if `cap > 0`, `out_buf` must be writable for `cap` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn solion_telemetry_json(
    h: *mut SolionHandle,
    out_buf: *mut u8,
    cap: usize,
) -> i32 {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if h.is_null() {
            set_last_error("null handle");
            return -1;
        }
        let handle = unsafe { &mut *h };
        let json = handle.runner.telemetry_snapshot().to_json();
        unsafe { write_json_out(&json, out_buf, cap) }
    }));
    res.unwrap_or(-1)
}

/// Runs environment probes + in-memory self-checks and writes the JSON report into `out_buf`.
/// Pass `out_buf = NULL` or `cap = 0` to query the required byte length.
///
/// # Safety
/// If `cap > 0`, `out_buf` must be writable for `cap` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn solion_doctor_json(out_buf: *mut u8, cap: usize) -> i32 {
    let res = catch_unwind(AssertUnwindSafe(|| {
        let json = crate::diagnostics::run_doctor().to_json();
        unsafe { write_json_out(&json, out_buf, cap) }
    }));
    res.unwrap_or(-1)
}

/// Serializes recent flight-recorder log entries as JSON into `out_buf`.
/// Pass `max_entries = 0` for all entries (up to 256). Pass `out_buf = NULL` or `cap = 0` to
/// query the required byte length.
///
/// # Safety
/// If `cap > 0`, `out_buf` must be writable for `cap` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn solion_logs_json(out_buf: *mut u8, cap: usize, max_entries: u32) -> i32 {
    let res = catch_unwind(AssertUnwindSafe(|| {
        let json = crate::flight_log::logs_to_json(max_entries as usize);
        unsafe { write_json_out(&json, out_buf, cap) }
    }));
    res.unwrap_or(-1)
}

/// Appends a structured log record into the global flight-recorder ring buffer (`level`: 1=debug,
/// 2=info, 3=warn, 4=error). Returns `0` on success or `-1` on invalid UTF-8/pointer.
///
/// # Safety
/// `tag_utf8` and `msg_utf8` must be valid readable UTF-8 slices of their declared lengths.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn solion_log_write(
    level: u8,
    tag_utf8: *const u8,
    tag_len: usize,
    msg_utf8: *const u8,
    msg_len: usize,
) -> i32 {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if (tag_len > 0 && tag_utf8.is_null()) || (msg_len > 0 && msg_utf8.is_null()) {
            set_last_error("null log tag or message pointer");
            return -1;
        }
        let tag_bytes = if tag_len == 0 {
            &[][..]
        } else {
            unsafe { core::slice::from_raw_parts(tag_utf8, tag_len) }
        };
        let msg_bytes = if msg_len == 0 {
            &[][..]
        } else {
            unsafe { core::slice::from_raw_parts(msg_utf8, msg_len) }
        };
        let (Ok(tag), Ok(msg)) = (
            core::str::from_utf8(tag_bytes),
            core::str::from_utf8(msg_bytes),
        ) else {
            set_last_error("invalid utf-8 in log entry");
            return -1;
        };
        let lvl = crate::flight_log::LogLevel::from_u8(level);
        let _ = crate::flight_log::record_log(lvl, tag, msg);
        0
    }));
    res.unwrap_or(-1)
}

/// Captures the active front buffer (after `DMA_SYNC_READ` on Disp2) as a PPM image.
///
/// # Safety
/// `h` must be valid; `path_utf8` must point to `path_len` readable UTF-8 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn solion_capture_front_ppm(
    h: *const SolionHandle,
    path_utf8: *const u8,
    path_len: usize,
) -> i32 {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if h.is_null() || path_utf8.is_null() || path_len == 0 {
            set_last_error("null handle or empty path");
            return -1;
        }
        let handle = unsafe { &*h };
        let bytes = unsafe { core::slice::from_raw_parts(path_utf8, path_len) };
        let Ok(path) = core::str::from_utf8(bytes) else {
            set_last_error("invalid utf-8 path");
            return -1;
        };
        match handle.runner.composer.capture_front_ppm(Path::new(path)) {
            Ok(()) => 0,
            Err(e) => {
                set_last_error(e.to_string());
                -1
            }
        }
    }));
    res.unwrap_or(-1)
}

/// Creates an independent thread-safe byte triple-buffer pipe wired to `h`'s coalescing waker.
///
/// # Safety
/// `h` must be null (detached pipe) or a valid live [`SolionHandle`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn solion_pipe_create(h: *const SolionHandle) -> *mut SolionBytePipe {
    let res = catch_unwind(AssertUnwindSafe(|| {
        let waker = if h.is_null() {
            None
        } else {
            Some(unsafe { (*h).runner.coalescing_waker() })
        };
        let (tx, rx) = data_pipe(Vec::<u8>::new(), waker);
        Box::into_raw(Box::new(SolionBytePipe {
            tx: Mutex::new(tx),
            rx: Mutex::new(rx),
        }))
    }));
    res.unwrap_or(ptr::null_mut())
}

/// Destroys a pipe returned by [`solion_pipe_create`].
///
/// # Safety
/// `pipe` must be null or a live pointer returned by [`solion_pipe_create`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn solion_pipe_destroy(pipe: *mut SolionBytePipe) {
    if !pipe.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| unsafe { drop(Box::from_raw(pipe)) }));
    }
}

/// Publishes bytes into `pipe` (`dedup != 0` skips equal payloads). Returns `1`=sent, `0`=dedup, `-1`=err.
///
/// # Safety
/// `pipe` must be valid; if `len > 0`, `data` must point to `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn solion_pipe_publish(
    pipe: *mut SolionBytePipe,
    data: *const u8,
    len: usize,
    dedup: u8,
) -> i32 {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if pipe.is_null() || (len > 0 && data.is_null()) {
            set_last_error("null pipe or data pointer");
            return -1;
        }
        let payload = if len == 0 {
            Vec::new()
        } else {
            unsafe { core::slice::from_raw_parts(data, len) }.to_vec()
        };
        let Ok(mut tx) = (unsafe { (*pipe).tx.lock() }) else {
            set_last_error("pipe writer mutex poisoned");
            return -1;
        };
        if dedup != 0 {
            i32::from(tx.publish_if_changed(payload))
        } else {
            let _ = tx.publish(payload);
            1
        }
    }));
    res.unwrap_or(-1)
}

/// Publishes bytes into `pipe` with leading + trailing debounce (`min_interval_ms`).
/// Returns `1` if published immediately, `0` if deferred into the trailing slot, or `-1` on error.
///
/// # Safety
/// `pipe` must be valid; if `len > 0`, `data` must point to `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn solion_pipe_publish_debounced(
    pipe: *mut SolionBytePipe,
    data: *const u8,
    len: usize,
    min_interval_ms: u32,
) -> i32 {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if pipe.is_null() || (len > 0 && data.is_null()) {
            set_last_error("null pipe or data pointer");
            return -1;
        }
        let payload = if len == 0 {
            Vec::new()
        } else {
            unsafe { core::slice::from_raw_parts(data, len) }.to_vec()
        };
        let Ok(mut tx) = (unsafe { (*pipe).tx.lock() }) else {
            set_last_error("pipe writer mutex poisoned");
            return -1;
        };
        i32::from(tx.publish_throttled(
            payload,
            std::time::Duration::from_millis(u64::from(min_interval_ms)),
        ))
    }));
    res.unwrap_or(-1)
}

/// Enables or suppresses UI wakeups for `pipe` (e.g. off-screen page gating).
///
/// # Safety
/// `pipe` must be null or a valid live [`SolionBytePipe`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn solion_pipe_set_active(pipe: *mut SolionBytePipe, active: u8) {
    if !pipe.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            if let Ok(rx) = unsafe { (*pipe).rx.lock() } {
                rx.set_active(active != 0);
            }
        }));
    }
}

/// Wait-free polls `pipe` into `out_buf`. Returns copied byte length, `0` if unchanged, or `-1`.
///
/// # Safety
/// `pipe` must be valid; if `cap > 0`, `out_buf` must point to `cap` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn solion_pipe_poll(
    pipe: *mut SolionBytePipe,
    out_buf: *mut u8,
    cap: usize,
) -> i32 {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if pipe.is_null() {
            set_last_error("null pipe");
            return -1;
        }
        if let Ok(mut tx) = unsafe { (*pipe).tx.lock() } {
            let _ = tx.flush_throttled();
        }
        let Ok(mut rx) = (unsafe { (*pipe).rx.lock() }) else {
            set_last_error("pipe reader mutex poisoned");
            return -1;
        };
        let Some(data) = rx.poll() else {
            return 0;
        };
        if data.len() > cap || data.len() > i32::MAX as usize {
            set_last_error("output buffer too small for pipe payload");
            return -1;
        }
        if !data.is_empty() && !out_buf.is_null() {
            unsafe { ptr::copy_nonoverlapping(data.as_ptr(), out_buf, data.len()) };
        }
        data.len() as i32
    }));
    res.unwrap_or(-1)
}

/// Injects a synthetic multi-touch event (`phase`: `1=down, 2=move, 3=up`) through the real `evdev` parser.
/// Thread-safe: enqueues into a mutex-protected buffer and wakes the event-loop thread via `eventfd`.
///
/// # Safety
/// `h` must be a valid [`SolionHandle`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn solion_inject_touch_test(
    h: *mut SolionHandle,
    phase: u8,
    raw_x: i32,
    raw_y: i32,
) -> i32 {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if h.is_null() {
            set_last_error("null handle");
            return -1;
        }
        if !matches!(phase, 1..=3) {
            set_last_error("invalid touch phase (want 1=down, 2=move, 3=up)");
            return -1;
        }
        let handle = unsafe { &*h };
        let Ok(mut q) = handle.pending_test_touches.lock() else {
            set_last_error("touch queue mutex poisoned");
            return -1;
        };
        q.push((phase, raw_x, raw_y));
        drop(q);
        let _ = handle.runner.waker().wake();
        0
    }));
    res.unwrap_or_else(|_| {
        set_last_error("panic in solion_inject_touch_test");
        -1
    })
}

/// Copies the thread-local last error UTF-8 message into `out_buf`. Returns byte length written.
///
/// # Safety
/// If `cap > 0`, `out_buf` must be writable for `cap` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn solion_last_error(out_buf: *mut u8, cap: usize) -> usize {
    if out_buf.is_null() || cap == 0 {
        return 0;
    }
    LAST_ERR.with(|e| {
        let b = e.borrow();
        let n = b.len().min(cap.saturating_sub(1));
        unsafe {
            ptr::copy_nonoverlapping(b.as_ptr(), out_buf, n);
            out_buf.add(n).write(0);
        }
        n
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capi_byte_pipe_publish_debounced_leading_and_trailing() {
        let pipe = unsafe { solion_pipe_create(ptr::null()) };
        assert!(!pipe.is_null());
        let p1 = b"first";
        let p2 = b"mid";
        let p3 = b"final";
        assert_eq!(
            unsafe { solion_pipe_publish_debounced(pipe, p1.as_ptr(), p1.len(), 30) },
            1
        );
        assert_eq!(
            unsafe { solion_pipe_publish_debounced(pipe, p2.as_ptr(), p2.len(), 30) },
            0
        );
        assert_eq!(
            unsafe { solion_pipe_publish_debounced(pipe, p3.as_ptr(), p3.len(), 30) },
            0
        );
        let mut buf = [0u8; 32];
        let n1 = unsafe { solion_pipe_poll(pipe, buf.as_mut_ptr(), buf.len()) };
        assert_eq!(n1, p1.len() as i32);
        assert_eq!(&buf[..n1 as usize], p1);
        // Inside 30ms window nothing new is promoted yet.
        assert_eq!(
            unsafe { solion_pipe_poll(pipe, buf.as_mut_ptr(), buf.len()) },
            0
        );
        std::thread::sleep(std::time::Duration::from_millis(38));
        // Trailing settled value promotes automatically on poll.
        let n2 = unsafe { solion_pipe_poll(pipe, buf.as_mut_ptr(), buf.len()) };
        assert_eq!(n2, p3.len() as i32);
        assert_eq!(&buf[..n2 as usize], p3);
        unsafe { solion_pipe_destroy(pipe) };
    }
}
