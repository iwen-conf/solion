//! Environment probing, self-check diagnostics doctor, telemetry JSON parsing, and performance
//! budget evaluation for embedded upgrades, field triage, and PR CI gates.
//! Zero extra dependencies; works under `--no-default-features`.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::Error;
use crate::damage::{DamageRegion, Rect};
use crate::disp2::HeadlessDisplay;
use crate::input::{
    InputConfig, InputEvent, InputManager, KeyCode, RawInputEvent, TouchMotionFilter,
};
use crate::pipeline::{CoalescingWaker, DataHub, data_pipe};
use crate::pixel::{Canvas2d, PixelArgb8888, PremulColor, blend_span_premul};
use crate::window::{FrameComposer, HealthGrade, PresentMode, TelemetrySnapshot};

/// Outcome level of a single diagnostic or self-check item.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
    Info,
}

impl CheckStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Warn => "warn",
            Self::Fail => "fail",
            Self::Info => "info",
        }
    }
}

/// Single diagnostic check item emitted by [`probe_environment`] and [`run_self_check`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiagnosticItem {
    pub name: &'static str,
    pub status: CheckStatus,
    pub detail: String,
}

/// Hardware/OS/environment probe snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnvProbeReport {
    pub version: &'static str,
    pub abi_version: u32,
    pub os: &'static str,
    pub arch: &'static str,
    pub simd_tier: &'static str,
    pub items: Vec<DiagnosticItem>,
    pub warn_count: usize,
    pub fail_count: usize,
}

/// In-memory functional self-check snapshot (`< 5 ms`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SelfCheckReport {
    pub passed: bool,
    pub elapsed_us: u64,
    pub items: Vec<DiagnosticItem>,
}

/// Combined environment probe and self-check doctor report.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DoctorReport {
    pub env: EnvProbeReport,
    pub self_check: SelfCheckReport,
    pub passed: bool,
}

/// Numeric performance/reliability budgets for upgrade & PR checks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TelemetryBudget {
    pub max_render_p95_us: u64,
    pub max_present_p95_us: u64,
    pub max_jitter_p95_us: u64,
    pub max_dma_sync_errors: u64,
    pub max_slow_frame_permille: u32,
}

impl Default for TelemetryBudget {
    fn default() -> Self {
        Self::t113_60hz()
    }
}

impl TelemetryBudget {
    /// Conservative 60 Hz frame budget tuned for Allwinner T113 / Linux 5.x embedded panels.
    pub const fn t113_60hz() -> Self {
        Self {
            max_render_p95_us: 12_000,
            max_present_p95_us: 4_000,
            max_jitter_p95_us: 6_000,
            max_dma_sync_errors: 0,
            max_slow_frame_permille: 50,
        }
    }

    /// Evaluates an in-memory [`TelemetrySnapshot`] against this budget.
    pub fn evaluate_snapshot(&self, snap: &TelemetrySnapshot) -> BudgetVerdict {
        let mut violations = Vec::new();
        if snap.render.p95_us > self.max_render_p95_us {
            violations.push(format!(
                "render_p95_us={} > budget={}",
                snap.render.p95_us, self.max_render_p95_us
            ));
        }
        if snap.present.p95_us > self.max_present_p95_us {
            violations.push(format!(
                "present_p95_us={} > budget={}",
                snap.present.p95_us, self.max_present_p95_us
            ));
        }
        if snap.presented_frames >= 10 && snap.frame_jitter.p95_us > self.max_jitter_p95_us {
            violations.push(format!(
                "jitter_p95_us={} > budget={}",
                snap.frame_jitter.p95_us, self.max_jitter_p95_us
            ));
        }
        if snap.dma_sync_errors > self.max_dma_sync_errors {
            violations.push(format!(
                "dma_sync_errors={} > budget={}",
                snap.dma_sync_errors, self.max_dma_sync_errors
            ));
        }
        if snap.presented_frames >= 10 {
            let permille =
                ((snap.slow_frames_over_16ms.saturating_mul(1000)) / snap.presented_frames) as u32;
            if permille > self.max_slow_frame_permille {
                violations.push(format!(
                    "slow_frame_permille={} > budget={}",
                    permille, self.max_slow_frame_permille
                ));
            }
        }
        if snap.health == HealthGrade::Critical {
            violations.push("health=critical".to_string());
        }
        BudgetVerdict {
            passed: violations.is_empty(),
            violations,
        }
    }

