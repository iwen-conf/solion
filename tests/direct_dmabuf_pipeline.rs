//! Integration test: default `DirectDmaBuf` zero-copy delta sync, rounded rects & `<= 1` LSB parity.

use std::rc::Rc;

use i_slint_core::api::LogicalSize;
use i_slint_core::platform::{Platform, WindowAdapter, WindowEvent};
use i_slint_core::renderer::RendererSealed;
use i_slint_renderer_software::{RepaintBufferType, SoftwareRenderer};
use slint::ComponentHandle;
use solion::{HeadlessDisplay, PixelArgb8888, PresentMode, SolionWindowAdapter};

static MONO_FONT: &[u8] = include_bytes!("../examples/assets/NotoSansMono-Regular.ttf");

slint::slint! {
    #[edition = "1.19"]
    export component DirectScene inherits Window {
        width: 320px; height: 200px; background: rgb(13, 21, 38);
        in-out property <color> badge_color: rgb(37, 99, 235);
        in-out property <float> overlay_opacity: 0.45;
        Rectangle { x: 12px; y: 12px; width: 150px; height: 76px; background: rgb(30, 41, 59); border-width: 2px; border-color: rgb(56, 189, 248); }
        Rectangle { x: 32px; y: 28px; width: 110px; height: 44px; background: root.badge_color; opacity: root.overlay_opacity; border-width: 1px; border-color: rgba(255, 255, 255, 0.5); }
        Rectangle { x: 184px; y: 100px; width: 120px; height: 52px; border-radius: 14px; background: rgb(14, 165, 233); opacity: 0.65; }
        Text { x: 16px; y: 118px; text: "SOLION v0.2 DIRECT SYNC"; color: rgb(248, 250, 252); font-size: 14px; font-family: "Noto Sans Mono"; }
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
fn direct_dmabuf_delta_sync_zero_redundant_flip_and_pixel_parity() {
    assert_eq!(PresentMode::default(), PresentMode::DirectDmaBuf);
    let (w, h) = (320u32, 200u32);
    let full = (w * h * 4) as usize;
    let direct = SolionWindowAdapter::new(
        Box::new(HeadlessDisplay::new(w, h).expect("h")),
        PresentMode::default(),
    )
    .expect("d");
    i_slint_core::platform::set_platform(Box::new(TestPlatform(direct.clone()))).expect("plat");
    let _ = direct.renderer.register_font_from_memory(MONO_FONT);
    direct.window.dispatch_event(WindowEvent::Resized {
        size: LogicalSize::new(w as f32, h as f32),
    });
    direct
        .window
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.0 });

    let app = DirectScene::new().expect("scene");
    app.show().expect("show");

    let d1 = direct.render_frame(None).expect("d1");
    let d2 = direct.render_frame(None).expect("d2");
    assert!(d1.presented && d1.dirty_bytes == full && !d2.presented && d2.dirty_bytes == 0);
    app.set_badge_color(slint::Color::from_rgb_u8(16, 185, 129));
    let d3 = direct.render_frame(None).expect("d3");
    let d4 = direct.render_frame(None).expect("d4");
    assert!(
        d3.presented
            && d3.dirty_bytes > 0
            && d3.dirty_bytes < full
            && !d4.presented
            && d4.dirty_bytes == 0
    );
    app.set_overlay_opacity(0.55);
    let d5 = direct.render_frame(None).expect("d5");
    app.set_overlay_opacity(0.55);
    let d6 = direct.render_frame(None).expect("d6");
    assert!(d5.presented && d5.dirty_bytes > 0 && d5.dirty_bytes < full && !d6.presented);
    assert_eq!(direct.flip_count(), 3);
    let direct_px = direct.front_pixels().expect("direct px");

    let ref_r = SoftwareRenderer::new_with_repaint_buffer_type(RepaintBufferType::NewBuffer);
    ref_r.set_window_adapter(&(direct.clone() as Rc<dyn WindowAdapter>));
    let mut ref_buf = vec![PixelArgb8888::default(); (w * h) as usize];
    let _ = ref_r.render(&mut ref_buf, w as usize);
    for (i, (&got, want)) in direct_px.iter().zip(ref_buf.iter()).enumerate() {
        let diff = max_diff(got, want.0);
        assert!(
            diff <= 1,
            "pixel {i} ({},{}) fast={got:#010x} ref={:#010x} diff={diff}",
            i as u32 % w,
            i as u32 / w,
            want.0
        );
    }
}
