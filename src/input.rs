//! Pure-`libc` non-blocking Linux `evdev` touch (`MtB`/`MtA`/`Single`), mouse & keypad/keyboard driver.

use std::ffi::CStr;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use i_slint_core::SharedString;
use i_slint_core::api::{LogicalPosition, PhysicalPosition};
use i_slint_core::platform::{Key, PointerEventButton, WindowEvent};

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
        }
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

struct State {
    pos: PhysicalPosition,
    left: bool,
    pending: Option<LogicalPosition>,
    w: u32,
    h: u32,
    scale: f32,
    cfg: InputConfig,
    out: Vec<WindowEvent>,
}

impl State {
    fn to_logical(&self, p: PhysicalPosition) -> LogicalPosition {
        let (pw, ph) = (
            self.w.saturating_sub(1) as i32,
            self.h.saturating_sub(1) as i32,
        );
        let (x, y) = match self.cfg.rotation_deg {
            90 => (p.y, (pw - p.x).max(0)),
            180 => ((pw - p.x).max(0), (ph - p.y).max(0)),
            270 => ((ph - p.y).max(0), p.x),
            _ => (p.x, p.y),
        };
        PhysicalPosition::new(x, y).to_logical(self.scale)
    }

    fn flush(&mut self) {
        if let Some(position) = self.pending.take() {
            self.out.push(WindowEvent::PointerMoved { position });
        }
    }

    fn btn(&mut self, button: PointerEventButton, down: bool, exit: bool) {
        self.flush();
        if button == PointerEventButton::Left {
            self.left = down;
        }
        let position = self.to_logical(self.pos);
        self.out.push(if down {
            WindowEvent::PointerPressed { position, button }
        } else {
            WindowEvent::PointerReleased { position, button }
        });
        if exit {
            self.out.push(WindowEvent::PointerExited);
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
    last_c: Option<PhysicalPosition>,
    last_r: Option<PhysicalPosition>,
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
            held: false,
            shift: false,
            rel: (0, 0),
            rel_dirty: false,
            wheel: (0, 0),
        }
    }

    fn release(&mut self, exit: bool, s: &mut State) {
        if self.held {
            self.held = false;
            s.btn(PointerEventButton::Left, false, exit);
        }
    }