    /// Parses a `solion-stats.json` payload and evaluates it against this budget.
    pub fn evaluate_json(&self, json: &str) -> Result<BudgetVerdict, Error> {
        let p = parse_telemetry_json(json)?;
        let mut violations = Vec::new();
        if p.render_p95_us > self.max_render_p95_us {
            violations.push(format!(
                "render_p95_us={} > budget={}",
                p.render_p95_us, self.max_render_p95_us
            ));
        }
        if p.present_p95_us > self.max_present_p95_us {
            violations.push(format!(
                "present_p95_us={} > budget={}",
                p.present_p95_us, self.max_present_p95_us
            ));
        }
        if p.presented_frames >= 10 && p.jitter_p95_us > self.max_jitter_p95_us {
            violations.push(format!(
                "jitter_p95_us={} > budget={}",
                p.jitter_p95_us, self.max_jitter_p95_us
            ));
        }
        if p.dma_sync_errors > self.max_dma_sync_errors {
            violations.push(format!(
                "dma_sync_errors={} > budget={}",
                p.dma_sync_errors, self.max_dma_sync_errors
            ));
        }
        if p.presented_frames >= 10 {
            let permille =
                ((p.slow_frames_over_16ms.saturating_mul(1000)) / p.presented_frames) as u32;
            if permille > self.max_slow_frame_permille {
                violations.push(format!(
                    "slow_frame_permille={} > budget={}",
                    permille, self.max_slow_frame_permille
                ));
            }
        }
        if p.health == "critical" {
            violations.push("health=critical".to_string());
        }
        Ok(BudgetVerdict {
            passed: violations.is_empty(),
            violations,
        })
    }
}

/// Result of checking a telemetry snapshot or JSON file against [`TelemetryBudget`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BudgetVerdict {
    pub passed: bool,
    pub violations: Vec<String>,
}

/// Parsed fields from a `solion-stats.json` payload (zero external JSON crate dependency).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ParsedTelemetry {
    pub version: String,
    pub health: String,
    pub backend: String,
    pub total_frames: u64,
    pub presented_frames: u64,
    pub skipped_frames: u64,
    pub slow_frames_over_16ms: u64,
    pub flips: u64,
    pub dma_sync_errors: u64,
    pub render_p95_us: u64,
    pub present_p95_us: u64,
    pub vsync_wait_p95_us: u64,
    pub jitter_p95_us: u64,
}

fn find_value_after_key<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\":");
    let pos = json.find(&needle)?;
    Some(json[pos + needle.len()..].trim_start())
}

fn parse_json_string(json: &str, key: &str) -> Option<String> {
    let rest = find_value_after_key(json, key)?;
    let inner = rest.strip_prefix('"')?;
    let end = inner.find('"')?;
    Some(inner[..end].to_string())
}

fn parse_json_u64(json: &str, key: &str) -> Option<u64> {
    let rest = find_value_after_key(json, key)?;
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    rest[..end].parse::<u64>().ok()
}

fn parse_nested_p95(json: &str, obj_key: &str) -> Option<u64> {
    let rest = find_value_after_key(json, obj_key)?;
    let inner = rest.strip_prefix('{')?;
    let end = inner.find('}')?;
    parse_json_u64(&inner[..end], "p95")
}

/// Parses a `solion-stats.json` string without pulling in `serde_json`.
pub fn parse_telemetry_json(json: &str) -> Result<ParsedTelemetry, Error> {
    let trimmed = json.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return Err(Error::Other("telemetry JSON must be an object".into()));
    }
    let backend = parse_json_string(trimmed, "backend")
        .ok_or_else(|| Error::Other("telemetry JSON missing backend".into()))?;
    Ok(ParsedTelemetry {
        version: parse_json_string(trimmed, "version").unwrap_or_default(),
        health: parse_json_string(trimmed, "health").unwrap_or_else(|| "healthy".into()),
        backend,
        total_frames: parse_json_u64(trimmed, "total_frames").unwrap_or(0),
        presented_frames: parse_json_u64(trimmed, "presented_frames").unwrap_or(0),
        skipped_frames: parse_json_u64(trimmed, "skipped_frames").unwrap_or(0),
        slow_frames_over_16ms: parse_json_u64(trimmed, "slow_frames_over_16ms").unwrap_or(0),
        flips: parse_json_u64(trimmed, "flips").unwrap_or(0),
        dma_sync_errors: parse_json_u64(trimmed, "dma_sync_errors").unwrap_or(0),
        render_p95_us: parse_nested_p95(trimmed, "render_us").unwrap_or(0),
        present_p95_us: parse_nested_p95(trimmed, "present_us").unwrap_or(0),
        vsync_wait_p95_us: parse_nested_p95(trimmed, "vsync_wait_us").unwrap_or(0),
        jitter_p95_us: parse_nested_p95(trimmed, "jitter_us").unwrap_or(0),
    })
}

