//! Zero-spin frame and timer deadline scheduler.

use std::fmt;
use std::time::{Duration, Instant};

const NANOS_PER_MILLISECOND: u64 = 1_000_000;
const DEFAULT_FRAME_PERIOD_NS: u64 = 16_666_667; // ~60 Hz
const MAX_POLL_TIMEOUT_MS: u64 = i32::MAX as u64;

/// Token proving a frame was started and must be finished exactly once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FrameToken;

/// Scheduler state error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SchedulerError {
    FrameNotInFlight,
}

impl fmt::Display for SchedulerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FrameNotInFlight => f.write_str("frame token is not in flight"),
        }
    }
}

impl std::error::Error for SchedulerError {}

/// Tracks redraw requests, active animations, and the next frame deadline.
#[derive(Debug)]
pub(crate) struct FrameScheduler {
    frame_period_ns: u64,
    last_frame_start_ns: Option<u64>,
    next_frame_deadline_ns: Option<u64>,
    pending_redraw: bool,
    pending_animation: bool,
    frame_in_flight: bool,
}

impl Default for FrameScheduler {
    fn default() -> Self {
        Self::new(DEFAULT_FRAME_PERIOD_NS)
    }
}

impl FrameScheduler {
    /// Creates an idle scheduler pacing frames at `frame_period_ns`.
    pub(crate) fn new(frame_period_ns: u64) -> Self {
        Self {
            frame_period_ns: frame_period_ns.max(1),
            last_frame_start_ns: None,
            next_frame_deadline_ns: None,
            pending_redraw: false,
            pending_animation: false,
            frame_in_flight: false,
        }
    }

    /// Creates a scheduler paced for `target_fps` (defaults to 60 Hz when 0).
    pub(crate) fn with_target_fps(target_fps: u32) -> Self {
        if target_fps == 0 {
            return Self::default();
        }
        Self::new(1_000_000_000 / u64::from(target_fps))
    }

    pub(crate) fn request_redraw(&mut self, now_ns: u64) {
        self.pending_redraw = true;
        self.reserve_next_frame(now_ns);
    }

    pub(crate) fn observe_animation(&mut self, now_ns: u64, active: bool) {
        if active {
            self.pending_animation = true;
            self.reserve_next_frame(now_ns);
        }
    }

    pub(crate) fn should_render(&self, now_ns: u64) -> bool {
        if self.frame_in_flight || !self.has_pending_work() {
            return false;
        }
        self.next_frame_deadline_ns
            .map(|deadline| now_ns >= deadline)
            .unwrap_or(true)
    }

    pub(crate) fn begin_frame(&mut self, now_ns: u64) -> Option<FrameToken> {
        if !self.should_render(now_ns) {
            return None;
        }
        self.pending_redraw = false;
        self.pending_animation = false;
        self.frame_in_flight = true;
        self.last_frame_start_ns = Some(now_ns);
        self.next_frame_deadline_ns = Some(now_ns.saturating_add(self.frame_period_ns));
        Some(FrameToken)
    }

    pub(crate) fn finish_frame(
        &mut self,
        _token: FrameToken,
        now_ns: u64,
        animation_active: bool,
        redraw_pending: bool,
    ) -> Result<(), SchedulerError> {
        if !self.frame_in_flight {
            return Err(SchedulerError::FrameNotInFlight);
        }
        self.frame_in_flight = false;
        if animation_active {
            self.pending_animation = true;
        }
        if redraw_pending {
            self.pending_redraw = true;
        }
        if self.has_pending_work() {
            self.reserve_next_frame(now_ns);
        } else {
            self.next_frame_deadline_ns = None;
        }
        Ok(())
    }

    pub(crate) fn clear_deadline_if_idle(&mut self) {
        if !self.frame_in_flight && !self.has_pending_work() {
            self.next_frame_deadline_ns = None;
        }
    }

    pub(crate) fn next_frame_deadline_ns(&self) -> Option<u64> {
        self.next_frame_deadline_ns
    }

    fn has_pending_work(&self) -> bool {
        self.pending_redraw || self.pending_animation
    }

    fn reserve_next_frame(&mut self, now_ns: u64) {
        if self.next_frame_deadline_ns.is_some() {
            return;
        }
        let Some(last_start) = self.last_frame_start_ns else {
            return;
        };
        let deadline = last_start.saturating_add(self.frame_period_ns);
        if now_ns < deadline {
            self.next_frame_deadline_ns = Some(deadline);
        }
    }
}

pub(crate) fn elapsed_nanos(origin: Instant) -> u64 {
    origin.elapsed().as_nanos().min(u64::MAX as u128) as u64
}

pub(crate) fn duration_to_nanos(duration: Duration) -> u64 {
    duration.as_nanos().min(u64::MAX as u128) as u64
}

pub(crate) fn calculate_poll_timeout_ms(
    now_ns: u64,
    next_timer_deadline_ns: Option<u64>,
    next_frame_deadline_ns: Option<u64>,
    default_timeout: Duration,
) -> i32 {
    let deadline = match (next_timer_deadline_ns, next_frame_deadline_ns) {
        (Some(timer), Some(frame)) => Some(timer.min(frame)),
        (Some(timer), None) => Some(timer),
        (None, Some(frame)) => Some(frame),
        (None, None) => None,
    };

    let timeout_ms = match deadline {
        Some(deadline) if deadline <= now_ns => 0,
        Some(deadline) => ceil_nanos_to_millis(deadline - now_ns),
        None => ceil_nanos_to_millis(duration_to_nanos(default_timeout)),
    };
    timeout_ms.min(MAX_POLL_TIMEOUT_MS) as i32
}

fn ceil_nanos_to_millis(nanos: u64) -> u64 {
    if nanos == 0 {
        return 0;
    }
    let ms = nanos / NANOS_PER_MILLISECOND;
    let rem = !nanos.is_multiple_of(NANOS_PER_MILLISECOND);
    ms.saturating_add(u64::from(rem)).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    #[test]
    fn idle_timer_sleeps_without_spinning() {
        let timeout = calculate_poll_timeout_ms(0, Some(500 * MS), None, Duration::from_millis(16));
        assert_eq!(timeout, 500);
    }

    #[test]
    fn redraw_respects_frame_period_and_clears_when_idle() {
        let mut sched = FrameScheduler::new(16 * MS);
        sched.request_redraw(0);
        let tok = sched.begin_frame(0).expect("first frame immediate");
        sched
            .finish_frame(tok, 4 * MS, false, false)
            .expect("finish ok");

        sched.request_redraw(6 * MS);
        assert!(!sched.should_render(6 * MS));
        assert!(sched.should_render(16 * MS));

        let tok2 = sched.begin_frame(16 * MS).expect("second frame ready");
        sched
            .finish_frame(tok2, 18 * MS, false, false)
            .expect("finish ok");
        sched.clear_deadline_if_idle();
        assert_eq!(sched.next_frame_deadline_ns(), None);
    }
}
