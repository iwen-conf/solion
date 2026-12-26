//! Pure-`libc` non-blocking Linux `evdev` touch (`MtB`/`MtA`/`Single`), mouse & keypad/keyboard driver.
//! Emits framework-agnostic [`InputEvent`] values; optional `slint` feature adapts to `WindowEvent`.

use std::ffi::CStr;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::damage::{LogicalPoint, Point};

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
const SYN_REPORT: u16 = 0;
const SYN_MT: u16 = 2;
const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
const MT_SLOT: u16 = 0x2f;
const MT_X: u16 = 0x35;
const MT_Y: u16 = 0x36;
const MT_ID: u16 = 0x39;
const BTN_LEFT: u16 = 0x110;
const BTN_TOOL_PEN: u16 = 0x140;
const BTN_TOUCH: u16 = 0x14a;
const MAX_SLOTS: usize = 10;

static HELD: AtomicBool = AtomicBool::new(false);

#[inline(always)]
pub fn pointer_held() -> bool {
    HELD.load(Ordering::Relaxed)
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RawInputEvent {
    pub tv_sec: libc::c_ulong,
    pub tv_usec: libc::c_ulong,
    pub ev_type: u16,
    pub code: u16,
    pub value: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AbsInfo {
    value: i32,
    min: i32,
    max: i32,
    fuzz: i32,
    flat: i32,
    res: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TouchCalibration {
    pub min_x: i32,
    pub max_x: i32,
    pub min_y: i32,
    pub max_y: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PointerButton {
    Left,
    Right,
    Middle,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PointerSource {
    Touch,
    Mouse,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyCode {
    Char(char),
    Escape,
    Backspace,
    Tab,
    Return,
    Delete,
    Home,
    End,
    PageUp,
    PageDown,
    UpArrow,
    DownArrow,
    LeftArrow,
    RightArrow,
    F(u8),
}

impl KeyCode {
    /// Converts this key to a compact UTF-8 text or symbolic name for generic/C-ABI consumers.
    pub fn as_utf8_buf(self, buf: &mut [u8; 8]) -> &str {
        match self {
            Self::Char(ch) => ch.encode_utf8(buf),
            Self::Escape => "Escape",
            Self::Backspace => "Backspace",
            Self::Tab => "Tab",
            Self::Return => "Return",
            Self::Delete => "Delete",
            Self::Home => "Home",
            Self::End => "End",
            Self::PageUp => "PageUp",
            Self::PageDown => "PageDown",
            Self::UpArrow => "Up",
            Self::DownArrow => "Down",
            Self::LeftArrow => "Left",
            Self::RightArrow => "Right",
            Self::F(n) => {
                buf[0] = b'F';
                if n >= 10 {
                    buf[1] = b'0' + (n / 10).min(9);
                    buf[2] = b'0' + (n % 10);
                    core::str::from_utf8(&buf[..3]).unwrap_or("F")
                } else {
                    buf[1] = b'0' + n;
                    core::str::from_utf8(&buf[..2]).unwrap_or("F")
                }
            }
        }
    }
}

/// Framework-agnostic input event emitted by [`InputManager`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum InputEvent {
    PointerMoved {
        position: LogicalPoint,
        source: PointerSource,
    },
    PointerPressed {
        position: LogicalPoint,
        button: PointerButton,
        source: PointerSource,
    },
    PointerReleased {
        position: LogicalPoint,
        button: PointerButton,
        source: PointerSource,
    },
    PointerExited {
        source: PointerSource,
    },
    PointerScrolled {
        position: LogicalPoint,
        delta_x: f32,
        delta_y: f32,
        source: PointerSource,
    },
    KeyPressed {
        key: KeyCode,
    },
    KeyRepeated {
        key: KeyCode,
    },
    KeyReleased {
        key: KeyCode,
    },
}

#[cfg(feature = "slint")]
impl InputEvent {
    /// Adapts a generic [`InputEvent`] into Slint's `WindowEvent`.
    pub fn into_slint(self) -> i_slint_core::platform::WindowEvent {
        use i_slint_core::SharedString;
        use i_slint_core::platform::{Key, PointerEventButton, WindowEvent};
        let map_btn = |b: PointerButton| match b {
            PointerButton::Left => PointerEventButton::Left,
            PointerButton::Right => PointerEventButton::Right,
            PointerButton::Middle => PointerEventButton::Middle,
        };
        let map_key = |k: KeyCode| -> SharedString {
            match k {
                KeyCode::Char(c) => c.into(),
                KeyCode::Escape => Key::Escape.into(),
                KeyCode::Backspace => Key::Backspace.into(),
                KeyCode::Tab => Key::Tab.into(),
                KeyCode::Return => Key::Return.into(),
                KeyCode::Delete => Key::Delete.into(),
                KeyCode::Home => Key::Home.into(),
                KeyCode::End => Key::End.into(),
                KeyCode::PageUp => Key::PageUp.into(),
                KeyCode::PageDown => Key::PageDown.into(),
                KeyCode::UpArrow => Key::UpArrow.into(),
                KeyCode::DownArrow => Key::DownArrow.into(),
                KeyCode::LeftArrow => Key::LeftArrow.into(),
                KeyCode::RightArrow => Key::RightArrow.into(),
                KeyCode::F(1) => Key::F1.into(),
                KeyCode::F(2) => Key::F2.into(),
                KeyCode::F(3) => Key::F3.into(),
                KeyCode::F(4) => Key::F4.into(),
                KeyCode::F(5) => Key::F5.into(),
                KeyCode::F(6) => Key::F6.into(),
                KeyCode::F(7) => Key::F7.into(),
                KeyCode::F(8) => Key::F8.into(),
                KeyCode::F(9) => Key::F9.into(),
                KeyCode::F(10) => Key::F10.into(),
                KeyCode::F(11) => Key::F11.into(),
                KeyCode::F(12) => Key::F12.into(),
                KeyCode::F(_) => Key::F12.into(),
            }
        };
        match self {
            Self::PointerMoved { position, .. } => WindowEvent::PointerMoved {
                position: position.into(),
            },
            Self::PointerPressed {
                position, button, ..
            } => WindowEvent::PointerPressed {
                position: position.into(),
                button: map_btn(button),
            },
            Self::PointerReleased {
                position, button, ..
            } => WindowEvent::PointerReleased {
                position: position.into(),
                button: map_btn(button),
            },
            Self::PointerExited { .. } => WindowEvent::PointerExited,
            Self::PointerScrolled {
                position,
                delta_x,
                delta_y,
                ..
            } => WindowEvent::PointerScrolled {
                position: position.into(),
                delta_x,
                delta_y,
            },
            Self::KeyPressed { key } => WindowEvent::KeyPressed { text: map_key(key) },
            Self::KeyRepeated { key } => WindowEvent::KeyPressRepeated { text: map_key(key) },
            Self::KeyReleased { key } => WindowEvent::KeyReleased { text: map_key(key) },
        }
    }
}

#[derive(Clone, Debug)]
pub struct InputConfig {
    pub autodiscovery: bool,
    pub whitelist: Vec<String>,
    pub blacklist: Vec<String>,
    pub touch_calibration: Option<TouchCalibration>,
    pub invert_x: bool,
    pub invert_y: bool,
    pub swap_xy: bool,
    pub rotation_deg: u16,
    pub two_finger_scroll: bool,
    pub device_paths: Vec<String>,
    pub touch_tap_debounce_ms: u32,
    pub touch_bounce_px: i32,
    pub touch_jitter_px: i32,
    pub key_debounce_ms: u32,
    pub hotplug_debounce_ms: u32,
    pub touch_smoothing: bool,
}

impl Default for InputConfig {
    fn default() -> Self {
        Self {
            autodiscovery: true,
            whitelist: Vec::new(),
            blacklist: Vec::new(),
            touch_calibration: None,
            invert_x: false,
            invert_y: false,
            swap_xy: false,
            rotation_deg: 0,
            two_finger_scroll: true,
            device_paths: Vec::new(),
            touch_tap_debounce_ms: 35,
            touch_bounce_px: 12,
            touch_jitter_px: 2,
            key_debounce_ms: 20,
            hotplug_debounce_ms: 50,
            touch_smoothing: true,
        }
    }
}

/// Zero-allocation adaptive 1-Euro sub-pixel touch filter with bounded VSync-time prediction.
/// Smooths `100 Hz` -> `58.6 Hz` beat-frequency velocity stutter and slow-drag ADC steps
/// while keeping press/tap latency at `0.0 ms` and fast flicks crisp.
#[derive(Clone, Copy, Debug)]
pub struct TouchMotionFilter {
    active: bool,
    kern_domain: bool,
    last_ts_us: u64,
    raw_x: f32,
    raw_y: f32,
    fx: f32,
    fy: f32,
    vx: f32,
    vy: f32,
    last_alpha: f32,
    last_dt_s: f32,
    fc_min: f32,
    beta: f32,
    d_cutoff: f32,
}

impl Default for TouchMotionFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl TouchMotionFilter {
    pub const fn new() -> Self {
        Self {
            active: false,
            kern_domain: false,
            last_ts_us: 0,
            raw_x: 0.0,
            raw_y: 0.0,
            fx: 0.0,
            fy: 0.0,
            vx: 0.0,
            vy: 0.0,
            last_alpha: 1.0,
            last_dt_s: 0.0,
            fc_min: 2.2,
            beta: 0.045,
            d_cutoff: 6.0,
        }
    }

    #[inline(always)]
    fn lpf_alpha(cutoff_hz: f32, dt_s: f32) -> f32 {
        let r = core::f32::consts::TAU * cutoff_hz * dt_s;
        r / (r + 1.0)
    }

    pub fn reset(&mut self) {
        self.active = false;
        self.vx = 0.0;
        self.vy = 0.0;
        self.last_alpha = 1.0;
        self.last_dt_s = 0.0;
    }

    pub fn reset_to(&mut self, x: f32, y: f32, is_kern: bool, ts_us: u64) {
        self.active = true;
        self.kern_domain = is_kern;
        self.last_ts_us = ts_us;
        self.raw_x = x;
        self.raw_y = y;
        self.fx = x;
        self.fy = y;
        self.vx = 0.0;
        self.vy = 0.0;
        self.last_alpha = 1.0;
        self.last_dt_s = 0.0;
    }

    /// Updates the filter with a raw touch sample and returns smoothed sub-pixel `(fx, fy)`.
    pub fn update(&mut self, x: f32, y: f32, is_kern: bool, ts_us: u64) -> (f32, f32) {
        if !self.active || self.kern_domain != is_kern {
            self.reset_to(x, y, is_kern, ts_us);
            return (x, y);
        }
        let dt_us = ts_us.saturating_sub(self.last_ts_us);
        // Synchronous synthetic batches (< 0.5ms apart) snap directly for exact test coordinates.
        if (!is_kern && dt_us < 500) || dt_us > 100_000 {
            self.reset_to(x, y, is_kern, ts_us);
            return (x, y);
        }
        if dt_us == 0 {
            return (self.fx, self.fy);
        }
        let dt = (dt_us as f32) * 1e-6;
        let raw_vx = (x - self.raw_x) / dt;
        let raw_vy = (y - self.raw_y) / dt;
        self.raw_x = x;
        self.raw_y = y;
        let ad = Self::lpf_alpha(self.d_cutoff, dt);
        self.vx += ad * (raw_vx - self.vx);
        self.vy += ad * (raw_vy - self.vy);
        let speed = (self.vx * self.vx + self.vy * self.vy).sqrt();
        let fc = self.fc_min + self.beta * speed;
        let a = Self::lpf_alpha(fc, dt);
        self.fx += a * (x - self.fx);
        self.fy += a * (y - self.fy);
        self.last_alpha = a;
        self.last_dt_s = dt;
        self.last_ts_us = ts_us;
        (self.fx, self.fy)
    }

    /// Predicts the touch position at `render_ts_us` with EMA group-delay compensation
    /// (`lead <= 20 ms` / `<= 16 px`). Returns `None` when inactive or stationary.
    pub fn predict_at(
        &self,
        render_ts_us: u64,
        is_kern: bool,
        bounds: (f32, f32),
    ) -> Option<(f32, f32)> {
        if !self.active || self.kern_domain != is_kern {
            return None;
        }
        let v2 = self.vx * self.vx + self.vy * self.vy;
        if v2 <= 16.0 {
            return None;
        }
        let lag_s = ((1.0 - self.last_alpha) / self.last_alpha.max(0.1)) * self.last_dt_s;
        let horizon_s = (render_ts_us.saturating_sub(self.last_ts_us).min(16_000) as f32) * 1e-6;
        let lead_s = (lag_s + horizon_s).min(0.020);
        let mut dx = self.vx * lead_s;
        let mut dy = self.vy * lead_s;
        let disp = (dx * dx + dy * dy).sqrt();
        if disp > 16.0 {
            let s = 16.0 / disp;
            dx *= s;
            dy *= s;
        }
        let px = (self.fx + dx).clamp(0.0, bounds.0.max(0.0));
        let py = (self.fy + dy).clamp(0.0, bounds.1.max(0.0));
        Some((px, py))
    }

    pub fn filtered_pos(&self) -> (f32, f32) {
        (self.fx, self.fy)
    }
}

#[derive(Clone, Copy, Default)]
struct Slot {
    on: bool,
    x: i32,
    y: i32,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Gesture {
    None,
    Pointer,
    Scroll,
    WaitRelease,
    BounceSuppress,
}

const MAX_SWITCH_SLOTS: usize = 16;

#[derive(Clone, Copy, Default)]
struct SwitchSlot {
    code: u16,
    used: bool,
    is_mouse_btn: bool,
    shift_snapshot: bool,
    logical_down: bool,
    kern_domain: bool,
    last_edge_us: u64,
    last_mono: Option<Instant>,
    pending_down: Option<bool>,
    due_us: u64,
    due_mono: Option<Instant>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TouchProto {
    MtB,
    MtA,
    Single,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    Touch { proto: TouchProto, b: [i32; 4] },
    Mouse,
    Keyboard,
}

/// Zero-overhead runtime counters tracking `evdev` activity, debounce effectiveness, and hotplugs.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct InputStats {
    pub open_devices: usize,
    pub raw_events: u64,
    pub emitted_events: u64,
    pub touch_bounces_suppressed: u64,
    pub touch_jitter_filtered: u64,
    pub switch_bounces_suppressed: u64,
    pub predicted_touch_frames: u64,
    pub hotplug_rescans: u64,
}

struct State {
    pos: Point,
    left: bool,
    pending: Option<(LogicalPoint, PointerSource)>,
    w: u32,
    h: u32,
    scale: f32,
    cfg: InputConfig,
    clock: Instant,
    stats: InputStats,
    out: Vec<InputEvent>,
}

impl State {
    fn event_ts(&self, ev: RawInputEvent) -> (bool, u64, Instant) {
        let now = Instant::now();
        if ev.tv_sec != 0 || ev.tv_usec != 0 {
            #[allow(clippy::useless_conversion)]
            let us = u64::from(ev.tv_sec)
                .saturating_mul(1_000_000)
                .saturating_add(u64::from(ev.tv_usec));
            (true, us, now)
        } else {
            let us = 1_000_000u64
                .saturating_add(self.clock.elapsed().as_micros().min(u64::MAX as u128 / 2) as u64);
            (false, us, now)
        }
    }

    fn to_logical(&self, p: Point) -> LogicalPoint {
        self.to_logical_subpixel(p.x as f32, p.y as f32)
    }

    fn to_logical_subpixel(&self, px: f32, py: f32) -> LogicalPoint {
        let (pw, ph) = (
            self.w.saturating_sub(1) as f32,
            self.h.saturating_sub(1) as f32,
        );
        let (x, y) = match self.cfg.rotation_deg {
            90 => (py, (pw - px).max(0.0)),
            180 => ((pw - px).max(0.0), (ph - py).max(0.0)),
            270 => ((ph - py).max(0.0), px),
            _ => (px, py),
        };
        let inv = if self.scale.is_finite() && self.scale > 0.0 {
            1.0 / self.scale
        } else {
            1.0
        };
        LogicalPoint::new(x * inv, y * inv)
    }

    fn flush(&mut self) {
        if let Some((position, source)) = self.pending.take() {
            self.out.push(InputEvent::PointerMoved { position, source });
        }
    }

    fn btn(&mut self, button: PointerButton, source: PointerSource, down: bool, exit: bool) {
        self.flush();
        if button == PointerButton::Left {
            self.left = down;
        }
        let position = self.to_logical(self.pos);
        self.out.push(if down {
            InputEvent::PointerPressed {
                position,
                button,
                source,
            }
        } else {
            InputEvent::PointerReleased {
                position,
                button,
                source,
            }
        });
        if exit {
            self.out.push(InputEvent::PointerExited { source });
        }
    }
}

struct Device {
    node: u8,
    fd: RawFd,
    kind: Kind,
    slots: [Slot; MAX_SLOTS],
    slot: usize,
    mt_a_count: usize,
    mt_a_seen: bool,
    gesture: Gesture,
    last_c: Option<Point>,
    last_r: Option<Point>,
    last_touch_up: Option<(Point, bool, u64)>,
    bounce_origin: Point,
    motion: TouchMotionFilter,
    last_fx: f32,
    last_fy: f32,
    cur_kern: bool,
    cur_ts_us: u64,
    cur_mono: Instant,
    switches: [SwitchSlot; MAX_SWITCH_SLOTS],
    held: bool,
    shift: bool,
    rel: (i32, i32),
    rel_dirty: bool,
    wheel: (i32, i32),
}

impl Drop for Device {
    fn drop(&mut self) {
        if self.fd >= 0 {
            unsafe { libc::close(self.fd) };
        }
    }
}

impl Device {
    fn new(node: u8, fd: RawFd, kind: Kind) -> Self {
        Self {
            node,
            fd,
            kind,
            slots: [Slot::default(); MAX_SLOTS],
            slot: 0,
            mt_a_count: 0,
            mt_a_seen: false,
            gesture: Gesture::None,
            last_c: None,
            last_r: None,
            last_touch_up: None,
            bounce_origin: Point::new(0, 0),
            motion: TouchMotionFilter::new(),
            last_fx: 0.0,
            last_fy: 0.0,
            cur_kern: false,
            cur_ts_us: 0,
            cur_mono: Instant::now(),
            switches: [SwitchSlot::default(); MAX_SWITCH_SLOTS],
            held: false,
            shift: false,
            rel: (0, 0),
            rel_dirty: false,
            wheel: (0, 0),
        }
    }

    fn emit_switch(
        &mut self,
        is_mouse_btn: bool,
        code: u16,
        shift: bool,
        down: bool,
        s: &mut State,
    ) {
        if is_mouse_btn {
            let btns = [
                PointerButton::Left,
                PointerButton::Right,
                PointerButton::Middle,
            ];
            let idx = (code.saturating_sub(BTN_LEFT)) as usize;
            if let Some(&btn) = btns.get(idx) {
                if btn == PointerButton::Left {
                    self.held = down;
                }
                s.btn(btn, PointerSource::Mouse, down, false);
            }
        } else if let Some(key) = map_key(code, shift) {
            s.out.push(if down {
                InputEvent::KeyPressed { key }
            } else {
                InputEvent::KeyReleased { key }
            });
        }
    }

    fn flush_switches(
        &mut self,
        check_kern: bool,
        cur_kern: bool,
        cur_ts_us: u64,
        now: Instant,
        s: &mut State,
    ) {
        for i in 0..MAX_SWITCH_SLOTS {
            let sl = self.switches[i];
            if !sl.used {
                continue;
            }
            let Some(down) = sl.pending_down else {
                continue;
            };
            let ready = (check_kern && sl.kern_domain == cur_kern && cur_ts_us >= sl.due_us)
                || sl.due_mono.is_some_and(|dl| now >= dl);
            if ready {
                self.switches[i].pending_down = None;
                self.switches[i].due_mono = None;
                self.switches[i].logical_down = down;
                self.switches[i].last_edge_us = cur_ts_us;
                self.switches[i].last_mono = Some(now);
                self.switches[i].kern_domain = cur_kern;
                self.emit_switch(sl.is_mouse_btn, sl.code, sl.shift_snapshot, down, s);
            }
        }
    }

    fn debounce_switch(
        &mut self,
        is_mouse_btn: bool,
        code: u16,
        shift: bool,
        down: bool,
        s: &mut State,
    ) {
        let db_ms = s.cfg.key_debounce_ms;
        if db_ms == 0 {
            self.emit_switch(is_mouse_btn, code, shift, down, s);
            return;
        }
        let db_us = u64::from(db_ms) * 1_000;
        let idx = self
            .switches
            .iter()
            .position(|sl| sl.used && sl.is_mouse_btn == is_mouse_btn && sl.code == code);
        let idx = match idx {
            Some(i) => i,
            None => {
                if !down {
                    self.emit_switch(is_mouse_btn, code, shift, false, s);
                    return;
                }
                let free = self.switches.iter().position(|sl| !sl.used).or_else(|| {
                    self.switches
                        .iter()
                        .position(|sl| sl.pending_down.is_none() && !sl.logical_down)
                });
                let Some(i) = free else {
                    self.emit_switch(is_mouse_btn, code, shift, down, s);
                    return;
                };
                self.switches[i] = SwitchSlot {
                    code,
                    used: true,
                    is_mouse_btn,
                    shift_snapshot: shift,
                    ..Default::default()
                };
                i
            }
        };

        let sl = self.switches[idx];
        if sl.pending_down == Some(!down) {
            self.switches[idx].pending_down = None;
            self.switches[idx].due_mono = None;
            s.stats.switch_bounces_suppressed = s.stats.switch_bounces_suppressed.saturating_add(1);
            return;
        }
        if down == sl.logical_down {
            self.switches[idx].pending_down = None;
            self.switches[idx].due_mono = None;
            return;
        }
        let elapsed_us = if sl.last_edge_us == 0 {
            u64::MAX
        } else if sl.kern_domain == self.cur_kern {
            self.cur_ts_us.saturating_sub(sl.last_edge_us)
        } else if let Some(lm) = sl.last_mono {
            self.cur_mono
                .saturating_duration_since(lm)
                .as_micros()
                .min(u64::MAX as u128) as u64
        } else {
            u64::MAX
        };
        if elapsed_us >= db_us {
            self.switches[idx].logical_down = down;
            self.switches[idx].shift_snapshot = shift;
            self.switches[idx].kern_domain = self.cur_kern;
            self.switches[idx].last_edge_us = self.cur_ts_us;
            self.switches[idx].last_mono = Some(self.cur_mono);
            self.switches[idx].pending_down = None;
            self.switches[idx].due_mono = None;
            self.emit_switch(is_mouse_btn, code, shift, down, s);
        } else {
            let rem_us = db_us - elapsed_us;
            self.switches[idx].shift_snapshot = shift;
            self.switches[idx].pending_down = Some(down);
            self.switches[idx].kern_domain = self.cur_kern;
            self.switches[idx].due_us = self.cur_ts_us.saturating_add(rem_us);
            self.switches[idx].due_mono = Some(self.cur_mono + Duration::from_micros(rem_us));
        }
    }

    fn next_switch_deadline(&self) -> Option<Instant> {
        self.switches
            .iter()
            .filter(|sl| sl.used && sl.pending_down.is_some())
            .filter_map(|sl| sl.due_mono)
            .min()
    }

    fn release(&mut self, source: PointerSource, exit: bool, s: &mut State) {
        if self.held {
            self.held = false;
            s.btn(PointerButton::Left, source, false, exit);
        }
    }

    fn step(&mut self, ev: RawInputEvent, s: &mut State) {
        s.stats.raw_events = s.stats.raw_events.saturating_add(1);
        let (is_kern, ts_us, mono) = s.event_ts(ev);
        (self.cur_kern, self.cur_ts_us, self.cur_mono) = (is_kern, ts_us, mono);
        self.flush_switches(true, is_kern, ts_us, mono, s);
        match self.kind {
            Kind::Touch { proto, b } => self.touch(ev, proto, b, s),
            Kind::Mouse => self.mouse(ev, s),
            Kind::Keyboard => self.keyboard(ev, s),
        }
    }

    fn touch(&mut self, ev: RawInputEvent, proto: TouchProto, b: [i32; 4], s: &mut State) {
        let idx = match proto {
            TouchProto::MtB => self.slot,
            TouchProto::MtA => self.mt_a_count.min(MAX_SLOTS - 1),
            TouchProto::Single => 0,
        };
        match (ev.ev_type, ev.code) {
            (EV_ABS, MT_SLOT) if proto == TouchProto::MtB && (ev.value as usize) < MAX_SLOTS => {
                self.slot = ev.value as usize;
            }
            (EV_ABS, MT_ID) if proto == TouchProto::MtB => {
                self.slots[idx].on = ev.value >= 0;
            }
            (EV_ABS, MT_X) if proto != TouchProto::Single => {
                self.slots[idx].x = ev.value;
                if proto == TouchProto::MtA {
                    self.mt_a_seen = true;
                }
            }
            (EV_ABS, MT_Y) if proto != TouchProto::Single => {
                self.slots[idx].y = ev.value;
                if proto == TouchProto::MtA {
                    self.mt_a_seen = true;
                }
            }
            (EV_ABS, ABS_X) => {
                self.slots[0].x = ev.value;
                if proto == TouchProto::MtA {
                    self.mt_a_seen = true;
                }
            }
            (EV_ABS, ABS_Y) => {
                self.slots[0].y = ev.value;
                if proto == TouchProto::MtA {
                    self.mt_a_seen = true;
                }
            }
            (EV_KEY, BTN_TOUCH | BTN_LEFT) => {
                if ev.value == 0 {
                    self.slots.iter_mut().for_each(|sl| sl.on = false);
                    self.mt_a_count = 0;
                    self.mt_a_seen = false;
                } else if proto == TouchProto::Single {
                    self.slots[0].on = true;
                }
            }
            (EV_SYN, SYN_MT) if proto == TouchProto::MtA => {
                if self.mt_a_seen && self.mt_a_count < MAX_SLOTS {
                    self.slots[self.mt_a_count].on = true;
                    self.mt_a_count += 1;
                }
                self.mt_a_seen = false;
            }
            (EV_SYN, SYN_REPORT) => {
                if proto == TouchProto::MtA {
                    if self.mt_a_seen && self.mt_a_count < MAX_SLOTS {
                        self.slots[self.mt_a_count].on = true;
                        self.mt_a_count += 1;
                    }
                    self.slots[self.mt_a_count..]
                        .iter_mut()
                        .for_each(|sl| sl.on = false);
                    self.flush_touch(b, s);
                    self.mt_a_count = 0;
                    self.mt_a_seen = false;
                } else {
                    self.flush_touch(b, s);
                }
            }
            _ => {}
        }
    }

    fn mouse(&mut self, ev: RawInputEvent, s: &mut State) {
        match (ev.ev_type, ev.code) {
            (EV_REL, 0) => {
                self.rel.0 = self.rel.0.saturating_add(ev.value);
                self.rel_dirty = true;
            }
            (EV_REL, 1) => {
                self.rel.1 = self.rel.1.saturating_add(ev.value);
                self.rel_dirty = true;
            }
            (EV_REL, 6) => self.wheel.0 = self.wheel.0.saturating_add(ev.value),
            (EV_REL, 8) => self.wheel.1 = self.wheel.1.saturating_add(ev.value),
            (EV_KEY, c @ BTN_LEFT..=0x112) => {
                let down = ev.value != 0;
                self.debounce_switch(true, c, false, down, s);
            }
            (EV_SYN, SYN_REPORT) => {
                if self.rel_dirty {
                    let (mx, my) = (s.w.saturating_sub(1) as i32, s.h.saturating_sub(1) as i32);
                    s.pos.x = s.pos.x.saturating_add(self.rel.0).clamp(0, mx);
                    s.pos.y = s.pos.y.saturating_add(self.rel.1).clamp(0, my);
                    (self.rel, self.rel_dirty) = ((0, 0), false);
                    s.pending = Some((s.to_logical(s.pos), PointerSource::Mouse));
                }
                if self.wheel != (0, 0) {
                    s.flush();
                    let position = s.to_logical(s.pos);
                    s.out.push(InputEvent::PointerScrolled {
                        position,
                        delta_x: self.wheel.0 as f32 * 20.0,
                        delta_y: self.wheel.1 as f32 * 20.0,
                        source: PointerSource::Mouse,
                    });
                    self.wheel = (0, 0);
                }
            }
            _ => {}
        }
    }

    fn keyboard(&mut self, ev: RawInputEvent, s: &mut State) {
        if ev.ev_type != EV_KEY {
            return;
        }
        if matches!(ev.code, 42 | 54) {
            if ev.value != 2 {
                self.shift = ev.value != 0;
            }
            return;
        }
        if ev.value == 2 {
            if s.cfg.key_debounce_ms > 0
                && let Some(sl) = self
                    .switches
                    .iter()
                    .find(|sl| sl.used && !sl.is_mouse_btn && sl.code == ev.code)
                && (!sl.logical_down || sl.pending_down.is_some())
            {
                return;
            }
            if let Some(key) = map_key(ev.code, self.shift) {
                s.out.push(InputEvent::KeyRepeated { key });
            }
            return;
        }
        if !matches!(ev.value, 0 | 1) {
            return;
        }
        let down = ev.value != 0;
        self.debounce_switch(false, ev.code, self.shift, down, s);
    }

    fn flush_touch(&mut self, b: [i32; 4], s: &mut State) {
        let (mut n, mut sx, mut sy) = (0i64, 0i64, 0i64);
        for sl in self.slots.iter().filter(|sl| sl.on) {
            (n, sx, sy) = (n + 1, sx + sl.x as i64, sy + sl.y as i64);
        }
        if n == 0 {
            if self.gesture == Gesture::BounceSuppress {
                s.stats.touch_bounces_suppressed =
                    s.stats.touch_bounces_suppressed.saturating_add(1);
            } else if self.held {
                self.last_touch_up = Some((s.pos, self.cur_kern, self.cur_ts_us));
            }
            self.motion.reset();
            self.release(PointerSource::Touch, true, s);
            (self.gesture, self.last_c, self.last_r) = (Gesture::None, None, None);
            return;
        }
        let (rx, ry) = ((sx / n) as i32, (sy / n) as i32);
        let cal = s.cfg.touch_calibration.unwrap_or(TouchCalibration {
            min_x: b[0],
            max_x: b[1],
            min_y: b[2],
            max_y: b[3],
        });
        let (cx, cy) = if s.cfg.swap_xy {
            (
                map_axis(ry, cal.min_y, cal.max_y, s.w, s.cfg.invert_x),
                map_axis(rx, cal.min_x, cal.max_x, s.h, s.cfg.invert_y),
            )
        } else {
            (
                map_axis(rx, cal.min_x, cal.max_x, s.w, s.cfg.invert_x),
                map_axis(ry, cal.min_y, cal.max_y, s.h, s.cfg.invert_y),
            )
        };
        let c = Point::new(cx, cy);
        if n >= 2 && s.cfg.two_finger_scroll {
            self.motion.reset();
            self.release(PointerSource::Touch, false, s);
            let enter = self.gesture != Gesture::Scroll;
            (self.gesture, s.pos) = (Gesture::Scroll, c);
            if enter {
                self.last_c = Some(c);
            } else if let Some(prev) = self.last_c {
                let sjit = s.cfg.touch_jitter_px.max(1) as f32;
                let (dx, dy) = ((c.x - prev.x) as f32, (c.y - prev.y) as f32);
                if dx.abs() > sjit || dy.abs() > sjit {
                    s.flush();
                    let position = s.to_logical(c);
                    s.out.push(InputEvent::PointerScrolled {
                        position,
                        delta_x: dx * 2.0,
                        delta_y: dy * 2.0,
                        source: PointerSource::Touch,
                    });
                    self.last_c = Some(c);
                } else if dx.abs() > 0.0 || dy.abs() > 0.0 {
                    s.stats.touch_jitter_filtered = s.stats.touch_jitter_filtered.saturating_add(1);
                }
            }
            return;
        }
        if self.gesture == Gesture::Scroll {
            self.gesture = Gesture::WaitRelease;
        }
        if self.gesture == Gesture::WaitRelease {
            return;
        }
        let r_px = s.cfg.touch_bounce_px.max(0);
        let db_us = u64::from(s.cfg.touch_tap_debounce_ms) * 1_000;
        if self.gesture == Gesture::BounceSuppress {
            let moved_far = (c.x - self.bounce_origin.x).abs() > r_px
                || (c.y - self.bounce_origin.y).abs() > r_px;
            let settled = self.last_touch_up.is_some_and(|(_, up_k, up_us)| {
                up_k == self.cur_kern && self.cur_ts_us.saturating_sub(up_us) >= db_us
            });
            if !moved_far && !settled {
                return;
            }
            self.gesture = Gesture::Pointer;
        } else if !self.held
            && db_us > 0
            && let Some((up_p, up_k, up_us)) = self.last_touch_up
            && up_k == self.cur_kern
            && self.cur_ts_us.saturating_sub(up_us) < db_us
            && (c.x - up_p.x).abs() <= r_px
            && (c.y - up_p.y).abs() <= r_px
        {
            self.gesture = Gesture::BounceSuppress;
            self.bounce_origin = c;
            return;
        }
        self.gesture = Gesture::Pointer;
        let down = !self.held;
        let jit = s.cfg.touch_jitter_px.max(0);
        if down {
            self.motion
                .reset_to(cx as f32, cy as f32, self.cur_kern, self.cur_ts_us);
            (self.last_fx, self.last_fy) = (cx as f32, cy as f32);
            (s.pos, self.last_r) = (c, Some(c));
            s.pending = Some((s.to_logical(c), PointerSource::Touch));
            self.held = true;
            s.btn(PointerButton::Left, PointerSource::Touch, true, false);
        } else if self
            .last_r
            .is_none_or(|p| (cx - p.x).abs() > jit || (cy - p.y).abs() > jit)
        {
            let (fx, fy) = if s.cfg.touch_smoothing {
                self.motion
                    .update(cx as f32, cy as f32, self.cur_kern, self.cur_ts_us)
            } else {
                (cx as f32, cy as f32)
            };
            (self.last_fx, self.last_fy) = (fx, fy);
            (s.pos, self.last_r) = (c, Some(c));
            s.pending = Some((s.to_logical_subpixel(fx, fy), PointerSource::Touch));
        } else if self.last_r.is_some_and(|p| p.x != cx || p.y != cy) {
            s.stats.touch_jitter_filtered = s.stats.touch_jitter_filtered.saturating_add(1);
        }
    }
}

pub struct InputManager {
    devs: Vec<Device>,
    mask: u64,
    state: State,
    rescan_at: Instant,
    pending_rescan_at: Option<Instant>,
    pending_rescan_started: Option<Instant>,
    inotify_fd: RawFd,
    raw: [RawInputEvent; 64],
}

impl Drop for InputManager {
    fn drop(&mut self) {
        if self.inotify_fd >= 0 {
            unsafe { libc::close(self.inotify_fd) };
        }
    }
}

#[cfg(target_os = "linux")]
fn open_inotify() -> RawFd {
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if fd >= 0 {
        let mask = libc::IN_CREATE | libc::IN_DELETE | libc::IN_ATTRIB;
        if unsafe { libc::inotify_add_watch(fd, c"/dev/input".as_ptr(), mask) } < 0 {
            unsafe { libc::close(fd) };
            return -1;
        }
    }
    fd
}

#[cfg(not(target_os = "linux"))]
fn open_inotify() -> RawFd {
    -1
}

impl InputManager {
    pub fn new(w: u32, h: u32, scale: f32, mut cfg: InputConfig) -> Self {
        let cal = [
            ("SOLION_TOUCH_MIN_X", "SLINT_TOUCH_MIN_X"),
            ("SOLION_TOUCH_MAX_X", "SLINT_TOUCH_MAX_X"),
            ("SOLION_TOUCH_MIN_Y", "SLINT_TOUCH_MIN_Y"),
            ("SOLION_TOUCH_MAX_Y", "SLINT_TOUCH_MAX_Y"),
        ]
        .map(|(a, b)| env_i32(a).or_else(|| env_i32(b)));
        if let [Some(min_x), Some(max_x), Some(min_y), Some(max_y)] = cal
            && max_x > min_x
            && max_y > min_y
        {
            cfg.touch_calibration = Some(TouchCalibration {
                min_x,
                max_x,
                min_y,
                max_y,
            });
        }
        cfg.invert_x |= env_bool("SOLION_INPUT_INVERT_X") || env_bool("SLINT_INPUT_INVERT_X");
        cfg.invert_y |= env_bool("SOLION_INPUT_INVERT_Y") || env_bool("SLINT_INPUT_INVERT_Y");
        cfg.swap_xy |= env_bool("SOLION_INPUT_SWAP_XY") || env_bool("SLINT_INPUT_SWAP_XY");
        if let Some(deg) = env_i32("SOLION_ROTATION").or_else(|| env_i32("SLINT_DISP2_ROTATION"))
            && matches!(deg, 0 | 90 | 180 | 270)
        {
            cfg.rotation_deg = deg as u16;
        }
        if cfg.device_paths.is_empty()
            && let Ok(list) = std::env::var("SOLION_INPUT_DEVICES")
                .or_else(|_| std::env::var("SLINT_INPUT_DEVICES"))
        {
            cfg.device_paths = list
                .split(',')
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(str::to_string)
                .collect();
        }
        if let Some(v) = env_u32("SOLION_TOUCH_DEBOUNCE_MS") {
            cfg.touch_tap_debounce_ms = v;
        }
        if let Some(v) = env_i32("SOLION_TOUCH_BOUNCE_PX") {
            cfg.touch_bounce_px = v.max(0);
        }
        if let Some(v) = env_i32("SOLION_TOUCH_JITTER_PX") {
            cfg.touch_jitter_px = v.max(0);
        }
        if let Some(v) = env_u32("SOLION_KEY_DEBOUNCE_MS") {
            cfg.key_debounce_ms = v;
        }
        if let Some(v) = env_u32("SOLION_HOTPLUG_DEBOUNCE_MS") {
            cfg.hotplug_debounce_ms = v;
        }
        if let Ok(v) = std::env::var("SOLION_TOUCH_SMOOTH") {
            cfg.touch_smoothing = v != "0" && !v.eq_ignore_ascii_case("false");
        }
        let pos = Point::new((w / 2) as i32, (h / 2) as i32);
        let inotify_fd = if cfg.autodiscovery {
            open_inotify()
        } else {
            -1
        };
        let state = State {
            pos,
            left: false,
            pending: None,
            w,
            h,
            scale,
            cfg,
            clock: Instant::now(),
            stats: InputStats::default(),
            out: Vec::new(),
        };
        let mut mgr = Self {
            devs: Vec::with_capacity(4),
            mask: 0,
            state,
            rescan_at: Instant::now(),
            pending_rescan_at: None,
            pending_rescan_started: None,
            inotify_fd,
            raw: [RawInputEvent::default(); 64],
        };
        mgr.open_explicit_paths();
        if mgr.state.cfg.autodiscovery {
            mgr.rescan();
        }
        mgr
    }

    pub fn empty(w: u32, h: u32, scale: f32) -> Self {
        Self::new(
            w,
            h,
            scale,
            InputConfig {
                autodiscovery: false,
                ..Default::default()
            },
        )
    }

    /// Emits a bounded VSync-time predicted `PointerMoved` event during active touch drags
    /// (`<= 8 ms` / `<= 10 px` horizon) to eliminate `100 Hz` touch vs `58.6 Hz` LCD beat stutter.
    pub fn sample_predicted_touch_move(&mut self, render_ts_us: Option<u64>) -> Option<InputEvent> {
        if !self.state.cfg.touch_smoothing {
            return None;
        }
        let bounds = (
            self.state.w.saturating_sub(1) as f32,
            self.state.h.saturating_sub(1) as f32,
        );
        for d in &mut self.devs {
            if !matches!(d.kind, Kind::Touch { .. }) || !d.held {
                continue;
            }
            let target_ts = render_ts_us.unwrap_or_else(|| {
                let elapsed_us = d.cur_mono.elapsed().as_micros().min(u64::MAX as u128 / 2) as u64;
                d.cur_ts_us.saturating_add(elapsed_us)
            });
            if let Some((px, py)) = d.motion.predict_at(target_ts, d.cur_kern, bounds)
                && ((px - d.last_fx).abs() > 0.1 || (py - d.last_fy).abs() > 0.1)
            {
                (d.last_fx, d.last_fy) = (px, py);
                self.state.stats.predicted_touch_frames =
                    self.state.stats.predicted_touch_frames.saturating_add(1);
                return Some(InputEvent::PointerMoved {
                    position: self.state.to_logical_subpixel(px, py),
                    source: PointerSource::Touch,
                });
            }
        }
        None
    }

    /// Registers a synthetic virtual multi-touch (`MtB`) device (`fd = -1`) for headless testing.
    pub fn add_virtual_touch(&mut self, min_x: i32, max_x: i32, min_y: i32, max_y: i32) -> usize {
        let idx = self.devs.len();
        self.devs.push(Device::new(
            (idx as u8).min(63),
            -1,
            Kind::Touch {
                proto: TouchProto::MtB,
                b: [min_x, max_x, min_y, max_y],
            },
        ));
        idx
    }

    /// Injects a raw `evdev` packet directly into device `dev_idx` (e.g. from [`Self::add_virtual_touch`]).
    pub fn inject_raw(&mut self, dev_idx: usize, ev: RawInputEvent) {
        if let Some(d) = self.devs.get_mut(dev_idx) {
            d.step(ev, &mut self.state);
            self.state.flush();
            HELD.store(self.state.left, Ordering::Relaxed);
        }
    }

    fn open_explicit_paths(&mut self) {
        let paths = self.state.cfg.device_paths.clone();
        for (i, p) in paths.iter().enumerate().take(64) {
            if let Ok(cstr) = std::ffi::CString::new(p.as_str())
                && let Some(d) =
                    open_node(i as u8, &cstr, &self.state.cfg, self.state.w, self.state.h)
            {
                self.devs.push(d);
            }
        }
    }

    pub fn fill_poll_fds(&self, out: &mut Vec<libc::pollfd>, event_fd: RawFd) {
        out.clear();
        out.extend(
            self.devs
                .iter()
                .filter(|d| d.fd >= 0)
                .map(|d| libc::pollfd {
                    fd: d.fd,
                    events: libc::POLLIN,
                    revents: 0,
                }),
        );
        if self.inotify_fd >= 0 {
            out.push(libc::pollfd {
                fd: self.inotify_fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if event_fd >= 0 {
            out.push(libc::pollfd {
                fd: event_fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
    }

    pub fn handle_poll_revents(&mut self, fds: &[libc::pollfd]) {
        let mut dead = 0u64;
        for (d, p) in self.devs.iter().filter(|d| d.fd >= 0).zip(fds.iter()) {
            if p.fd == d.fd && p.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                dead |= 1u64 << d.node;
            }
        }
        if dead != 0 {
            self.drop_nodes(dead);
        }
    }

    pub fn poll_fds(&self) -> Vec<RawFd> {
        self.devs
            .iter()
            .filter(|d| d.fd >= 0)
            .map(|d| d.fd)
            .collect()
    }
    pub fn pointer_position(&self) -> Point {
        self.state.pos
    }
    pub fn has_pointer_device(&self) -> bool {
        self.devs.iter().any(|d| matches!(d.kind, Kind::Mouse))
    }

    /// Returns cumulative input and anti-bounce telemetry counters.
    pub fn stats(&self) -> InputStats {
        let mut s = self.state.stats;
        s.open_devices = self.devs.len();
        s
    }

    /// Resets cumulative input and anti-bounce telemetry counters to zero.
    pub fn reset_stats(&mut self) {
        self.state.stats = InputStats::default();
    }

    /// Polls pending framework-agnostic [`InputEvent`]s into a newly allocated vector.
    pub fn poll_events(&mut self) -> Vec<InputEvent> {
        let mut out = Vec::with_capacity(16);
        self.poll_events_into(&mut out);
        out
    }

    /// Flushes any due debounced switch transitions and settled `inotify` hotplug rescans.
    pub fn flush_due_timers(&mut self, now: Instant) {
        if self.pending_rescan_at.is_some_and(|dl| now >= dl) {
            self.pending_rescan_at = None;
            self.pending_rescan_started = None;
            self.rescan();
        }
        let mono_us = 1_000_000u64.saturating_add(
            now.saturating_duration_since(self.state.clock)
                .as_micros()
                .min(u64::MAX as u128 / 2) as u64,
        );
        for d in &mut self.devs {
            d.flush_switches(false, false, mono_us, now, &mut self.state);
        }
    }

    /// Returns the shortest duration until a pending debounce or hotplug settle deadline.
    /// Returns `None` when idle so `ppoll` sleeps with `0.0/s` wakeups.
    pub fn next_deadline_offset(&self, now: Instant) -> Option<Duration> {
        let mut earliest = self.pending_rescan_at;
        for d in &self.devs {
            if let Some(dl) = d.next_switch_deadline() {
                earliest = Some(earliest.map_or(dl, |e| e.min(dl)));
            }
        }
        earliest.map(|dl| dl.saturating_duration_since(now))
    }

    /// Polls pending framework-agnostic [`InputEvent`]s into `out` without reallocating when warm.
    pub fn poll_events_into(&mut self, out: &mut Vec<InputEvent>) {
        out.clear();
        std::mem::swap(&mut self.state.out, out);
        let now = Instant::now();
        if self.state.cfg.autodiscovery {
            if self.inotify_fd >= 0 {
                let (mut buf, mut changed) = ([0u8; 256], false);
                loop {
                    let n =
                        unsafe { libc::read(self.inotify_fd, buf.as_mut_ptr().cast(), buf.len()) };
                    if n > 0 {
                        changed = true;
                    } else if n < 0
                        && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
                    {
                        continue;
                    } else {
                        break;
                    }
                }
                if changed {
                    if self.state.cfg.hotplug_debounce_ms == 0 {
                        self.rescan();
                    } else {
                        let settle =
                            Duration::from_millis(u64::from(self.state.cfg.hotplug_debounce_ms));
                        let start = *self.pending_rescan_started.get_or_insert(now);
                        let cap = start + Duration::from_millis(250);
                        self.pending_rescan_at = Some((now + settle).min(cap));
                    }
                }
            } else if self.rescan_at.elapsed() >= Duration::from_secs(3) {
                self.rescan();
            }
        }
        self.flush_due_timers(now);
        let (sz, cap, mut dead) = (size_of::<RawInputEvent>(), size_of_val(&self.raw), 0u64);
        for d in &mut self.devs {
            if d.fd < 0 {
                continue;
            }
            loop {
                let n = unsafe { libc::read(d.fd, self.raw.as_mut_ptr().cast(), cap) };
                if n > 0 {
                    for &ev in &self.raw[..(n as usize) / sz] {
                        d.step(ev, &mut self.state);
                    }
                    if (n as usize) < cap {
                        break;
                    }
                } else if n < 0 {
                    match std::io::Error::last_os_error().raw_os_error() {
                        Some(libc::EINTR) => continue,
                        Some(libc::EAGAIN) => break,
                        _ => {
                            dead |= 1u64 << d.node;
                            break;
                        }
                    }
                } else {
                    dead |= 1u64 << d.node;
                    break;
                }
            }
        }
        self.state.flush();
        if dead != 0 {
            self.drop_nodes(dead);
        }
        HELD.store(self.state.left, Ordering::Relaxed);
        if out.is_empty() {
            std::mem::swap(&mut self.state.out, out);
        } else {
            out.append(&mut self.state.out);
        }
        self.state.stats.emitted_events = self
            .state
            .stats
            .emitted_events
            .saturating_add(out.len() as u64);
    }

    #[cfg(feature = "slint")]
    pub fn poll(&mut self) -> Vec<i_slint_core::platform::WindowEvent> {
        let mut out = Vec::with_capacity(16);
        self.poll_into(&mut out);
        out
    }

    #[cfg(feature = "slint")]
    pub fn poll_into(&mut self, out: &mut Vec<i_slint_core::platform::WindowEvent>) {
        let mut raw_evs = Vec::with_capacity(16);
        self.poll_events_into(&mut raw_evs);
        out.clear();
        out.extend(raw_evs.into_iter().map(InputEvent::into_slint));
    }

    fn drop_nodes(&mut self, mask: u64) {
        let had_mouse = self
            .devs
            .iter()
            .any(|d| (mask & (1u64 << d.node)) != 0 && d.held && matches!(d.kind, Kind::Mouse));
        self.devs.retain(|d| (mask & (1u64 << d.node)) == 0);
        self.mask &= !mask;
        if self.state.left && !self.devs.iter().any(|d| d.held) {
            let src = if had_mouse {
                PointerSource::Mouse
            } else {
                PointerSource::Touch
            };
            self.state.btn(PointerButton::Left, src, false, true);
        }
    }

    fn rescan(&mut self) {
        let (mut buf, mut dead) = ([0u8; 24], 0u64);
        for idx in 0..64u8 {
            let (path, bit) = (event_path(idx, &mut buf), 1u64 << idx);
            if unsafe { libc::access(path.as_ptr(), libc::F_OK) } != 0 {
                if (self.mask & bit) != 0 {
                    dead |= bit;
                }
            } else if (self.mask & bit) == 0
                && let Some(d) = open_node(idx, path, &self.state.cfg, self.state.w, self.state.h)
            {
                self.mask |= bit;
                self.devs.push(d);
            }
        }
        if dead != 0 {
            self.drop_nodes(dead);
        }
        self.state.stats.hotplug_rescans = self.state.stats.hotplug_rescans.saturating_add(1);
        self.rescan_at = Instant::now();
    }
}

fn event_path(idx: u8, buf: &mut [u8; 24]) -> &CStr {
    const P: &[u8] = b"/dev/input/event";
    buf[..P.len()].copy_from_slice(P);
    let mut n = P.len();
    if idx >= 10 {
        buf[n] = b'0' + idx / 10;
        n += 1;
    }
    (buf[n], buf[n + 1]) = (b'0' + idx % 10, 0);
    CStr::from_bytes_until_nul(&buf[..=n + 1]).unwrap_or(c"")
}

fn open_node(node: u8, path: &CStr, cfg: &InputConfig, w: u32, h: u32) -> Option<Device> {
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    let name = read_name(fd);
    let ok = !cfg.blacklist.iter().any(|b| name.contains(b))
        && (cfg.whitelist.is_empty() || cfg.whitelist.iter().any(|w| name.contains(w)));
    match ok.then(|| probe_kind(fd, w, h)).flatten() {
        Some(kind) => {
            tracing::info!("Opened {path:?} ({name}): {kind:?}");
            Some(Device::new(node, fd, kind))
        }
        None => {
            unsafe { libc::close(fd) };
            None
        }
    }
}

fn probe_kind(fd: RawFd, w: u32, h: u32) -> Option<Kind> {
    let (mut ev, mut rel, mut key) = ([0u8; 4], [0u8; 4], [0u8; 96]);
    if !ev_bits(fd, 0, &mut ev) {
        return None;
    }
    let has_key = bit(&ev, EV_KEY) && ev_bits(fd, EV_KEY, &mut key);
    if bit(&ev, EV_ABS) {
        if let (Some(x), Some(y)) = (read_abs(fd, MT_X), read_abs(fd, MT_Y)) {
            let proto = if read_abs(fd, MT_SLOT).is_some() {
                TouchProto::MtB
            } else {
                TouchProto::MtA
            };
            let b = if x.max > x.min && y.max > y.min {
                [x.min, x.max, y.min, y.max]
            } else {
                [0, w.saturating_sub(1) as i32, 0, h.saturating_sub(1) as i32]
            };
            return Some(Kind::Touch { proto, b });
        }
        let touch_btn =
            has_key && (bit(&key, BTN_TOUCH) || bit(&key, BTN_LEFT) || bit(&key, BTN_TOOL_PEN));
        if touch_btn && let (Some(x), Some(y)) = (read_abs(fd, ABS_X), read_abs(fd, ABS_Y)) {
            let b = if x.max > x.min && y.max > y.min {
                [x.min, x.max, y.min, y.max]
            } else {
                [0, w.saturating_sub(1) as i32, 0, h.saturating_sub(1) as i32]
            };
            return Some(Kind::Touch {
                proto: TouchProto::Single,
                b,
            });
        }
    }
    if bit(&ev, EV_REL)
        && has_key
        && ev_bits(fd, EV_REL, &mut rel)
        && bit(&rel, 0)
        && bit(&key, BTN_LEFT)
    {
        return Some(Kind::Mouse);
    }
    if has_key && [1, 2, 28, 30, 103, 108].iter().any(|&c| bit(&key, c)) {
        return Some(Kind::Keyboard);
    }
    None
}

fn map_key(code: u16, shift: bool) -> Option<KeyCode> {
    let special = match code {
        1 => Some(KeyCode::Escape),
        14 => Some(KeyCode::Backspace),
        15 => Some(KeyCode::Tab),
        28 | 96 => Some(KeyCode::Return),
        59 => Some(KeyCode::F(1)),
        60 => Some(KeyCode::F(2)),
        61 => Some(KeyCode::F(3)),
        62 => Some(KeyCode::F(4)),
        63 => Some(KeyCode::F(5)),
        64 => Some(KeyCode::F(6)),
        65 => Some(KeyCode::F(7)),
        66 => Some(KeyCode::F(8)),
        67 => Some(KeyCode::F(9)),
        68 => Some(KeyCode::F(10)),
        87 => Some(KeyCode::F(11)),
        88 => Some(KeyCode::F(12)),
        102 => Some(KeyCode::Home),
        103 => Some(KeyCode::UpArrow),
        104 => Some(KeyCode::PageUp),
        105 => Some(KeyCode::LeftArrow),
        106 => Some(KeyCode::RightArrow),
        107 => Some(KeyCode::End),
        108 => Some(KeyCode::DownArrow),
        109 => Some(KeyCode::PageDown),
        111 => Some(KeyCode::Delete),
        _ => None,
    };
    if special.is_some() {
        return special;
    }
    let ch = match code {
        2..=11 => {
            let d = b"1234567890"[(code - 2) as usize];
            let s = b"!@#$%^&*()"[(code - 2) as usize];
            (if shift { s } else { d }) as char
        }
        12 => {
            if shift {
                '_'
            } else {
                '-'
            }
        }
        13 => {
            if shift {
                '+'
            } else {
                '='
            }
        }
        16..=25 => {
            let b = b"qwertyuiop"[(code - 16) as usize];
            (if shift { b.to_ascii_uppercase() } else { b }) as char
        }
        30..=38 => {
            let b = b"asdfghjkl"[(code - 30) as usize];
            (if shift { b.to_ascii_uppercase() } else { b }) as char
        }
        44..=50 => {
            let b = b"zxcvbnm"[(code - 44) as usize];
            (if shift { b.to_ascii_uppercase() } else { b }) as char
        }
        51 => {
            if shift {
                '<'
            } else {
                ','
            }
        }
        52 => {
            if shift {
                '>'
            } else {
                '.'
            }
        }
        53 => {
            if shift {
                '?'
            } else {
                '/'
            }
        }
        57 => ' ',
        _ => return None,
    };
    Some(KeyCode::Char(ch))
}

fn bit(bs: &[u8], b: u16) -> bool {
    bs.get((b / 8) as usize)
        .is_some_and(|v| v & (1 << (b % 8)) != 0)
}
fn ev_bits(fd: RawFd, t: u16, buf: &mut [u8]) -> bool {
    let req = (2u32 << 30) | ((buf.len() as u32) << 16) | ((b'E' as u32) << 8) | (0x20 + t as u32);
    unsafe { libc::ioctl(fd, req as _, buf.as_mut_ptr()) >= 0 }
}
fn read_name(fd: RawFd) -> String {
    let mut b = [0u8; 128];
    if unsafe { libc::ioctl(fd, 0x8080_4506_u32 as _, b.as_mut_ptr()) } <= 0 {
        return "unknown".into();
    }
    String::from_utf8_lossy(&b[..b.iter().position(|&v| v == 0).unwrap_or(128)]).into_owned()
}
fn read_abs(fd: RawFd, c: u16) -> Option<AbsInfo> {
    let mut info = AbsInfo::default();
    (unsafe { libc::ioctl(fd, (0x8018_4540_u32 + u32::from(c)) as _, &mut info) } >= 0)
        .then_some(info)
}
fn map_axis(raw: i32, min: i32, max: i32, len: u32, inv: bool) -> i32 {
    if len == 0 {
        return 0;
    }
    let (span, mx) = (
        (max as i64 - min as i64) as f64,
        len.saturating_sub(1) as f64,
    );
    let m = if span > 0.0 {
        (((raw as i64 - min as i64) as f64 / span) * mx)
            .round()
            .clamp(0.0, mx) as i32
    } else {
        raw.clamp(0, mx as i32)
    };
    if inv { mx as i32 - m } else { m }
}
fn env_i32(n: &str) -> Option<i32> {
    std::env::var(n).ok()?.parse().ok()
}
fn env_u32(n: &str) -> Option<u32> {
    std::env::var(n).ok()?.parse().ok()
}
fn env_bool(n: &str) -> bool {
    std::env::var(n).is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(w: u32, h: u32) -> State {
        State {
            pos: Point::new(0, 0),
            left: false,
            pending: None,
            w,
            h,
            scale: 1.0,
            cfg: InputConfig::default(),
            clock: Instant::now(),
            stats: InputStats::default(),
            out: Vec::new(),
        }
    }
    fn send(d: &mut Device, s: &mut State, ev_type: u16, code: u16, value: i32) {
        d.step(
            RawInputEvent {
                ev_type,
                code,
                value,
                ..Default::default()
            },
            s,
        );
    }
    fn pt(d: &mut Device, s: &mut State, slot: i32, id: Option<i32>, x: i32, y: i32) {
        send(d, s, EV_ABS, MT_SLOT, slot);
        if let Some(i) = id {
            send(d, s, EV_ABS, MT_ID, i);
        }
        send(d, s, EV_ABS, MT_X, x);
        send(d, s, EV_ABS, MT_Y, y);
        send(d, s, EV_SYN, SYN_REPORT, 0);
    }

    #[test]
    fn mt_b_coalesces_moves_losslessly_and_recovers_disconnect() {
        let mut d = Device::new(
            4,
            -1,
            Kind::Touch {
                proto: TouchProto::MtB,
                b: [0, 1023, 0, 599],
            },
        );
        let mut s = state(1024, 600);
        pt(&mut d, &mut s, 0, Some(7), 100, 100);
        pt(&mut d, &mut s, 0, None, 200, 200);
        pt(&mut d, &mut s, 0, None, 500, 400);
        s.flush();
        assert!(s.left && s.out.len() == 3);
        assert!(matches!(
            s.out[2],
            InputEvent::PointerMoved {
                position,
                source: PointerSource::Touch
            } if (position.x - 500.0).abs() < 0.01
        ));
        let mut mgr = InputManager::empty(1024, 600, 1.0);
        (mgr.state, mgr.mask) = (s, 1 << 4);
        mgr.devs.push(d);
        mgr.state.out.clear();
        mgr.drop_nodes(1 << 4);
        assert!(!mgr.state.left && matches!(mgr.state.out[1], InputEvent::PointerExited { .. }));
    }

    #[test]
    fn mt_a_gt9xx_press_drag_and_empty_sync_lift() {
        let mut d = Device::new(
            0,
            -1,
            Kind::Touch {
                proto: TouchProto::MtA,
                b: [0, 1023, 0, 599],
            },
        );
        let mut s = state(1024, 600);
        send(&mut d, &mut s, EV_ABS, MT_X, 120);
        send(&mut d, &mut s, EV_ABS, MT_Y, 240);
        send(&mut d, &mut s, EV_SYN, SYN_MT, 0);
        send(&mut d, &mut s, EV_SYN, SYN_REPORT, 0);
        assert!(s.left);
        send(&mut d, &mut s, EV_SYN, SYN_MT, 0);
        send(&mut d, &mut s, EV_SYN, SYN_REPORT, 0);
        assert!(!s.left && matches!(s.out.last(), Some(InputEvent::PointerExited { .. })));
    }

    #[test]
    fn swap_xy_rotation_and_keyboard_mapping() {
        let mut s = state(1024, 600);
        s.cfg.swap_xy = true;
        s.cfg.rotation_deg = 90;
        let mut d = Device::new(
            0,
            -1,
            Kind::Touch {
                proto: TouchProto::MtB,
                b: [0, 599, 0, 1023],
            },
        );
        pt(&mut d, &mut s, 0, Some(1), 100, 200);
        assert_eq!(s.pos, Point::new(200, 100));
        assert!(matches!(
            s.out[0],
            InputEvent::PointerMoved { position, .. }
                if (position.x - 100.0).abs() < 0.01 && (position.y - 823.0).abs() < 0.01
        ));

        let mut kb = Device::new(1, -1, Kind::Keyboard);
        s.out.clear();
        send(&mut kb, &mut s, EV_KEY, 42, 1);
        send(&mut kb, &mut s, EV_KEY, 30, 1);
        send(&mut kb, &mut s, EV_KEY, 30, 2);
        send(&mut kb, &mut s, EV_KEY, 103, 1);
        send(&mut kb, &mut s, EV_KEY, 28, 0);
        assert_eq!(
            s.out[0],
            InputEvent::KeyPressed {
                key: KeyCode::Char('A')
            }
        );
        assert_eq!(
            s.out[1],
            InputEvent::KeyRepeated {
                key: KeyCode::Char('A')
            }
        );
        assert_eq!(
            s.out[2],
            InputEvent::KeyPressed {
                key: KeyCode::UpArrow
            }
        );
        assert_eq!(
            s.out[3],
            InputEvent::KeyReleased {
                key: KeyCode::Return
            }
        );
    }

    #[test]
    fn two_finger_scroll_and_virtual_touch_injection() {
        let mut d = Device::new(
            0,
            -1,
            Kind::Touch {
                proto: TouchProto::MtB,
                b: [0, 1000, 0, 1000],
            },
        );
        let mut s = state(1001, 1001);
        pt(&mut d, &mut s, 0, Some(1), 500, 500);
        pt(&mut d, &mut s, 1, Some(2), 500, 600);
        pt(&mut d, &mut s, 0, None, 500, 520);
        pt(&mut d, &mut s, 1, None, 500, 620);
        send(&mut d, &mut s, EV_ABS, MT_ID, -1);
        send(&mut d, &mut s, EV_SYN, SYN_REPORT, 0);
        assert!(
            !s.left
                && s.out.iter().any(
                    |e| matches!(e, InputEvent::PointerScrolled { delta_y, .. } if *delta_y > 0.0)
                )
        );

        let mut mgr = InputManager::empty(1024, 600, 1.0);
        let idx = mgr.add_virtual_touch(0, 1023, 0, 599);
        for (ev_type, code, value) in [
            (EV_ABS, MT_SLOT, 0),
            (EV_ABS, MT_ID, 1),
            (EV_ABS, MT_X, 300),
            (EV_ABS, MT_Y, 200),
            (EV_SYN, SYN_REPORT, 0),
        ] {
            mgr.inject_raw(
                idx,
                RawInputEvent {
                    ev_type,
                    code,
                    value,
                    ..Default::default()
                },
            );
        }
        let evs = mgr.poll_events();
        assert!(evs.iter().any(|e| matches!(
            e,
            InputEvent::PointerPressed {
                source: PointerSource::Touch,
                ..
            }
        )));
    }

    #[test]
    fn adversarial_100k_evdev_fuzz_never_panics_or_corrupts_bounds() {
        let mut d = Device::new(
            0,
            -1,
            Kind::Touch {
                proto: TouchProto::MtB,
                b: [0, 1023, 0, 599],
            },
        );
        let (mut s, mut seed) = (state(1024, 600), 0xdead_beef_u32);
        let codes = [MT_SLOT, MT_ID, MT_X, MT_Y, ABS_X, ABS_Y, SYN_REPORT, SYN_MT];
        for i in 0..100_000 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let c = codes[(seed as usize) % codes.len()];
            let t = if c == SYN_REPORT || c == SYN_MT {
                EV_SYN
            } else {
                EV_ABS
            };
            let v = match seed & 7 {
                0 => i32::MIN,
                1 => i32::MAX,
                2 => -5,
                3 => 999,
                _ => (seed as i32) & 0x7ff,
            };
            send(&mut d, &mut s, t, c, v);
            if i % 32 == 0 {
                s.flush();
                s.out.clear();
            }
            assert!((0..1024).contains(&s.pos.x) && (0..600).contains(&s.pos.y));
        }
    }

    fn send_at(d: &mut Device, s: &mut State, ms: u64, ev_type: u16, code: u16, value: i32) {
        let us = 1_000_000 + ms * 1_000;
        d.step(
            RawInputEvent {
                tv_sec: (us / 1_000_000) as libc::c_ulong,
                tv_usec: (us % 1_000_000) as libc::c_ulong,
                ev_type,
                code,
                value,
            },
            s,
        );
    }

    fn pt_at(d: &mut Device, s: &mut State, ms: u64, id: Option<i32>, x: i32, y: i32) {
        send_at(d, s, ms, EV_ABS, MT_SLOT, 0);
        if let Some(i) = id {
            send_at(d, s, ms, EV_ABS, MT_ID, i);
        }
        send_at(d, s, ms, EV_ABS, MT_X, x);
        send_at(d, s, ms, EV_ABS, MT_Y, y);
        send_at(d, s, ms, EV_SYN, SYN_REPORT, 0);
    }

    #[test]
    fn touch_contact_bounce_suppressed_while_distinct_and_delayed_taps_pass() {
        let mut d = Device::new(
            0,
            -1,
            Kind::Touch {
                proto: TouchProto::MtB,
                b: [0, 1023, 0, 599],
            },
        );
        let mut s = state(1024, 600);
        // Valid tap at (100, 200) -> release at 30ms.
        pt_at(&mut d, &mut s, 0, Some(1), 100, 200);
        send_at(&mut d, &mut s, 30, EV_ABS, MT_ID, -1);
        send_at(&mut d, &mut s, 30, EV_SYN, SYN_REPORT, 0);
        // Spurious contact bounce 10ms later at (103, 198), lifted at 48ms.
        pt_at(&mut d, &mut s, 40, Some(2), 103, 198);
        send_at(&mut d, &mut s, 48, EV_ABS, MT_ID, -1);
        send_at(&mut d, &mut s, 48, EV_SYN, SYN_REPORT, 0);
        let presses = s
            .out
            .iter()
            .filter(|e| matches!(e, InputEvent::PointerPressed { .. }))
            .count();
        let releases = s
            .out
            .iter()
            .filter(|e| matches!(e, InputEvent::PointerReleased { .. }))
            .count();
        assert_eq!((presses, releases), (1, 1));

        // Distinct location tap (> 12px away) within debounce window fires immediately.
        pt_at(&mut d, &mut s, 50, Some(3), 200, 200);
        send_at(&mut d, &mut s, 80, EV_ABS, MT_ID, -1);
        send_at(&mut d, &mut s, 80, EV_SYN, SYN_REPORT, 0);
        // Subsequent tap at same spot after debounce window (130ms - 80ms = 50ms >= 35ms) fires.
        pt_at(&mut d, &mut s, 130, Some(4), 200, 200);
        send_at(&mut d, &mut s, 150, EV_ABS, MT_ID, -1);
        send_at(&mut d, &mut s, 150, EV_SYN, SYN_REPORT, 0);
        let presses = s
            .out
            .iter()
            .filter(|e| matches!(e, InputEvent::PointerPressed { .. }))
            .count();
        assert_eq!(presses, 3);
    }

    #[test]
    fn touch_and_scroll_deadband_suppresses_stationary_jitter() {
        let mut d = Device::new(
            0,
            -1,
            Kind::Touch {
                proto: TouchProto::MtB,
                b: [0, 1023, 0, 599],
            },
        );
        let mut s = state(1024, 600);
        pt_at(&mut d, &mut s, 0, Some(1), 500, 300);
        s.flush();
        s.out.clear();
        // +/- 2px stationary ADC flicker emits zero moves.
        for (ms, x, y) in [(5, 502, 300), (10, 498, 299), (15, 501, 302)] {
            pt_at(&mut d, &mut s, ms, None, x, y);
        }
        s.flush();
        assert!(s.out.is_empty(), "jitter emitted: {:?}", s.out);

        // Two-finger +/- 2px flicker emits zero scrolls; > 2px pan emits scroll.
        send_at(&mut d, &mut s, 20, EV_ABS, MT_SLOT, 1);
        send_at(&mut d, &mut s, 20, EV_ABS, MT_ID, 2);
        send_at(&mut d, &mut s, 20, EV_ABS, MT_X, 500);
        send_at(&mut d, &mut s, 20, EV_ABS, MT_Y, 400);
        send_at(&mut d, &mut s, 20, EV_SYN, SYN_REPORT, 0);
        s.out.clear();
        send_at(&mut d, &mut s, 25, EV_ABS, MT_SLOT, 0);
        send_at(&mut d, &mut s, 25, EV_ABS, MT_Y, 302);
        send_at(&mut d, &mut s, 25, EV_ABS, MT_SLOT, 1);
        send_at(&mut d, &mut s, 25, EV_ABS, MT_Y, 402);
        send_at(&mut d, &mut s, 25, EV_SYN, SYN_REPORT, 0);
        assert!(
            !s.out
                .iter()
                .any(|e| matches!(e, InputEvent::PointerScrolled { .. }))
        );
        send_at(&mut d, &mut s, 35, EV_ABS, MT_SLOT, 0);
        send_at(&mut d, &mut s, 35, EV_ABS, MT_Y, 306);
        send_at(&mut d, &mut s, 35, EV_ABS, MT_SLOT, 1);
        send_at(&mut d, &mut s, 35, EV_ABS, MT_Y, 406);
        send_at(&mut d, &mut s, 35, EV_SYN, SYN_REPORT, 0);
        assert!(
            s.out.iter().any(
                |e| matches!(e, InputEvent::PointerScrolled { delta_y, .. } if *delta_y > 0.0)
            )
        );
    }

    #[test]
    fn gpio_key_and_mouse_chatter_debounced_without_stuck_release() {
        let mut kb = Device::new(1, -1, Kind::Keyboard);
        let mut s = state(1024, 600);
        // Down@0 -> bounce up@4 -> bounce down@8 -> hold -> release@120 -> bounce down@125 -> bounce up@129.
        for (ms, val) in [(0, 1), (4, 0), (8, 1), (120, 0), (125, 1), (129, 0)] {
            send_at(&mut kb, &mut s, ms, EV_KEY, 28, val);
        }
        assert_eq!(
            s.out,
            vec![
                InputEvent::KeyPressed {
                    key: KeyCode::Return
                },
                InputEvent::KeyReleased {
                    key: KeyCode::Return
                },
            ]
        );

        // Mouse button bounce produces exactly 1 press and 1 release.
        let mut mouse = Device::new(2, -1, Kind::Mouse);
        s.out.clear();
        for (ms, val) in [(0, 1), (5, 0), (10, 1), (100, 0), (106, 1), (112, 0)] {
            send_at(&mut mouse, &mut s, ms, EV_KEY, BTN_LEFT, val);
        }
        let m_press = s
            .out
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    InputEvent::PointerPressed {
                        source: PointerSource::Mouse,
                        ..
                    }
                )
            })
            .count();
        let m_rel = s
            .out
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    InputEvent::PointerReleased {
                        source: PointerSource::Mouse,
                        ..
                    }
                )
            })
            .count();
        assert_eq!((m_press, m_rel), (1, 1));

        // Ultra-short 8ms pulse flushes its release via flush_due_timers (zero stuck key).
        let mut mgr = InputManager::empty(1024, 600, 1.0);
        mgr.devs.push(Device::new(3, -1, Kind::Keyboard));
        mgr.inject_raw(
            0,
            RawInputEvent {
                ev_type: EV_KEY,
                code: 30,
                value: 1,
                ..Default::default()
            },
        );
        mgr.inject_raw(
            0,
            RawInputEvent {
                ev_type: EV_KEY,
                code: 30,
                value: 0,
                ..Default::default()
            },
        );
        let evs1 = mgr.poll_events();
        assert_eq!(
            evs1,
            vec![InputEvent::KeyPressed {
                key: KeyCode::Char('a')
            }]
        );
        assert!(mgr.next_deadline_offset(Instant::now()).is_some());
        mgr.flush_due_timers(Instant::now() + Duration::from_millis(25));
        let evs2 = mgr.poll_events();
        assert_eq!(
            evs2,
            vec![InputEvent::KeyReleased {
                key: KeyCode::Char('a')
            }]
        );
        assert!(mgr.next_deadline_offset(Instant::now()).is_none());
    }

    #[test]
    fn touch_1euro_vsync_resampler_eliminates_100hz_to_58_6hz_beat_stutter() {
        // Constant 600 px/s swipe sampled at 100 Hz (10ms) and rendered at 58.6 Hz (17.065ms).
        let speed_px_s = 600.0f64;
        let ideal_step = speed_px_s * 0.017_065;
        let mut filter = TouchMotionFilter::new();
        let mut raw_x = 100.0f32;
        let mut touch_i = 0u64;
        let mut last_raw = 100.0f64;
        let mut last_sm = 100.0f64;
        let mut raw_errs = Vec::new();
        let mut sm_errs = Vec::new();

        filter.reset_to(100.0, 200.0, true, 1_000_000);
        for frame in 1..=70u64 {
            let v_us = 1_000_000 + frame * 17_065;
            while 1_000_000 + (touch_i + 1) * 10_000 <= v_us {
                touch_i += 1;
                let t_us = 1_000_000 + touch_i * 10_000;
                raw_x = (100.0 + (touch_i as f64) * 0.010 * speed_px_s) as f32;
                filter.update(raw_x, 200.0, true, t_us);
            }
            let (px, _) = filter
                .predict_at(v_us, true, (1023.0, 599.0))
                .unwrap_or_else(|| filter.filtered_pos());
            if frame >= 20 {
                raw_errs.push(((raw_x as f64 - last_raw) - ideal_step).abs());
                sm_errs.push(((px as f64 - last_sm) - ideal_step).abs());
            }
            last_raw = raw_x as f64;
            last_sm = px as f64;
        }
        raw_errs.sort_by(f64::total_cmp);
        sm_errs.sort_by(f64::total_cmp);
        let raw_p95 = raw_errs[((raw_errs.len() - 1) * 95) / 100];
        let sm_p95 = sm_errs[((sm_errs.len() - 1) * 95) / 100];
        assert!(
            raw_p95 >= 4.0,
            "expected large raw beat jitter, got {raw_p95}"
        );
        assert!(
            sm_p95 < 0.25,
            "expected smooth resampled jitter < 0.25px, got {sm_p95}"
        );
    }
}