pub(crate) fn detected_simd_tier() -> &'static str {
    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx2") {
            return "avx2";
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        return "neon";
    }
    #[cfg(all(target_arch = "arm", target_os = "linux"))]
    {
        if crate::pixel::has_armv7_neon() {
            return "neon-armv7";
        }
    }
    #[allow(unreachable_code)]
    "swar-4wide"
}

/// Checks `/proc/self/fd` on Linux to confirm `/dev/fb0` is not held open by this process.
pub fn verify_zero_fb0_fd() -> Result<usize, String> {
    #[cfg(target_os = "linux")]
    {
        let rd = std::fs::read_dir("/proc/self/fd").map_err(|e| e.to_string())?;
        let mut count = 0usize;
        for entry in rd.flatten() {
            count += 1;
            if let Ok(target) = std::fs::read_link(entry.path())
                && target.as_os_str() == "/dev/fb0"
            {
                return Err(format!(
                    "fd {} unexpectedly references /dev/fb0",
                    entry.file_name().to_string_lossy()
                ));
            }
        }
        Ok(count)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(0)
    }
}

fn check_enum_env(items: &mut Vec<DiagnosticItem>, name: &'static str, allowed: &[&str]) {
    let Ok(val) = std::env::var(name) else {
        return;
    };
    let lower = val.trim().to_ascii_lowercase();
    if lower.is_empty() || allowed.contains(&lower.as_str()) {
        items.push(DiagnosticItem {
            name,
            status: CheckStatus::Pass,
            detail: format!("value={val}"),
        });
    } else {
        items.push(DiagnosticItem {
            name,
            status: CheckStatus::Warn,
            detail: format!("unrecognized value={val:?} (expected one of {allowed:?})"),
        });
    }
}

fn check_u64_env(items: &mut Vec<DiagnosticItem>, name: &'static str, max_ok: u64) {
    let Ok(val) = std::env::var(name) else {
        return;
    };
    match val.trim().parse::<u64>() {
        Ok(n) if n <= max_ok => items.push(DiagnosticItem {
            name,
            status: CheckStatus::Pass,
            detail: format!("value={n}"),
        }),
        Ok(n) => items.push(DiagnosticItem {
            name,
            status: CheckStatus::Warn,
            detail: format!("value={n} exceeds recommended ceiling {max_ok}"),
        }),
        Err(_) => items.push(DiagnosticItem {
            name,
            status: CheckStatus::Warn,
            detail: format!("invalid integer value={val:?}"),
        }),
    }
}

/// Validates active `SOLION_*` environment variables for typos and out-of-range values.
pub fn validate_env_vars() -> Vec<DiagnosticItem> {
    let mut items = Vec::new();
    check_enum_env(
        &mut items,
        "SOLION_BACKEND",
        &[
            "auto", "disp2", "sunxi", "drm", "kms", "fbdev", "fb0", "linuxfb", "headless", "memory",
        ],
    );
    check_enum_env(
        &mut items,
        "SOLION_PRESENT_MODE",
        &["direct", "direct_dmabuf", "shadow", "shadow_dirty"],
    );
    check_enum_env(
        &mut items,
        "SOLION_VSYNC",
        &[
            "auto", "on", "1", "true", "always", "off", "0", "false", "never",
        ],
    );
    check_enum_env(&mut items, "SOLION_ROTATION", &["0", "90", "180", "270"]);
    check_enum_env(
        &mut items,
        "SOLION_G2D",
        &[
            "auto", "on", "1", "true", "force", "off", "0", "false", "disable",
        ],
    );
    check_enum_env(
        &mut items,
        "SOLION_LOG",
        &[
            "off", "0", "debug", "trace", "info", "warn", "warning", "error", "err",
        ],
    );
    check_u64_env(&mut items, "SOLION_THREADS", 8);
    check_u64_env(&mut items, "SOLION_G2D_MIN_PX", 1_000_000);
    check_u64_env(&mut items, "SOLION_TOUCH_DEBOUNCE_MS", 500);
    check_u64_env(&mut items, "SOLION_TOUCH_BOUNCE_PX", 100);
    check_u64_env(&mut items, "SOLION_TOUCH_JITTER_PX", 50);
    check_u64_env(&mut items, "SOLION_KEY_DEBOUNCE_MS", 500);
    check_u64_env(&mut items, "SOLION_HOTPLUG_DEBOUNCE_MS", 2_000);
    check_u64_env(&mut items, "SOLION_STATS_INTERVAL_MS", 600_000);
    if items.is_empty() {
        items.push(DiagnosticItem {
            name: "env_vars",
            status: CheckStatus::Info,
            detail: "using built-in defaults (no SOLION_* overrides set)".into(),
        });
    }
    items
}