    fn step(&mut self, ev: RawInputEvent, s: &mut State) {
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
                let btns = [
                    PointerEventButton::Left,
                    PointerEventButton::Right,
                    PointerEventButton::Middle,
                ];
                let btn = btns[(c - BTN_LEFT) as usize];
                let down = ev.value != 0;
                if btn == PointerEventButton::Left {
                    self.held = down;
                }
                s.btn(btn, down, false);
            }
            (EV_SYN, SYN_REPORT) => {
                if self.rel_dirty {
                    let (mx, my) = (s.w.saturating_sub(1) as i32, s.h.saturating_sub(1) as i32);
                    s.pos.x = s.pos.x.saturating_add(self.rel.0).clamp(0, mx);
                    s.pos.y = s.pos.y.saturating_add(self.rel.1).clamp(0, my);
                    (self.rel, self.rel_dirty) = ((0, 0), false);
                    s.pending = Some(s.to_logical(s.pos));
                }
                if self.wheel != (0, 0) {
                    s.flush();
                    let position = s.to_logical(s.pos);
                    s.out.push(WindowEvent::PointerScrolled {
                        position,
                        delta_x: self.wheel.0 as f32 * 20.0,
                        delta_y: self.wheel.1 as f32 * 20.0,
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
        let Some(text) = map_key(ev.code, self.shift) else {
            return;
        };
        let event = match ev.value {
            0 => WindowEvent::KeyReleased { text },
            1 => WindowEvent::KeyPressed { text },
            2 => WindowEvent::KeyPressRepeated { text },
            _ => return,
        };
        s.out.push(event);
    }

    fn flush_touch(&mut self, b: [i32; 4], s: &mut State) {
        let (mut n, mut sx, mut sy) = (0i64, 0i64, 0i64);
        for sl in self.slots.iter().filter(|sl| sl.on) {
            (n, sx, sy) = (n + 1, sx + sl.x as i64, sy + sl.y as i64);
        }
        if n == 0 {
            self.release(true, s);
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
        let c = PhysicalPosition::new(cx, cy);
        if n >= 2 && s.cfg.two_finger_scroll {
            self.release(false, s);
            let enter = self.gesture != Gesture::Scroll;
            (self.gesture, s.pos) = (Gesture::Scroll, c);
            if !enter && let Some(prev) = self.last_c {
                let (dx, dy) = ((c.x - prev.x) as f32, (c.y - prev.y) as f32);
                if dx.abs() > 0.5 || dy.abs() > 0.5 {
                    s.flush();
                    let position = s.to_logical(c);
                    s.out.push(WindowEvent::PointerScrolled {
                        position,
                        delta_x: dx * 2.0,
                        delta_y: dy * 2.0,
                    });
                }
            }
            self.last_c = Some(c);
            return;
        }
        if self.gesture == Gesture::Scroll {
            self.gesture = Gesture::WaitRelease;
        }
        if self.gesture == Gesture::WaitRelease {
            return;
        }
        self.gesture = Gesture::Pointer;
        let down = !self.held;
        if down
            || self
                .last_r
                .is_none_or(|p| (cx - p.x).abs() > 2 || (cy - p.y).abs() > 2)
        {
            (s.pos, self.last_r) = (c, Some(c));
            s.pending = Some(s.to_logical(c));
        }
        if down {
            self.held = true;
            s.btn(PointerEventButton::Left, true, false);
        }
    }
}

pub struct InputManager {
    devs: Vec<Device>,
    mask: u64,
    state: State,
    rescan_at: Instant,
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
            "SLINT_TOUCH_MIN_X",
            "SLINT_TOUCH_MAX_X",
            "SLINT_TOUCH_MIN_Y",
            "SLINT_TOUCH_MAX_Y",
        ]
        .map(env_i32);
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
        cfg.invert_x |= env_bool("SLINT_INPUT_INVERT_X");
        cfg.invert_y |= env_bool("SLINT_INPUT_INVERT_Y");
        cfg.swap_xy |= env_bool("SLINT_INPUT_SWAP_XY");
        if let Some(deg) = env_i32("SLINT_DISP2_ROTATION")
            && matches!(deg, 0 | 90 | 180 | 270)
        {
            cfg.rotation_deg = deg as u16;
        }
        if cfg.device_paths.is_empty()
            && let Ok(list) = std::env::var("SLINT_INPUT_DEVICES")
        {
            cfg.device_paths = list
                .split(',')
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(str::to_string)
                .collect();
        }
        let pos = PhysicalPosition::new((w / 2) as i32, (h / 2) as i32);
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
            out: Vec::new(),
        };
        let mut mgr = Self {
            devs: Vec::with_capacity(4),
            mask: 0,
            state,
            rescan_at: Instant::now(),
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
        out.extend(self.devs.iter().map(|d| libc::pollfd {
            fd: d.fd,
            events: libc::POLLIN,
            revents: 0,
        }));
        if self.inotify_fd >= 0 {
            out.push(libc::pollfd {
                fd: self.inotify_fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        out.push(libc::pollfd {
            fd: event_fd,
            events: libc::POLLIN,
            revents: 0,
        });
    }

    pub fn handle_poll_revents(&mut self, fds: &[libc::pollfd]) {
        let mut dead = 0u64;
        for (d, p) in self.devs.iter().zip(fds.iter()) {
            if p.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                dead |= 1u64 << d.node;
            }
        }
        if dead != 0 {
            self.drop_nodes(dead);
        }
    }

    pub fn poll_fds(&self) -> Vec<RawFd> {
        self.devs.iter().map(|d| d.fd).collect()
    }
    pub fn pointer_position(&self) -> PhysicalPosition {
        self.state.pos
    }
    pub fn has_pointer_device(&self) -> bool {
        self.devs.iter().any(|d| matches!(d.kind, Kind::Mouse))
    }

    pub fn poll(&mut self) -> Vec<WindowEvent> {
        let mut out = Vec::with_capacity(16);
        self.poll_into(&mut out);
        out
    }

    pub fn poll_into(&mut self, out: &mut Vec<WindowEvent>) {
        out.clear();
        std::mem::swap(&mut self.state.out, out);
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
                    self.rescan();
                }
            } else if self.rescan_at.elapsed() >= Duration::from_secs(3) {
                self.rescan();
            }
        }
        let (sz, cap, mut dead) = (size_of::<RawInputEvent>(), size_of_val(&self.raw), 0u64);
        for d in &mut self.devs {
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
        std::mem::swap(&mut self.state.out, out);
    }

    fn drop_nodes(&mut self, mask: u64) {
        self.devs.retain(|d| (mask & (1u64 << d.node)) == 0);
        self.mask &= !mask;
        if self.state.left && !self.devs.iter().any(|d| d.held) {
            self.state.btn(PointerEventButton::Left, false, true);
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

fn map_key(code: u16, shift: bool) -> Option<SharedString> {
    let special: Option<Key> = match code {
        1 => Some(Key::Escape),
        14 => Some(Key::Backspace),
        15 => Some(Key::Tab),
        28 | 96 => Some(Key::Return),
        59 => Some(Key::F1),
        60 => Some(Key::F2),
        61 => Some(Key::F3),
        62 => Some(Key::F4),
        63 => Some(Key::F5),
        64 => Some(Key::F6),
        65 => Some(Key::F7),
        66 => Some(Key::F8),
        67 => Some(Key::F9),
        68 => Some(Key::F10),
        87 => Some(Key::F11),
        88 => Some(Key::F12),
        102 => Some(Key::Home),
        103 => Some(Key::UpArrow),
        104 => Some(Key::PageUp),
        105 => Some(Key::LeftArrow),
        106 => Some(Key::RightArrow),
        107 => Some(Key::End),
        108 => Some(Key::DownArrow),
        109 => Some(Key::PageDown),
        111 => Some(Key::Delete),
        _ => None,
    };
    if let Some(k) = special {
        return Some(k.into());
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
    Some(ch.into())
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
fn env_bool(n: &str) -> bool {
    std::env::var(n).is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(w: u32, h: u32) -> State {
        State {
            pos: PhysicalPosition::new(0, 0),
            left: false,
            pending: None,
            w,
            h,
            scale: 1.0,
            cfg: InputConfig::default(),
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
        assert!(
            matches!(s.out[2], WindowEvent::PointerMoved { position } if (position.x - 500.0).abs() < 0.01)
        );
        let mut mgr = InputManager::empty(1024, 600, 1.0);
        (mgr.state, mgr.mask) = (s, 1 << 4);
        mgr.devs.push(d);
        mgr.state.out.clear();
        mgr.drop_nodes(1 << 4);
        assert!(!mgr.state.left && matches!(mgr.state.out[1], WindowEvent::PointerExited));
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
        assert!(!s.left && matches!(s.out.last(), Some(WindowEvent::PointerExited)));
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
        assert_eq!(s.pos, PhysicalPosition::new(200, 100));
        assert!(
            matches!(s.out[0], WindowEvent::PointerMoved { position } if (position.x - 100.0).abs() < 0.01 && (position.y - 823.0).abs() < 0.01)
        );

        let mut kb = Device::new(1, -1, Kind::Keyboard);
        s.out.clear();
        send(&mut kb, &mut s, EV_KEY, 42, 1); // Shift down
        send(&mut kb, &mut s, EV_KEY, 30, 1); // 'a' -> 'A'
        send(&mut kb, &mut s, EV_KEY, 30, 2); // repeat 'A'
        send(&mut kb, &mut s, EV_KEY, 103, 1); // UpArrow
        send(&mut kb, &mut s, EV_KEY, 28, 0); // Return release
        assert!(matches!(&s.out[0], WindowEvent::KeyPressed { text } if text == "A"));
        assert!(matches!(&s.out[1], WindowEvent::KeyPressRepeated { text } if text == "A"));
        let up: SharedString = Key::UpArrow.into();
        let ret: SharedString = Key::Return.into();
        assert!(matches!(&s.out[2], WindowEvent::KeyPressed { text } if text == &up));
        assert!(matches!(&s.out[3], WindowEvent::KeyReleased { text } if text == &ret));
    }

    #[test]
    fn two_finger_scroll_and_mouse_events() {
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
                    |e| matches!(e, WindowEvent::PointerScrolled { delta_y, .. } if *delta_y > 0.0)
                )
        );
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
}
