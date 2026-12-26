//! Upgrade contract gate for Slint `=1.19.1` -> future `1.20+` upgrades.
//! Guards partial dirty invalidation, static frame skipping, rotated touch bounce suppression,
//! and the T113 60 Hz telemetry budget.

use std::rc::Rc;

use i_slint_core::api::LogicalSize;
use i_slint_core::platform::{Platform, WindowAdapter, WindowEvent};
use i_slint_core::renderer::RendererSealed;
use slint::ComponentHandle;
use solion::{
    HeadlessDisplay, InputConfig, InputManager, PresentMode, RawInputEvent, SolionWindowAdapter,
    TelemetryBudget,
};

static MONO_FONT: &[u8] = include_bytes!("../examples/assets/NotoSansMono-Regular.ttf");

slint::slint! {
    #[edition = "1.19"]
    export component UpgradeContractScene inherits Window {
        width: 320px; height: 200px; background: rgb(12, 18, 32);
        in-out property <bool> led_on: false;
        in-out property <int> tap_count: 0;
        Rectangle { x: 16px; y: 16px; width: 24px; height: 24px; background: root.led_on ? rgb(16, 185, 129) : rgb(51, 65, 85); }
        Rectangle {
            x: 80px; y: 80px; width: 120px; height: 60px; background: rgb(37, 99, 235);
            Text { text: "TAPS: " + root.tap_count; color: rgb(255, 255, 255); font-size: 14px; font-family: "Noto Sans Mono"; horizontal-alignment: center; vertical-alignment: center; }
            TouchArea { clicked => { root.tap_count += 1; } }
        }
    }
}

struct ContractPlatform(Rc<SolionWindowAdapter>);
impl Platform for ContractPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

#[test]
fn slint_upgrade_contract_skip_partial_dirty_bounce_and_budget() {
    let (w, h) = (320u32, 200u32);
    let full_bytes = (w * h * 4) as usize;
    let adapter = SolionWindowAdapter::new(
        Box::new(HeadlessDisplay::new(w, h).expect("headless")),
        PresentMode::DirectDmaBuf,
    )
    .expect("adapter");
    i_slint_core::platform::set_platform(Box::new(ContractPlatform(adapter.clone())))
        .expect("set_platform");
    let _ = adapter.renderer.register_font_from_memory(MONO_FONT);
    adapter.window.dispatch_event(WindowEvent::Resized {
        size: LogicalSize::new(w as f32, h as f32),
    });
    adapter
        .window
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.0 });

    let app = UpgradeContractScene::new().expect("scene");
    app.show().expect("show");

    // 1. Initial frame flips; idle duplicate frame skips completely.
    let f1 = adapter.render_frame(None).expect("f1");
    let f2 = adapter.render_frame(None).expect("f2");
    assert!(f1.presented && !f2.presented && adapter.flip_count() == 1);

    // 2. Small LED toggle must NOT trigger full-window invalidation (< 1/6 screen).
    app.set_led_on(true);
    let f3 = adapter.render_frame(None).expect("f3");
    assert!(f3.presented && f3.dirty_bytes > 0 && f3.dirty_bytes < full_bytes / 6);

    // 3. Touch tap + 10ms same-spot contact bounce counts as exactly 1 click.
    let mut mgr = InputManager::new(
        w,
        h,
        1.0,
        InputConfig {
            autodiscovery: false,
            ..Default::default()
        },
    );
    let tid = mgr.add_virtual_touch(0, (w - 1) as i32, 0, (h - 1) as i32);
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
        ev(0, 3, 0x35, 140),
        ev(0, 3, 0x36, 110),
        ev(0, 0, 0, 0),
        ev(20, 3, 0x39, -1),
        ev(20, 0, 0, 0),
        // Bounce 10ms later at (142, 109) must be suppressed.
        ev(30, 3, 0x39, 2),
        ev(30, 3, 0x35, 142),
        ev(30, 3, 0x36, 109),
        ev(30, 0, 0, 0),
        ev(38, 3, 0x39, -1),
        ev(38, 0, 0, 0),
    ] {
        mgr.inject_raw(tid, p);
    }
    for e in mgr.poll_events() {
        adapter.window.dispatch_event(e.into_slint());
    }
    assert_eq!(app.get_tap_count(), 1);
    assert_eq!(mgr.stats().touch_bounces_suppressed, 1);

    // 4. Snapshot stays inside T113 60 Hz telemetry budget.
    let mut snap = adapter.telemetry_snapshot();
    snap.input = mgr.stats();
    let verdict = TelemetryBudget::t113_60hz().evaluate_snapshot(&snap);
    assert!(
        verdict.passed,
        "budget violations: {:?}",
        verdict.violations
    );
}