/// Probes display devices, DMA-BUF allocators, `/dev/input`, `/proc/self/fd`, and env vars.
pub fn probe_environment() -> EnvProbeReport {
    let mut items = Vec::new();
    let has_disp = Path::new("/dev/disp").exists();
    let has_ion = Path::new("/dev/ion").exists();
    let has_g2d = Path::new("/dev/g2d").exists();
    let has_drm = Path::new("/dev/dri/card0").exists();
    let has_fb0 = Path::new("/dev/fb0").exists();
    let mut heaps = Vec::new();
    for h in ["system", "linux,cma", "cma", "reserved"] {
        if Path::new(&format!("/dev/dma_heap/{h}")).exists() {
            heaps.push(h);
        }
    }
    items.push(DiagnosticItem {
        name: "display_nodes",
        status: CheckStatus::Info,
        detail: format!(
            "disp={has_disp} ion={has_ion} g2d={has_g2d} dma_heap={heaps:?} drm_card0={has_drm} fb0={has_fb0}"
        ),
    });
    items.push(DiagnosticItem {
        name: "compute_and_log",
        status: CheckStatus::Info,
        detail: format!(
            "simd={} worker_threads={} parallel_jobs={} g2d_node={has_g2d} log_seq={}",
            detected_simd_tier(),
            crate::parallel::worker_count(),
            crate::parallel::parallel_job_count(),
            crate::flight_log::log_sequence(),
        ),
    });
    if has_disp && has_fb0 {
        items.push(DiagnosticItem {
            name: "fb0_bypass_notice",
            status: CheckStatus::Info,
            detail: "/dev/disp present: Solion bypasses /dev/fb0; do not use fbgrab /dev/fb0"
                .into(),
        });
    }
    match verify_zero_fb0_fd() {
        Ok(fds) => items.push(DiagnosticItem {
            name: "zero_fb0_fd",
            status: CheckStatus::Pass,
            detail: format!("open_fds={fds}, fb0_fds=0"),
        }),
        Err(msg) => items.push(DiagnosticItem {
            name: "zero_fb0_fd",
            status: CheckStatus::Fail,
            detail: msg,
        }),
    }
    let (mut ev_present, mut ev_readable) = (0usize, 0usize);
    for idx in 0..64u8 {
        let p = format!("/dev/input/event{idx}");
        if Path::new(&p).exists() {
            ev_present += 1;
            if std::fs::File::open(&p).is_ok() {
                ev_readable += 1;
            }
        }
    }
    items.push(DiagnosticItem {
        name: "evdev_nodes",
        status: if ev_present > 0 && ev_readable == 0 {
            CheckStatus::Warn
        } else {
            CheckStatus::Info
        },
        detail: format!("present={ev_present} readable={ev_readable}"),
    });
    items.extend(validate_env_vars());
    let warn_count = items
        .iter()
        .filter(|i| i.status == CheckStatus::Warn)
        .count();
    let fail_count = items
        .iter()
        .filter(|i| i.status == CheckStatus::Fail)
        .count();
    EnvProbeReport {
        version: env!("CARGO_PKG_VERSION"),
        abi_version: abi_version_num(),
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        simd_tier: detected_simd_tier(),
        items,
        warn_count,
        fail_count,
    }
}

fn abi_version_num() -> u32 {
    #[cfg(feature = "capi")]
    {
        crate::capi::SOLION_ABI_VERSION
    }
    #[cfg(not(feature = "capi"))]
    {
        2
    }
}

