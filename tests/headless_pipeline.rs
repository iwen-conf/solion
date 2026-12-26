//! Integration test: `ShadowDirty` zero-redundant-flip, phantom input, and `<= 1` LSB parity.

use std::rc::Rc;

use i_slint_core::api::{LogicalPosition, LogicalSize};
use i_slint_core::platform::{Platform, WindowAdapter, WindowEvent};
use i_slint_core::renderer::RendererSealed;
use i_slint_renderer_software::{RepaintBufferType, SoftwareRenderer};
use slint::ComponentHandle;
use solion::{
    HeadlessDisplay, PixelArgb8888, PresentMode, SolionPlatformBuilder, SolionWindowAdapter,
    last_telemetry,
};

static MONO_FONT: &[u8] = include_bytes!("../examples/assets/NotoSansMono-Regular.ttf");

slint::slint! {
    #[edition = "1.19"]
    export component ShadowScene inherits Window {
        width: 320px; height: 200px; background: rgb(13, 21, 38);
        in-out property <color> badge_color: rgb(37, 99, 235);
        in-out property <float> overlay_opacity: 0.45;
        Rectangle { x: 12px; y: 12px; width: 150px; height: 76px; background: rgb(30, 41, 59); border-width: 2px; border-color: rgb(56, 189, 248); }
        Rectangle { x: 32px; y: 28px; width: 110px; height: 44px; background: root.badge_color; opacity: root.overlay_opacity; border-width: 1px; border-color: rgba(255, 255, 255, 0.5); }
        Rectangle { x: 184px; y: 16px; width: 120px; height: 68px; border-radius: 12px; background: @linear-gradient(120deg, rgb(29, 78, 216) 0%, rgb(16, 185, 129) 100%); opacity: 0.72; }
        Rectangle { x: 184px; y: 100px; width: 120px; height: 52px; border-radius: 14px; background: rgb(14, 165, 233); opacity: 0.65; }
        Text { x: 16px; y: 118px; text: "SOLION v0.2 SHADOW DIFF"; color: rgb(248, 250, 252); font-size: 14px; font-family: "Noto Sans Mono"; }
    }
}

struct TestPlatform(Rc<SolionWindowAdapter>);
impl Platform for TestPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

fn max_diff(a: u32, b: u32) -> u8 {
    let dr = (((a >> 16) & 0xff) as i16 - ((b >> 16) & 0xff) as i16).unsigned_abs() as u8;
    let dg = (((a >> 8) & 0xff) as i16 - ((b >> 8) & 0xff) as i16).unsigned_abs() as u8;
    let db = ((a & 0xff) as i16 - (b & 0xff) as i16).unsigned_abs() as u8;
    dr.max(dg).max(db)
}

#[test]
fn shadow_dirty_zero_redundant_flip_and_pixel_parity() {
    let _ = SolionPlatformBuilder::new();
    let (w, h) = (320u32, 200u32);
    let full = (w * h * 4) as usize;
    let h_shadow = HeadlessDisplay::new(w, h).expect("h");
    assert_eq!(
        (h_shadow.sync_start_count(), h_shadow.sync_end_count()),
        (0, 0)
    );
    let shadow = SolionWindowAdapter::new(Box::new(h_shadow), PresentMode::ShadowDirty).expect("a");
    i_slint_core::platform::set_platform(Box::new(TestPlatform(shadow.clone()))).expect("plat");
    let _ = shadow.renderer.register_font_from_memory(MONO_FONT);
    shadow.window.dispatch_event(WindowEvent::Resized {
        size: LogicalSize::new(w as f32, h as f32),
    });
    shadow
        .window
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.0 });

    let app = ShadowScene::new().expect("scene");
    app.show().expect("show");

    let f1 = shadow.render_frame(None).expect("f1");
    let f2 = shadow.render_frame(None).expect("f2");
    assert!(f1.presented && f1.dirty_bytes == full && !f2.presented && f2.dirty_bytes == 0);
    shadow.needs_redraw.set(false);
    shadow.window.dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(5.0, 5.0),
    });
    assert!(!shadow.needs_redraw.get());

    app.set_badge_color(slint::Color::from_rgb_u8(239, 68, 68));
    let f3 = shadow.render_frame(None).expect("f3");
    let f4 = shadow.render_frame(None).expect("f4");
    assert!(f3.presented && f3.dirty_bytes > 0 && !f4.presented && f4.dirty_bytes == 0);
    app.set_overlay_opacity(0.82);
    let f5 = shadow.render_frame(None).expect("f5");
    app.set_badge_color(slint::Color::from_rgb_u8(239, 68, 68));
    let f6 = shadow.render_frame(None).expect("f6");
    assert!(f5.presented && f5.dirty_bytes > 0 && f5.dirty_bytes < full && !f6.presented);
    assert_eq!(shadow.flip_count(), 3);
    assert_eq!(last_telemetry().map(|t| t.frame_index), Some(6));
    let shadow_px = shadow.front_pixels().expect("shadow px");

    let ref_r = SoftwareRenderer::new_with_repaint_buffer_type(RepaintBufferType::NewBuffer);
    ref_r.set_window_adapter(&(shadow.clone() as Rc<dyn WindowAdapter>));
    let mut ref_buf = vec![PixelArgb8888::default(); (w * h) as usize];
    let _ = ref_r.render(&mut ref_buf, w as usize);
    for (i, (&got, want)) in shadow_px.iter().zip(ref_buf.iter()).enumerate() {
        let diff = max_diff(got, want.0);
        assert!(
            diff <= 1,
            "pixel {i} fast={got:#010x} ref={:#010x} diff={diff}",
            want.0
        );
    }
}
