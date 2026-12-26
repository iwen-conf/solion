//! Exact rational Bresenham 60.00 Hz frame pacer, hardware VSync toggle hysteresis,
//! & nanosecond `ppoll` sleeper.

/// Default inter-frame cadence threshold below which VSync engages (`60 ms`, ~16.7 fps).
pub const DEFAULT_VSYNC_ENGAGE_NS: u64 = 60_000_000;
/// Default quiet tail before disabling hardware VSync (`150 ms`, ~9 frames at 60 Hz).
pub const DEFAULT_VSYNC_HOLDOFF_NS: u64 = 150_000_000;

/// Hysteresis state machine that prevents hardware VSync enable/disable thrashing.
///
/// - Isolated `500 ms` / `1 s` clock and sensor ticks keep VSync **OFF** (`0` ioctls).
/// - `30-60 fps` timer-driven marquees (`<= 60 ms` apart), animations, or held touches lock
///   VSync **ON** continuously and hold it for `150 ms` after motion stops with zero chatter.
#[derive(Clone, Copy, Debug)]
pub struct VsyncHysteresis {
    engage_interval_ns: u64,
    holdoff_ns: u64,
    active: bool,
    last_frame_ns: Option<u64>,
    off_deadline_ns: Option<u64>,
    transitions: u64,
}

impl Default for VsyncHysteresis {
    fn default() -> Self {
        Self::new()
    }
}

impl VsyncHysteresis {
    pub const fn new() -> Self {
        Self::with_thresholds(DEFAULT_VSYNC_ENGAGE_NS, DEFAULT_VSYNC_HOLDOFF_NS)
    }

    pub const fn with_thresholds(engage_interval_ns: u64, holdoff_ns: u64) -> Self {
        Self {
            engage_interval_ns,
            holdoff_ns,
            active: false,
            last_frame_ns: None,
            off_deadline_ns: None,
            transitions: 0,
        }
    }

    /// Advances the hysteresis state and returns whether hardware VSync should be enabled.
    pub fn update(&mut self, now_ns: u64, wants_frame: bool, continuous_hint: bool) -> bool {
        let prev = self.active;
        if continuous_hint {
            self.active = true;
            self.last_frame_ns = Some(now_ns);
            self.off_deadline_ns = Some(now_ns.saturating_add(self.holdoff_ns));
        } else if wants_frame {
            let rapid = self
                .last_frame_ns
                .is_some_and(|p| now_ns.saturating_sub(p) <= self.engage_interval_ns);
            self.last_frame_ns = Some(now_ns);
            if self.active || rapid {
                self.active = true;
                self.off_deadline_ns = Some(now_ns.saturating_add(self.holdoff_ns));
            }
        } else if self.active && self.off_deadline_ns.is_some_and(|dl| now_ns >= dl) {
            self.active = false;
            self.off_deadline_ns = None;
        }
        if self.active != prev {
            self.transitions = self.transitions.saturating_add(1);
        }
        self.active
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn transitions(&self) -> u64 {
        self.transitions
    }

    /// Returns the one-shot deadline to shut VSync off once idle; `None` when already off.
    pub fn poll_deadline_ns(&self) -> Option<u64> {
        self.active.then_some(self.off_deadline_ns).flatten()
    }
}

#[derive(Debug)]
pub struct FramePacer {
    fps: u64,
    period_ns: u64,
    rem_step: u64,
    rem_acc: u64,
    next_ns: Option<u64>,
    vsync_anchor_ns: Option<u64>,
    pending: bool,
}

impl FramePacer {
    pub fn with_fps(fps: u32) -> Self {
        let fps = u64::from(fps.max(1));
        Self {
            fps,
            period_ns: 1_000_000_000 / fps,
            rem_step: 1_000_000_000 % fps,
            rem_acc: 0,
            next_ns: None,
            vsync_anchor_ns: None,
            pending: false,
        }
    }

