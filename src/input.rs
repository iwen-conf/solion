//! Zero-C-dependency Linux `evdev` touch and mouse driver feeding Slint `WindowEvent`s.
//!
//! Uses `libc::c_ulong` timestamps in [`RawInputEvent`] so Linux 5.4 32-bit ARM kernels
//! (16-byte `input_event`) work correctly even on `musl 1.2` where `time_t` is 64-bit.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use i_slint_core::api::PhysicalPosition;
use i_slint_core::platform::{PointerEventButton, WindowEvent};

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const EV_ABS: u16 = 0x03;

const SYN_REPORT: u16 = 0x00;
const SYN_MT_REPORT: u16 = 0x02;

const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;
const REL_HWHEEL: u16 = 0x06;
const REL_WHEEL: u16 = 0x08;

const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
const BTN_TOUCH: u16 = 0x14a;

const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_MT_SLOT: u16 = 0x2f;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_TRACKING_ID: u16 = 0x39;

const MAX_SLOTS: usize = 10;
const MAX_EVENT_NODES: usize = 32;
const RESCAN_INTERVAL: Duration = Duration::from_secs(3);
const MOVE_THROTTLE: Duration = Duration::from_millis(8);
const JITTER_THRESHOLD: i32 = 2;
const SCROLL_SCALE: f32 = 2.0;

static POINTER_HELD: AtomicBool = AtomicBool::new(false);

/// Returns `true` while a finger or primary mouse button is currently held down.
pub fn pointer_held() -> bool {
    POINTER_HELD.load(Ordering::Relaxed)
}

/// Raw Linux `struct input_event` matching kernel `c_ulong` timestamp width.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RawInputEvent {
    /// Kernel timestamp seconds (`u32` on 32-bit ARM Linux 5.4, `u64` on 64-bit Linux).
    pub tv_sec: libc::c_ulong,
    /// Kernel timestamp microseconds.
    pub tv_usec: libc::c_ulong,
    /// Event category (`EV_SYN`, `EV_KEY`, `EV_REL`, `EV_ABS`).
    pub ev_type: u16,
    /// Event code within `ev_type`.
    pub code: u16,
    /// Signed event value.
    pub value: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct AbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

/// Manual calibration range overriding kernel `EVIOCGABS` min/max values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TouchCalibration {
    /// Minimum raw X value.
    pub min_x: i32,
    /// Maximum raw X value.
    pub max_x: i32,
    /// Minimum raw Y value.
    pub min_y: i32,
    /// Maximum raw Y value.
    pub max_y: i32,
}