fn push_check(items: &mut Vec<DiagnosticItem>, name: &'static str, res: Result<String, String>) {
    match res {
        Ok(detail) => items.push(DiagnosticItem {
            name,
            status: CheckStatus::Pass,
            detail,
        }),
        Err(detail) => items.push(DiagnosticItem {
            name,
            status: CheckStatus::Fail,
            detail,
        }),
    }
}

fn check_swar_blend() -> Result<String, String> {
    let c = PremulColor::from_rgba(80, 140, 220, 128);
    let mut dst = vec![PixelArgb8888(0xff20_4060); 37];
    blend_span_premul(&mut dst, c);
    let mut scalar = PixelArgb8888(0xff20_4060);
    scalar.blend_premul(c);
    if dst.iter().any(|&p| p != scalar) {
        return Err("blend_span_premul diverged from scalar blend".into());
    }
    Ok(format!("simd={} 37px exact", detected_simd_tier()))
}

fn check_compositor_modes() -> Result<String, String> {
    for mode in [PresentMode::DirectDmaBuf, PresentMode::ShadowDirty] {
        let mut comp = FrameComposer::new(
            Box::new(HeadlessDisplay::new(64, 32).map_err(|e| e.to_string())?),
            mode,
        );
        let t1 = comp
            .render_canvas(None, |cv| {
                cv.clear(PremulColor::opaque(12, 24, 36));
                DamageRegion::full(64, 32)
            })
            .map_err(|e| e.to_string())?;
        let t2 = comp
            .render_canvas(None, |_| DamageRegion::EMPTY)
            .map_err(|e| e.to_string())?;
        if !t1.presented || t2.presented || comp.flip_count() != 1 {
            return Err(format!("unexpected flip behavior in {mode:?}"));
        }
        let mut rgba = vec![0u8; 64 * 32 * 4];
        rgba[0..4].copy_from_slice(&[0xaa, 0xbb, 0xcc, 0xff]);
        let _ = comp
            .present_rgba(&rgba, 64 * 4, 64, 32, None, None)
            .map_err(|e| e.to_string())?;
        let front = comp
            .front_pixels()
            .ok_or_else(|| "missing front pixels".to_string())?;
        if front[0] != 0xffaa_bbcc {
            return Err(format!(
                "RGBA swizzle mismatch in {mode:?}: {:#x}",
                front[0]
            ));
        }
    }
    Ok("direct+shadow zero-redundant-flip and RGBA swizzle ok".into())
}

fn check_scroll_expose() -> Result<String, String> {
    let (w, h) = (16usize, 12usize);
    let orig: Vec<_> = (0..w * h)
        .map(|i| PixelArgb8888(0xff00_0000 | (i as u32 * 17)))
        .collect();
    let mut got = orig.clone();
    let mut cv = Canvas2d::new(&mut got, w, w as i32, h as i32);
    let exp = cv.scroll_rect_expose(Rect::new(2, 2, 10, 8), 1, -2);
    if exp.is_empty() || got[2 * w + 3] != orig[4 * w + 2] {
        return Err("scroll_rect_expose overlap copy mismatch".into());
    }
    Ok("diagonal scroll overlap verified".into())
}

fn check_input_debounce_and_resampler() -> Result<String, String> {
    let mut mgr = InputManager::new(
        1024,
        600,
        1.0,
        InputConfig {
            autodiscovery: false,
            ..Default::default()
        },
    );
    let tid = mgr.add_virtual_touch(0, 1023, 0, 599);
    let ev = |ms: u64, ev_type: u16, code: u16, value: i32| RawInputEvent {
        tv_sec: 1,
        tv_usec: (ms * 1000) as _,
        ev_type,
        code,
        value,
    };
    for p in [
        ev(0, 3, 0x2f, 0),
        ev(0, 3, 0x39, 1),
        ev(0, 3, 0x35, 100),
        ev(0, 3, 0x36, 100),
        ev(0, 0, 0, 0),
        ev(20, 3, 0x39, -1),
        ev(20, 0, 0, 0),
        ev(30, 3, 0x39, 2),
        ev(30, 3, 0x35, 102),
        ev(30, 3, 0x36, 99),
        ev(30, 0, 0, 0),
        ev(38, 3, 0x39, -1),
        ev(38, 0, 0, 0),
    ] {
        mgr.inject_raw(tid, p);
    }
    let evs = mgr.poll_events();
    let presses = evs
        .iter()
        .filter(|e| matches!(e, InputEvent::PointerPressed { .. }))
        .count();
    let st = mgr.stats();
    if presses != 1 || st.touch_bounces_suppressed != 1 {
        return Err(format!(
            "touch bounce failed: presses={presses} stats={st:?}"
        ));
    }

    let mut f = TouchMotionFilter::new();
    f.reset_to(100.0, 200.0, true, 1_000_000);
    for i in 1..=25u64 {
        f.update(100.0 + i as f32 * 6.0, 200.0, true, 1_000_000 + i * 10_000);
    }
    let (px, _) = f
        .predict_at(1_255_000, true, (1023.0, 599.0))
        .ok_or_else(|| "expected active prediction".to_string())?;
    let err = (px - 253.0).abs();
    if err > 0.25 {
        return Err(format!("1-Euro prediction error too high: {err:.3}px"));
    }
    let _ = KeyCode::Return;
    Ok(format!(
        "bounce_suppressed={} pred_err={err:.3}px",
        st.touch_bounces_suppressed
    ))
}