    /// Dynamically locks the pacer period to the real hardware panel refresh (e.g. 58.6 Hz).
    pub fn set_period_ns(&mut self, period_ns: u64) {
        let clamped = period_ns.clamp(4_000_000, 100_000_000);
        if clamped != self.period_ns {
            self.fps = 1;
            self.period_ns = clamped;
            self.rem_step = 0;
            self.rem_acc = 0;
        }
    }

    pub fn period_ns(&self) -> u64 {
        self.period_ns
    }

    /// Aligns the next frame deadline to an observed hardware VSync edge.
    pub fn on_vsync_signal(&mut self, now_ns: u64, measured_period_ns: Option<u64>) {
        if let Some(p) = measured_period_ns {
            self.set_period_ns(p);
        }
        self.vsync_anchor_ns = Some(now_ns);
        if self.pending {
            self.next_ns = Some(now_ns);
        }
    }

    fn next_step(&mut self) -> u64 {
        self.rem_acc += self.rem_step;
        if self.rem_acc >= self.fps {
            self.rem_acc -= self.fps;
            self.period_ns + 1
        } else {
            self.period_ns
        }
    }

    pub fn mark_pending(&mut self, on: bool) {
        if on {
            self.pending = true;
        }
    }

    pub fn should_render(&self, now: u64) -> bool {
        self.pending && self.next_ns.is_none_or(|d| now >= d)
    }

    pub fn on_rendered(&mut self, now: u64, more: bool) {
        self.pending = more;
        if !more {
            self.next_ns = None;
            self.rem_acc = 0;
            return;
        }
        let step = self.next_step();
        self.next_ns = Some(match self.next_ns {
            Some(d) if now < d.saturating_add(step) => d.saturating_add(step),
            _ => {
                self.rem_acc = 0;
                if let Some(anchor) = self.vsync_anchor_ns
                    && now >= anchor
                    && self.period_ns > 0
                {
                    let k = ((now - anchor) / self.period_ns) + 1;
                    anchor.saturating_add(k.saturating_mul(self.period_ns))
                } else {
                    now.saturating_add(self.period_ns)
                }
            }
        });
    }

    pub fn poll_timeout_ns(&self, now: u64, timer_ns: Option<u64>) -> Option<u64> {
        let f_ns = self.pending.then_some(self.next_ns).flatten();
        let dl = match (timer_ns, f_ns) {
            (Some(t), Some(f)) => Some(t.min(f)),
            (a, b) => a.or(b),
        }?;
        Some(dl.saturating_sub(now))
    }
}

#[cfg(target_os = "linux")]
pub fn wait_fds(fds: &mut [libc::pollfd], timeout_ns: Option<u64>) -> libc::c_int {
    let ts = timeout_ns.map(|ns| libc::timespec {
        tv_sec: (ns / 1_000_000_000) as _,
        tv_nsec: (ns % 1_000_000_000) as _,
    });
    let ptr = ts
        .as_ref()
        .map_or(std::ptr::null(), |t| t as *const libc::timespec);
    let rc = unsafe {
        libc::ppoll(
            fds.as_mut_ptr(),
            fds.len() as libc::nfds_t,
            ptr,
            std::ptr::null(),
        )
    };
    if rc < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOSYS) {
        let ms = match timeout_ns {
            None => -1,
            Some(0) => 0,
            Some(ns) => ns.div_ceil(1_000_000).clamp(1, i32::MAX as u64) as libc::c_int,
        };
        return unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };
    }
    rc
}