/// Input discovery and gesture configuration.
#[derive(Clone, Debug)]
pub struct InputConfig {
    /// Automatically scan `/dev/input/event0..31` for touchscreens and mice.
    pub autodiscovery: bool,
    /// When non-empty, only devices whose name contains an entry are opened.
    pub whitelist: Vec<String>,
    /// Devices whose name contains an entry are ignored.
    pub blacklist: Vec<String>,
    /// Optional explicit touchscreen axis calibration.
    pub touch_calibration: Option<TouchCalibration>,
    /// Flip horizontal touch coordinates.
    pub invert_x: bool,
    /// Flip vertical touch coordinates.
    pub invert_y: bool,
    /// Convert two-finger drag gestures into `WindowEvent::PointerScrolled`.
    pub two_finger_scroll: bool,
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
            two_finger_scroll: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct SlotState {
    active: bool,
    x: i32,
    y: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum GestureMode {
    None,
    Pointer,
    Scroll,
    WaitRelease,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DeviceKind {
    Touchscreen {
        is_protocol_b: bool,
        min_x: i32,
        max_x: i32,
        min_y: i32,
        max_y: i32,
    },
    Mouse,
}

struct DeviceParser {
    kind: DeviceKind,
    slots: [SlotState; MAX_SLOTS],
    current_slot: usize,
    gesture_mode: GestureMode,
    last_centroid: Option<PhysicalPosition>,
    last_reported_pos: Option<PhysicalPosition>,
    mouse_dx: i32,
    mouse_dy: i32,
    mouse_move_pending: bool,
    wheel_dx: i32,
    wheel_dy: i32,
}

impl DeviceParser {
    fn new(kind: DeviceKind) -> Self {
        Self {
            kind,
            slots: [SlotState::default(); MAX_SLOTS],
            current_slot: 0,
            gesture_mode: GestureMode::None,
            last_centroid: None,
            last_reported_pos: None,
            mouse_dx: 0,
            mouse_dy: 0,
            mouse_move_pending: false,
            wheel_dx: 0,
            wheel_dy: 0,
        }
    }

    fn process_events(
        &mut self,
        events: &[RawInputEvent],
        global: &mut GlobalInputState,
        out: &mut Vec<WindowEvent>,
        now: Instant,
    ) {
        for ev in events {
            match self.kind {
                DeviceKind::Touchscreen {
                    is_protocol_b,
                    min_x,
                    max_x,
                    min_y,
                    max_y,
                } => match ev.ev_type {
                    EV_ABS => self.process_abs(ev.code, ev.value, is_protocol_b),
                    EV_KEY if ev.code == BTN_TOUCH && !is_protocol_b => {
                        self.slots[0].active = ev.value != 0;
                    }
                    EV_SYN if ev.code == SYN_MT_REPORT && !is_protocol_b => {
                        if self.current_slot + 1 < MAX_SLOTS {
                            self.current_slot += 1;
                        }
                    }
                    EV_SYN if ev.code == SYN_REPORT => {
                        if !is_protocol_b {
                            self.finish_protocol_a();
                        }
                        self.flush_touch_frame(min_x, max_x, min_y, max_y, global, out, now);
                    }
                    _ => {}
                },
                DeviceKind::Mouse => match ev.ev_type {
                    EV_REL => match ev.code {
                        REL_X => {
                            self.mouse_dx = self.mouse_dx.saturating_add(ev.value);
                            self.mouse_move_pending = true;
                        }
                        REL_Y => {
                            self.mouse_dy = self.mouse_dy.saturating_add(ev.value);
                            self.mouse_move_pending = true;
                        }
                        REL_WHEEL => self.wheel_dy = self.wheel_dy.saturating_add(ev.value),
                        REL_HWHEEL => self.wheel_dx = self.wheel_dx.saturating_add(ev.value),
                        _ => {}
                    },
                    EV_KEY => {
                        if let Some(button) = map_mouse_button(ev.code) {
                            let pressed = ev.value != 0;
                            if button == PointerEventButton::Left {
                                global.left_pressed = pressed;
                            }
                            let position = global.pointer_pos.to_logical(global.scale_factor);
                            if pressed {
                                out.push(WindowEvent::PointerPressed { position, button });
                            } else {
                                out.push(WindowEvent::PointerReleased { position, button });
                            }
                        }
                    }
                    EV_SYN if ev.code == SYN_REPORT => {
                        if self.mouse_move_pending {
                            let max_x = global.screen_width.saturating_sub(1) as i32;
                            let max_y = global.screen_height.saturating_sub(1) as i32;
                            global.pointer_pos.x = global
                                .pointer_pos
                                .x
                                .saturating_add(self.mouse_dx)
                                .clamp(0, max_x);
                            global.pointer_pos.y = global
                                .pointer_pos
                                .y
                                .saturating_add(self.mouse_dy)
                                .clamp(0, max_y);
                            self.mouse_dx = 0;
                            self.mouse_dy = 0;
                            self.mouse_move_pending = false;
                            if global.should_emit_move(now) {
                                out.push(WindowEvent::PointerMoved {
                                    position: global.pointer_pos.to_logical(global.scale_factor),
                                });
                            }
                        }
                        if self.wheel_dx != 0 || self.wheel_dy != 0 {
                            out.push(WindowEvent::PointerScrolled {
                                position: global.pointer_pos.to_logical(global.scale_factor),
                                delta_x: self.wheel_dx as f32 * 20.0,
                                delta_y: self.wheel_dy as f32 * 20.0,
                            });
                            self.wheel_dx = 0;
                            self.wheel_dy = 0;
                        }
                    }
                    _ => {}
                },
            }
        }
    }

    fn process_abs(&mut self, code: u16, value: i32, is_protocol_b: bool) {
        match code {
            ABS_MT_SLOT => {
                if (value as usize) < MAX_SLOTS {
                    self.current_slot = value as usize;
                }
            }
            ABS_MT_TRACKING_ID => {
                if self.current_slot < MAX_SLOTS {
                    self.slots[self.current_slot].active = value >= 0;
                }
            }
            ABS_MT_POSITION_X => {
                if self.current_slot < MAX_SLOTS {
                    self.slots[self.current_slot].x = value;
                    if !is_protocol_b {
                        self.slots[self.current_slot].active = true;
                    }
                }
            }
            ABS_MT_POSITION_Y => {
                if self.current_slot < MAX_SLOTS {
                    self.slots[self.current_slot].y = value;
                    if !is_protocol_b {
                        self.slots[self.current_slot].active = true;
                    }
                }
            }
            ABS_X => {
                self.slots[0].x = value;
                if !is_protocol_b {
                    self.slots[0].active = true;
                }
            }
            ABS_Y => {
                self.slots[0].y = value;
                if !is_protocol_b {
                    self.slots[0].active = true;
                }
            }
            _ => {}
        }
    }

    fn finish_protocol_a(&mut self) {
        let start = if self.current_slot == 0 && self.slots[0].active {
            1
        } else {
            self.current_slot
        };
        for slot in &mut self.slots[start..] {
            slot.active = false;
        }
        self.current_slot = 0;
    }

    #[allow(clippy::too_many_arguments)]
    fn flush_touch_frame(
        &mut self,
        min_x: i32,
        max_x: i32,
        min_y: i32,
        max_y: i32,
        global: &mut GlobalInputState,
        out: &mut Vec<WindowEvent>,
        now: Instant,
    ) {
        let mut active_count = 0usize;
        let mut sum_x = 0i64;
        let mut sum_y = 0i64;
        for slot in &self.slots {
            if slot.active {
                active_count += 1;
                sum_x += i64::from(slot.x);
                sum_y += i64::from(slot.y);
            }
        }

        if active_count == 0 {
            if global.left_pressed {
                global.left_pressed = false;
                let position = global.pointer_pos.to_logical(global.scale_factor);
                out.push(WindowEvent::PointerReleased {
                    position,
                    button: PointerEventButton::Left,
                });
                out.push(WindowEvent::PointerExited);
            }
            self.gesture_mode = GestureMode::None;
            self.last_centroid = None;
            self.last_reported_pos = None;
            return;
        }

        let raw_x = (sum_x / active_count as i64) as i32;
        let raw_y = (sum_y / active_count as i64) as i32;
        let cal = global.calibration.unwrap_or(TouchCalibration {
            min_x,
            max_x,
            min_y,
            max_y,
        });
        let cx = map_axis(
            raw_x,
            cal.min_x,
            cal.max_x,
            global.screen_width,
            global.invert_x,
        );
        let cy = map_axis(
            raw_y,
            cal.min_y,
            cal.max_y,
            global.screen_height,
            global.invert_y,
        );
        let centroid = PhysicalPosition::new(cx, cy);

        if active_count >= 2 && global.two_finger_scroll {
            if global.left_pressed {
                global.left_pressed = false;
                out.push(WindowEvent::PointerReleased {
                    position: global.pointer_pos.to_logical(global.scale_factor),
                    button: PointerEventButton::Left,
                });
            }
            let entering = self.gesture_mode != GestureMode::Scroll;
            self.gesture_mode = GestureMode::Scroll;
            global.pointer_pos = centroid;
            if !entering && let Some(last) = self.last_centroid {
                let dx = (centroid.x - last.x) as f32;
                let dy = (centroid.y - last.y) as f32;
                if dx.abs() > 0.5 || dy.abs() > 0.5 {
                    out.push(WindowEvent::PointerScrolled {
                        position: global.pointer_pos.to_logical(global.scale_factor),
                        delta_x: dx * SCROLL_SCALE,
                        delta_y: dy * SCROLL_SCALE,
                    });
                }
            }
            self.last_centroid = Some(centroid);
            return;
        }

        if self.gesture_mode == GestureMode::Scroll {
            self.gesture_mode = GestureMode::WaitRelease;
        }
        if self.gesture_mode == GestureMode::WaitRelease {
            return;
        }

        self.gesture_mode = GestureMode::Pointer;
        let moved = match self.last_reported_pos {
            Some(last) => {
                (centroid.x - last.x).abs() > JITTER_THRESHOLD
                    || (centroid.y - last.y).abs() > JITTER_THRESHOLD
            }
            None => true,
        };
        let is_press_frame = !global.left_pressed;
        if moved || is_press_frame {
            global.pointer_pos = centroid;
            self.last_reported_pos = Some(centroid);
            if is_press_frame || global.should_emit_move(now) {
                out.push(WindowEvent::PointerMoved {
                    position: global.pointer_pos.to_logical(global.scale_factor),
                });
            }
        }
        if is_press_frame {
            global.left_pressed = true;
            out.push(WindowEvent::PointerPressed {
                position: global.pointer_pos.to_logical(global.scale_factor),
                button: PointerEventButton::Left,
            });
        }
    }
}

struct GlobalInputState {
    pointer_pos: PhysicalPosition,
    left_pressed: bool,
    screen_width: u32,
    screen_height: u32,
    scale_factor: f32,
    calibration: Option<TouchCalibration>,
    invert_x: bool,
    invert_y: bool,
    two_finger_scroll: bool,
    last_move_emit: Option<Instant>,
}

impl GlobalInputState {
    fn should_emit_move(&mut self, now: Instant) -> bool {
        match self.last_move_emit {
            Some(prev) if now.duration_since(prev) < MOVE_THROTTLE => false,
            _ => {
                self.last_move_emit = Some(now);
                true
            }
        }
    }
}

struct ManagedDevice {
    path: PathBuf,
    file: File,
    parser: DeviceParser,
}

/// Pure-`libc` non-blocking `/dev/input/event*` manager.
pub struct InputManager {
    devices: Vec<ManagedDevice>,
    config: InputConfig,
    state: GlobalInputState,
    last_rescan: Instant,
    raw_buf: Vec<u8>,
}

impl InputManager {
    /// Creates an input manager for a `screen_width × screen_height` display.
    pub fn new(
        screen_width: u32,
        screen_height: u32,
        scale_factor: f32,
        config: InputConfig,
    ) -> Self {
        let env_cal = match (
            parse_env_i32("SLINT_TOUCH_MIN_X"),
            parse_env_i32("SLINT_TOUCH_MAX_X"),
            parse_env_i32("SLINT_TOUCH_MIN_Y"),
            parse_env_i32("SLINT_TOUCH_MAX_Y"),
        ) {
            (Some(min_x), Some(max_x), Some(min_y), Some(max_y))
                if max_x > min_x && max_y > min_y =>
            {
                Some(TouchCalibration {
                    min_x,
                    max_x,
                    min_y,
                    max_y,
                })
            }
            _ => None,
        };
        let invert_x = config.invert_x || parse_env_bool("SLINT_INPUT_INVERT_X");
        let invert_y = config.invert_y || parse_env_bool("SLINT_INPUT_INVERT_Y");

        let mut manager = Self {
            devices: Vec::new(),
            state: GlobalInputState {
                pointer_pos: PhysicalPosition::new(
                    (screen_width / 2) as i32,
                    (screen_height / 2) as i32,
                ),
                left_pressed: false,
                screen_width,
                screen_height,
                scale_factor,
                calibration: env_cal.or(config.touch_calibration),
                invert_x,
                invert_y,
                two_finger_scroll: config.two_finger_scroll,
                last_move_emit: None,
            },
            config,
            last_rescan: Instant::now(),
            raw_buf: vec![0u8; std::mem::size_of::<RawInputEvent>() * 64],
        };

        if manager.config.autodiscovery {
            manager.rescan_devices();
        }
        manager
    }

    /// Creates an empty manager that opens no devices (used by headless mode).
    pub fn empty(screen_width: u32, screen_height: u32, scale_factor: f32) -> Self {
        Self::new(
            screen_width,
            screen_height,
            scale_factor,
            InputConfig {
                autodiscovery: false,
                ..InputConfig::default()
            },
        )
    }

    /// Raw file descriptors of currently open input devices for `libc::poll`.
    pub fn poll_fds(&self) -> Vec<RawFd> {
        self.devices.iter().map(|d| d.file.as_raw_fd()).collect()
    }

    /// Latest pointer coordinate in physical pixels.
    pub fn pointer_position(&self) -> PhysicalPosition {
        self.state.pointer_pos
    }

    /// Returns `true` when at least one relative mouse device is connected.
    pub fn has_pointer_device(&self) -> bool {
        self.devices
            .iter()
            .any(|d| matches!(d.parser.kind, DeviceKind::Mouse))
    }

    /// Reads all queued input events without blocking and converts them to Slint events.
    pub fn poll(&mut self) -> Vec<WindowEvent> {
        if self.config.autodiscovery && self.last_rescan.elapsed() >= RESCAN_INTERVAL {
            self.rescan_devices();
        }

        let now = Instant::now();
        let ev_size = std::mem::size_of::<RawInputEvent>();
        let mut out = Vec::new();
        let mut remove_indices = Vec::new();

        for (idx, dev) in self.devices.iter_mut().enumerate() {
            let mut batch = Vec::new();
            loop {
                match dev.file.read(&mut self.raw_buf) {
                    Ok(n) if n >= ev_size => {
                        let count = n / ev_size;
                        for i in 0..count {
                            // SAFETY: `i * ev_size + ev_size <= n <= raw_buf.len()`.
                            let ev = unsafe {
                                std::ptr::read_unaligned(
                                    self.raw_buf
                                        .as_ptr()
                                        .add(i * ev_size)
                                        .cast::<RawInputEvent>(),
                                )
                            };
                            batch.push(ev);
                        }
                    }
                    Ok(_) => break,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(err) => {
                        tracing::warn!("Input device read failed {:?}: {}", dev.path, err);
                        remove_indices.push(idx);
                        break;
                    }
                }
            }
            if !batch.is_empty() {
                dev.parser
                    .process_events(&batch, &mut self.state, &mut out, now);
            }
        }

        for idx in remove_indices.into_iter().rev() {
            self.devices.remove(idx);
        }

        POINTER_HELD.store(self.state.left_pressed, Ordering::Relaxed);
        out
    }

    fn rescan_devices(&mut self) {
        let mut present = HashSet::new();
        for idx in 0..MAX_EVENT_NODES {
            let path = PathBuf::from(format!("/dev/input/event{idx}"));
            if path.exists() {
                present.insert(path);
            }
        }
        self.devices.retain(|d| present.contains(&d.path));

        for path in present {
            if self.devices.iter().any(|d| d.path == path) {
                continue;
            }
            if let Some(dev) = try_open_device(&path, &self.config) {
                self.devices.push(dev);
            }
        }
        self.last_rescan = Instant::now();
    }
}

fn try_open_device(path: &PathBuf, config: &InputConfig) -> Option<ManagedDevice> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let fd = file.as_raw_fd();
    let name = read_device_name(fd);

    if config.blacklist.iter().any(|b| name.contains(b)) {
        return None;
    }
    if !config.whitelist.is_empty() && !config.whitelist.iter().any(|w| name.contains(w)) {
        return None;
    }

    let kind = probe_device_kind(fd)?;
    tracing::info!("Opened input device {:?} ({}): {:?}", path, name, kind);
    Some(ManagedDevice {
        path: path.clone(),
        file,
        parser: DeviceParser::new(kind),
    })
}

fn probe_device_kind(fd: RawFd) -> Option<DeviceKind> {
    let mut ev_bits = [0u8; 4];
    if !read_ev_bits(fd, 0, &mut ev_bits) {
        return None;
    }

    // Check touchscreen first (MT Protocol B/A or single-touch ABS_X/ABS_Y).
    if bit_is_set(&ev_bits, EV_ABS) {
        if let (Some(mx), Some(my)) = (
            read_abs_info(fd, ABS_MT_POSITION_X),
            read_abs_info(fd, ABS_MT_POSITION_Y),
        ) && mx.maximum > mx.minimum
            && my.maximum > my.minimum
        {
            let is_protocol_b = read_abs_info(fd, ABS_MT_SLOT).is_some();
            return Some(DeviceKind::Touchscreen {
                is_protocol_b,
                min_x: mx.minimum,
                max_x: mx.maximum,
                min_y: my.minimum,
                max_y: my.maximum,
            });
        }
        if let (Some(ax), Some(ay)) = (read_abs_info(fd, ABS_X), read_abs_info(fd, ABS_Y))
            && ax.maximum > ax.minimum
            && ay.maximum > ay.minimum
        {
            return Some(DeviceKind::Touchscreen {
                is_protocol_b: false,
                min_x: ax.minimum,
                max_x: ax.maximum,
                min_y: ay.minimum,
                max_y: ay.maximum,
            });
        }
    }

    // Check relative mouse (REL_X + BTN_LEFT).
    if bit_is_set(&ev_bits, EV_REL) && bit_is_set(&ev_bits, EV_KEY) {
        let mut rel_bits = [0u8; 4];
        let mut key_bits = [0u8; 96];
        if read_ev_bits(fd, EV_REL, &mut rel_bits)
            && read_ev_bits(fd, EV_KEY, &mut key_bits)
            && bit_is_set(&rel_bits, REL_X)
            && bit_is_set(&key_bits, BTN_LEFT)
        {
            return Some(DeviceKind::Mouse);
        }
    }

    None
}

fn bit_is_set(bytes: &[u8], bit: u16) -> bool {
    let idx = (bit / 8) as usize;
    let mask = 1u8 << (bit % 8);
    bytes.get(idx).is_some_and(|b| (b & mask) != 0)
}

fn read_ev_bits(fd: RawFd, ev_type: u16, buf: &mut [u8]) -> bool {
    // _IOC(_IOC_READ, 'E', 0x20 + ev_type, buf.len())
    let req: libc::c_ulong = (2u64 << 30) as libc::c_ulong
        | ((buf.len() as u64) << 16) as libc::c_ulong
        | ((b'E' as u64) << 8) as libc::c_ulong
        | (0x20 + ev_type as u64) as libc::c_ulong;
    // SAFETY: `fd` is an open evdev descriptor and `buf` is valid for `buf.len()` bytes.
    unsafe { libc::ioctl(fd, req as _, buf.as_mut_ptr()) >= 0 }
}

fn read_device_name(fd: RawFd) -> String {
    // EVIOCGNAME(128) = _IOC(_IOC_READ, 'E', 0x06, 128)
    const EVIOCGNAME_128: libc::c_ulong = 0x8080_4506;
    let mut buf = [0u8; 128];
    // SAFETY: `fd` is an open evdev descriptor and `buf` holds 128 bytes.
    let rc = unsafe { libc::ioctl(fd, EVIOCGNAME_128 as _, buf.as_mut_ptr()) };
    if rc <= 0 {
        return "unknown".to_string();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

fn read_abs_info(fd: RawFd, code: u16) -> Option<AbsInfo> {
    // EVIOCGABS(code) = _IOR('E', 0x40 + code, struct input_absinfo (24 bytes))
    let req: libc::c_ulong = 0x8018_4540 + u64::from(code) as libc::c_ulong;
    let mut info = AbsInfo::default();
    // SAFETY: `fd` is an open evdev descriptor and `info` matches `struct input_absinfo`.
    let rc = unsafe { libc::ioctl(fd, req as _, &mut info) };
    (rc >= 0).then_some(info)
}

fn map_mouse_button(code: u16) -> Option<PointerEventButton> {
    match code {
        BTN_LEFT => Some(PointerEventButton::Left),
        BTN_RIGHT => Some(PointerEventButton::Right),
        BTN_MIDDLE => Some(PointerEventButton::Middle),
        _ => None,
    }
}

fn map_axis(raw: i32, min: i32, max: i32, screen_len: u32, invert: bool) -> i32 {
    if screen_len == 0 {
        return 0;
    }
    let span = (max - min) as f32;
    let mapped = if span > 0.0 {
        (((raw - min) as f32 / span) * (screen_len.saturating_sub(1)) as f32).round() as i32
    } else {
        raw
    };
    let clamped = mapped.clamp(0, screen_len.saturating_sub(1) as i32);
    if invert {
        screen_len.saturating_sub(1) as i32 - clamped
    } else {
        clamped
    }
}

fn parse_env_i32(name: &str) -> Option<i32> {
    std::env::var(name).ok().and_then(|v| v.parse().ok())
}

fn parse_env_bool(name: &str) -> bool {
    std::env::var(name)
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(ev_type: u16, code: u16, value: i32) -> RawInputEvent {
        RawInputEvent {
            tv_sec: 0,
            tv_usec: 0,
            ev_type,
            code,
            value,
        }
    }

    fn make_state(w: u32, h: u32) -> GlobalInputState {
        GlobalInputState {
            pointer_pos: PhysicalPosition::new(0, 0),
            left_pressed: false,
            screen_width: w,
            screen_height: h,
            scale_factor: 1.0,
            calibration: None,
            invert_x: false,
            invert_y: false,
            two_finger_scroll: true,
            last_move_emit: None,
        }
    }

    #[test]
    fn mt_protocol_b_tap_and_drag_emits_press_move_release() {
        let mut parser = DeviceParser::new(DeviceKind::Touchscreen {
            is_protocol_b: true,
            min_x: 0,
            max_x: 1023,
            min_y: 0,
            max_y: 599,
        });
        let mut state = make_state(1024, 600);
        let mut out = Vec::new();
        let t0 = Instant::now();

        parser.process_events(
            &[
                ev(EV_ABS, ABS_MT_SLOT, 0),
                ev(EV_ABS, ABS_MT_TRACKING_ID, 42),
                ev(EV_ABS, ABS_MT_POSITION_X, 200),
                ev(EV_ABS, ABS_MT_POSITION_Y, 150),
                ev(EV_SYN, SYN_REPORT, 0),
            ],
            &mut state,
            &mut out,
            t0,
        );
        assert!(state.left_pressed);
        assert!(matches!(out[0], WindowEvent::PointerMoved { .. }));
        assert!(matches!(
            out[1],
            WindowEvent::PointerPressed {
                button: PointerEventButton::Left,
                ..
            }
        ));

        out.clear();
        parser.process_events(
            &[
                ev(EV_ABS, ABS_MT_POSITION_X, 320),
                ev(EV_ABS, ABS_MT_POSITION_Y, 180),
                ev(EV_SYN, SYN_REPORT, 0),
            ],
            &mut state,
            &mut out,
            t0 + Duration::from_millis(20),
        );
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], WindowEvent::PointerMoved { .. }));

        out.clear();
        parser.process_events(
            &[
                ev(EV_ABS, ABS_MT_TRACKING_ID, -1),
                ev(EV_SYN, SYN_REPORT, 0),
            ],
            &mut state,
            &mut out,
            t0 + Duration::from_millis(40),
        );
        assert!(!state.left_pressed);
        assert!(matches!(
            out[0],
            WindowEvent::PointerReleased {
                button: PointerEventButton::Left,
                ..
            }
        ));
        assert!(matches!(out[1], WindowEvent::PointerExited));
    }

    #[test]
    fn single_touch_honors_calibration_and_axis_inversion() {
        let mut parser = DeviceParser::new(DeviceKind::Touchscreen {
            is_protocol_b: false,
            min_x: 0,
            max_x: 4095,
            min_y: 0,
            max_y: 4095,
        });
        let mut state = make_state(1001, 501);
        state.calibration = Some(TouchCalibration {
            min_x: 100,
            max_x: 1100,
            min_y: 0,
            max_y: 500,
        });
        state.invert_x = true;
        state.invert_y = true;
        let mut out = Vec::new();

        parser.process_events(
            &[
                ev(EV_KEY, BTN_TOUCH, 1),
                ev(EV_ABS, ABS_X, 300),
                ev(EV_ABS, ABS_Y, 100),
                ev(EV_SYN, SYN_REPORT, 0),
            ],
            &mut state,
            &mut out,
            Instant::now(),
        );
        assert_eq!(state.pointer_pos, PhysicalPosition::new(800, 400));
        assert!(state.left_pressed);
    }

    #[test]
    fn two_finger_scroll_releases_press_and_suppresses_click_on_lift() {
        let mut parser = DeviceParser::new(DeviceKind::Touchscreen {
            is_protocol_b: true,
            min_x: 0,
            max_x: 1000,
            min_y: 0,
            max_y: 1000,
        });
        let mut state = make_state(1001, 1001);
        let mut out = Vec::new();
        let t0 = Instant::now();

        // Start single-finger press.
        parser.process_events(
            &[
                ev(EV_ABS, ABS_MT_SLOT, 0),
                ev(EV_ABS, ABS_MT_TRACKING_ID, 1),
                ev(EV_ABS, ABS_MT_POSITION_X, 500),
                ev(EV_ABS, ABS_MT_POSITION_Y, 500),
                ev(EV_SYN, SYN_REPORT, 0),
            ],
            &mut state,
            &mut out,
            t0,
        );
        assert!(state.left_pressed);

        // Second finger lands -> left released, enter scroll mode.
        out.clear();
        parser.process_events(
            &[
                ev(EV_ABS, ABS_MT_SLOT, 1),
                ev(EV_ABS, ABS_MT_TRACKING_ID, 2),
                ev(EV_ABS, ABS_MT_POSITION_X, 500),
                ev(EV_ABS, ABS_MT_POSITION_Y, 600),
                ev(EV_SYN, SYN_REPORT, 0),
            ],
            &mut state,
            &mut out,
            t0 + Duration::from_millis(16),
        );
        assert!(!state.left_pressed);
        assert!(matches!(out[0], WindowEvent::PointerReleased { .. }));

        // Move both fingers down by 20px -> emit PointerScrolled.
        out.clear();
        parser.process_events(
            &[
                ev(EV_ABS, ABS_MT_SLOT, 0),
                ev(EV_ABS, ABS_MT_POSITION_Y, 520),
                ev(EV_ABS, ABS_MT_SLOT, 1),
                ev(EV_ABS, ABS_MT_POSITION_Y, 620),
                ev(EV_SYN, SYN_REPORT, 0),
            ],
            &mut state,
            &mut out,
            t0 + Duration::from_millis(32),
        );
        assert!(matches!(
            out[0],
            WindowEvent::PointerScrolled { delta_y, .. } if (delta_y - 40.0).abs() < 0.01
        ));

        // Lift one finger -> still WaitRelease, must NOT emit PointerPressed.
        out.clear();
        parser.process_events(
            &[
                ev(EV_ABS, ABS_MT_SLOT, 1),
                ev(EV_ABS, ABS_MT_TRACKING_ID, -1),
                ev(EV_SYN, SYN_REPORT, 0),
            ],
            &mut state,
            &mut out,
            t0 + Duration::from_millis(48),
        );
        assert!(out.is_empty());
        assert!(!state.left_pressed);
    }

    #[test]
    fn mouse_relative_move_click_and_wheel() {
        let mut parser = DeviceParser::new(DeviceKind::Mouse);
        let mut state = make_state(1024, 600);
        state.pointer_pos = PhysicalPosition::new(100, 100);
        let mut out = Vec::new();
        let t0 = Instant::now();

        parser.process_events(
            &[
                ev(EV_REL, REL_X, 25),
                ev(EV_REL, REL_Y, -10),
                ev(EV_REL, REL_WHEEL, 1),
                ev(EV_KEY, BTN_LEFT, 1),
                ev(EV_SYN, SYN_REPORT, 0),
                ev(EV_KEY, BTN_LEFT, 0),
                ev(EV_SYN, SYN_REPORT, 0),
            ],
            &mut state,
            &mut out,
            t0,
        );
        assert_eq!(state.pointer_pos, PhysicalPosition::new(125, 90));
        assert!(
            out.iter()
                .any(|e| matches!(e, WindowEvent::PointerMoved { .. }))
        );
        assert!(out.iter().any(|e| matches!(
            e,
            WindowEvent::PointerPressed {
                button: PointerEventButton::Left,
                ..
            }
        )));
        assert!(out.iter().any(|e| matches!(
            e,
            WindowEvent::PointerReleased {
                button: PointerEventButton::Left,
                ..
            }
        )));
        assert!(out.iter().any(|e| matches!(
            e,
            WindowEvent::PointerScrolled { delta_y, .. } if *delta_y == 20.0
        )));
    }
}
