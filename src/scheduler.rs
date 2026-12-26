//! Exact rational Bresenham 60.00 Hz frame pacer & nanosecond `ppoll` sleeper.

#[derive(Debug)]
pub struct FramePacer {
    fps: u64,
    period_ns: u64,
    rem_step: u64,
    rem_acc: u64,
    next_ns: Option<u64>,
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
                now.saturating_add(self.period_ns)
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
}