fn check_async_pipeline() -> Result<String, String> {
    let waker = CoalescingWaker::detached();
    let mut hub = DataHub::new(waker.clone());
    let (mut tx, rx) = data_pipe(0u32, Some(waker));
    let seen = Rc::new(RefCell::new(Vec::new()));
    let seen_c = seen.clone();
    hub.bind_pipe_debounced(rx, Duration::from_millis(50), move |v| {
        seen_c.borrow_mut().push(*v);
    });
    let t0 = Instant::now();
    tx.publish(1);
    let _ = hub.drain_all_at(t0);
    tx.publish(2);
    let _ = hub.drain_all_at(t0 + Duration::from_millis(10));
    tx.publish(9);
    let _ = hub.drain_all_at(t0 + Duration::from_millis(50));
    if *seen.borrow() != vec![1, 9] {
        return Err(format!("debounced hub mismatch: {:?}", *seen.borrow()));
    }
    Ok("leading+trailing DataHub debounce ok".into())
}

#[cfg(feature = "capi")]
fn check_capi_layout() -> Result<String, String> {
    use crate::capi::{SolionCConfig, SolionCInputEvent, SolionCRect, SolionCTelemetry};
    let ok = size_of::<SolionCConfig>() == 32
        && size_of::<SolionCRect>() == 16
        && size_of::<SolionCInputEvent>() == 24
        && size_of::<SolionCTelemetry>() == 56;
    if !ok {
        return Err(format!(
            "ABI layout drift: cfg={} rect={} ev={} tel={}",
            size_of::<SolionCConfig>(),
            size_of::<SolionCRect>(),
            size_of::<SolionCInputEvent>(),
            size_of::<SolionCTelemetry>()
        ));
    }
    Ok("ABI v2 struct sizes exact (32/16/24/56)".into())
}

fn check_parallel_and_flight_log() -> Result<String, String> {
    let seq_before = crate::flight_log::log_sequence();
    let seq_after = crate::flight_log::record_log(
        crate::flight_log::LogLevel::Debug,
        "doctor",
        "self-check heartbeat",
    );
    if seq_after <= seq_before {
        return Err("flight_log sequence did not advance".into());
    }
    let json = crate::flight_log::logs_to_json(1);
    if !json.contains("self-check heartbeat") {
        return Err("flight_log JSON missing entry".into());
    }
    let workers = crate::parallel::worker_count();
    if workers == 0 {
        return Err("parallel worker_count must be >= 1".into());
    }
    Ok(format!(
        "workers={workers} log_seq={seq_after} cap={}",
        crate::flight_log::FLIGHT_LOG_CAPACITY
    ))
}

/// Runs fast (`< 5 ms`) in-memory end-to-end self-checks suitable for CI and field startup.
pub fn run_self_check() -> SelfCheckReport {
    let t0 = Instant::now();
    let mut items = Vec::with_capacity(7);
    push_check(&mut items, "swar_simd_blend_exact", check_swar_blend());
    push_check(
        &mut items,
        "compositor_direct_and_shadow",
        check_compositor_modes(),
    );
    push_check(&mut items, "canvas2d_scroll_expose", check_scroll_expose());
    push_check(
        &mut items,
        "input_debounce_and_1euro",
        check_input_debounce_and_resampler(),
    );
    push_check(
        &mut items,
        "async_pipeline_debounce",
        check_async_pipeline(),
    );
    push_check(
        &mut items,
        "parallel_and_flight_log",
        check_parallel_and_flight_log(),
    );
    #[cfg(feature = "capi")]
    push_check(&mut items, "capi_abi_v2_layout", check_capi_layout());
    let passed = items.iter().all(|i| i.status != CheckStatus::Fail);
    SelfCheckReport {
        passed,
        elapsed_us: t0.elapsed().as_micros().min(u64::MAX as u128) as u64,
        items,
    }
}