#[cfg(not(target_os = "linux"))]
pub fn wait_fds(fds: &mut [libc::pollfd], timeout_ns: Option<u64>) -> libc::c_int {
    let ms = match timeout_ns {
        None => -1,
        Some(0) => 0,
        Some(ns) => ns.div_ceil(1_000_000).clamp(1, i32::MAX as u64) as libc::c_int,
    };
    unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_locked_pacer_has_zero_cumulative_drift_over_100000_jittered_frames() {
        let (mut pacer, mut now, mut seed) = (FramePacer::with_fps(60), 0u64, 0x1234_5678_u32);
        assert_eq!(pacer.poll_timeout_ns(0, None), None);
        pacer.mark_pending(true);
        for f in 0..100_000u64 {
            assert!(pacer.should_render(now), "frame {f}");
            pacer.on_rendered(now, true);
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            now = ((f + 1) * 1_000_000_000).div_ceil(60) + (seed % 3_000_000) as u64;
        }
        let exact = 100_000 * 1_000_000_000 / 60;
        assert_eq!(pacer.next_ns, Some(exact));
        pacer.on_rendered(exact + 45_000_000, true);
        assert_eq!(pacer.next_ns, Some(exact + 45_000_000 + 1_000_000_000 / 60));
        pacer.on_rendered(exact + 45_000_000 + 1_000_000_000 / 60, false);
        assert_eq!(pacer.next_ns, None);
        assert_eq!(pacer.poll_timeout_ns(exact + 99, None), None);
    }

    #[test]
    fn pacer_locks_to_58_6hz_hardware_vsync_period() {
        let mut pacer = FramePacer::with_fps(60);
        let period_58_6 = 17_064_846u64; // ~58.6 Hz T113 LCD panel on .86
        pacer.mark_pending(true);
        pacer.on_vsync_signal(1_000_000, Some(period_58_6));
        assert_eq!(pacer.period_ns(), period_58_6);
        assert!(pacer.should_render(1_000_000));
        pacer.on_rendered(1_000_000, true);
        assert_eq!(pacer.next_ns, Some(1_000_000 + period_58_6));
        assert!(!pacer.should_render(1_000_000 + period_58_6 - 1));
        assert!(pacer.should_render(1_000_000 + period_58_6));
    }

    #[test]
    fn vsync_hysteresis_ignores_idle_ticks_and_holds_30fps_steady() {
        let mut h = VsyncHysteresis::new();
        // 1. Isolated 500ms & 1000ms BMS/clock updates never turn hardware VSync on.
        let mut t = 0u64;
        for step_ms in [500u64, 500, 1000, 500, 1000, 500] {
            t += step_ms * 1_000_000;
            assert!(!h.update(t, true, false));
            assert!(!h.update(t + 16_000_000, false, false));
            assert_eq!(h.poll_deadline_ns(), None);
        }
        assert_eq!(h.transitions(), 0);

        // 2. 33ms (30fps marquee) engages on frame 2, stays ON for 300 frames with zero chatter,
        //    and disengages cleanly 150ms after motion stops.
        t += 1_000_000_000;
        assert!(!h.update(t, true, false));
        for _ in 0..300 {
            t += 33_000_000;
            assert!(h.update(t, true, false));
            assert!(h.update(t + 15_000_000, false, false));
        }
        assert_eq!(h.transitions(), 1);
        assert!(h.poll_deadline_ns().is_some());
        assert!(h.update(t + 149_000_000, false, false));
        assert!(!h.update(t + 150_000_000, false, false));
        assert_eq!(h.transitions(), 2);
        assert_eq!(h.poll_deadline_ns(), None);

        // 3. Continuous hint (finger held / active animation) engages immediately on frame 1.
        t += 2_000_000_000;
        assert!(h.update(t, false, true));
        assert_eq!(h.transitions(), 3);
        assert_eq!(h.poll_deadline_ns(), Some(t + DEFAULT_VSYNC_HOLDOFF_NS));
    }

    #[test]
    fn pacer_relocks_to_vsync_phase_grid_after_heavy_frame_spike() {
        let period = 17_064_846u64; // ~58.6 Hz T113 LCD panel
        let anchor = 10_000_000u64;
        let mut pacer = FramePacer::with_fps(60);
        pacer.mark_pending(true);
        pacer.on_vsync_signal(anchor, Some(period));
        assert!(pacer.should_render(anchor));
        pacer.on_rendered(anchor, true);
        assert_eq!(pacer.next_ns, Some(anchor + period));

        // Simulate a 25ms heavy page transition that misses 1 VSync edge.
        let spike_done = anchor + 25_000_000;
        pacer.on_rendered(spike_done, true);
        // Must snap strictly to anchor + 2 * period (0ns phase slip!).
        assert_eq!(pacer.next_ns, Some(anchor + 2 * period));
    }
}