/// Runs both [`probe_environment`] and [`run_self_check`].
pub fn run_doctor() -> DoctorReport {
    let env = probe_environment();
    let self_check = run_self_check();
    let passed = self_check.passed && env.fail_count == 0;
    DoctorReport {
        env,
        self_check,
        passed,
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

fn items_to_json(items: &[DiagnosticItem]) -> String {
    let mut out = String::from("[");
    for (i, it) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!(
            "{{\"name\":\"{}\",\"status\":\"{}\",\"detail\":\"{}\"}}",
            json_escape(it.name),
            it.status.as_str(),
            json_escape(&it.detail)
        ));
    }
    out.push(']');
    out
}

impl DoctorReport {
    /// Serializes the full doctor report to compact valid JSON.
    pub fn to_json(&self) -> String {
        format!(
            concat!(
                "{{\"passed\":{},\"version\":\"{}\",\"abi_version\":{},",
                "\"os\":\"{}\",\"arch\":\"{}\",\"simd_tier\":\"{}\",",
                "\"warn_count\":{},\"fail_count\":{},\"self_check_us\":{},",
                "\"env_items\":{},\"self_check_items\":{}}}\n"
            ),
            self.passed,
            self.env.version,
            self.env.abi_version,
            self.env.os,
            self.env.arch,
            self.env.simd_tier,
            self.env.warn_count,
            self.env.fail_count,
            self.self_check.elapsed_us,
            items_to_json(&self.env.items),
            items_to_json(&self.self_check.items),
        )
    }

    /// Formats a clean human-readable terminal report.
    pub fn to_human_report(&self) -> String {
        let mut out = format!(
            "Solion Doctor v{} (ABI v{}, {}/{}, simd={}) -> {}\n",
            self.env.version,
            self.env.abi_version,
            self.env.os,
            self.env.arch,
            self.env.simd_tier,
            if self.passed { "PASS" } else { "FAIL" }
        );
        out.push_str("\n[Environment]\n");
        for it in &self.env.items {
            out.push_str(&format!(
                "  [{:>4}] {:<28} {}\n",
                it.status.as_str().to_ascii_uppercase(),
                it.name,
                it.detail
            ));
        }
        out.push_str(&format!(
            "\n[Self-Check] ({} us)\n",
            self.self_check.elapsed_us
        ));
        for it in &self.self_check.items {
            out.push_str(&format!(
                "  [{:>4}] {:<28} {}\n",
                it.status.as_str().to_ascii_uppercase(),
                it.name,
                it.detail
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doctor_passes_and_budget_detects_violations() {
        let report = run_doctor();
        assert!(report.passed, "{}", report.to_human_report());
        let dj = report.to_json();
        assert!(dj.contains("\"passed\":true") && dj.contains("\"abi_version\":2"));

        let mut comp = FrameComposer::new(
            Box::new(HeadlessDisplay::new(64, 32).expect("h")),
            PresentMode::DirectDmaBuf,
        );
        let _ = comp
            .render_canvas(None, |cv| {
                cv.clear(PremulColor::opaque(1, 2, 3));
                DamageRegion::full(64, 32)
            })
            .expect("render");
        let snap = comp.telemetry_snapshot();
        let budget = TelemetryBudget::t113_60hz();
        assert!(budget.evaluate_snapshot(&snap).passed);
        let json = snap.to_json();
        let parsed = parse_telemetry_json(&json).expect("parse");
        assert_eq!(parsed.backend, "headless");
        assert_eq!(parsed.presented_frames, 1);
        assert!(budget.evaluate_json(&json).expect("eval").passed);

        let bad_json = json.replace("\"dma_sync_errors\":0", "\"dma_sync_errors\":2");
        let bad = budget.evaluate_json(&bad_json).expect("eval bad");
        assert!(!bad.passed);
        assert!(bad.violations.iter().any(|v| v.contains("dma_sync_errors")));
    }
}
