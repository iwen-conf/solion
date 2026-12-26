//! End-to-end headless pipeline test comparing `ShadowDirty` and `DirectDmaBuf`.

use std::rc::Rc;

use i_slint_core::api::LogicalSize;
use i_slint_core::platform::{Platform, WindowAdapter, WindowEvent};
use i_slint_core::renderer::RendererSealed;
use i_slint_renderer_software::SoftwareRenderer;
use slint::ComponentHandle;
use solion::{
    HeadlessDisplay, PixelArgb8888, PresentMode, SolionPlatformBuilder, SolionWindowAdapter,
};

slint::slint! {
    #[edition = "1.19"]
    export component BenchPanel inherits Window {
        width: 320px;
        height: 200px;
        background: rgb(13, 21, 38);
        in-out property <color> badge_color: rgb(37, 99, 235);
        in-out property <float> overlay_opacity: 0.45;

        Rectangle {
            x: 16px;
            y: 16px;
            width: 140px;
            height: 80px;
            border-radius: 12px;
            background: rgb(30, 41, 59);
        }

        Rectangle {
            x: 40px;
            y: 36px;
            width: 100px;
            height: 44px;
            border-radius: 8px;
            background: root.badge_color;
            opacity: root.overlay_opacity;
        }

        Rectangle {
            x: 200px;
            y: 110px;
            width: 96px;
            height: 64px;
            border-radius: 10px;
            background: rgb(16, 185, 129);
            opacity: 0.65;
        }
    }
}

struct TestPlatform {
    adapter: Rc<SolionWindowAdapter>,
}

impl Platform for TestPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.adapter.clone())
    }
}

fn render_reference_frame(renderer: &SoftwareRenderer, w: u32, h: u32) -> Vec<u32> {
    let mut buf = vec![PixelArgb8888::default(); (w * h) as usize];
    renderer.set_repaint_buffer_type(i_slint_renderer_software::RepaintBufferType::NewBuffer);
    let _ = renderer.render(&mut buf[..], w as usize);
    buf.into_iter().map(PixelArgb8888::as_u32).collect()
}

#[test]
fn shadow_dirty_partial_update_idle_skip_and_direct_parity() {
    let _ = SolionPlatformBuilder::new();
    let (w, h) = (320u32, 200u32);
    let full_bytes = (w * h * 4) as usize;

    let shadow_surface = Box::new(HeadlessDisplay::new(w, h).expect("shadow surface"));
    let shadow_adapter =
        SolionWindowAdapter::new(shadow_surface, PresentMode::ShadowDirty).expect("shadow adapter");

    i_slint_core::platform::set_platform(Box::new(TestPlatform {
        adapter: shadow_adapter.clone(),
    }))
    .expect("set test platform");

    shadow_adapter.window.dispatch_event(WindowEvent::Resized {
        size: LogicalSize::new(w as f32, h as f32),
    });
    shadow_adapter
        .window
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.0 });

    let app = BenchPanel::new().expect("create component");
    app.show().expect("show component");

    // Frame 1 & Frame 2 warm both display pages with the initial frame.
    let f1 = shadow_adapter.render_frame(None).expect("frame 1");
    assert!(f1.presented);
    assert_eq!(f1.dirty_bytes, full_bytes);
    assert_eq!(shadow_adapter.flip_count(), 1);
    let f1_pixels = shadow_adapter.front_pixels().expect("front pixels f1");
    assert!(f1_pixels.iter().any(|&p| p != 0xff00_0000));

    let f2 = shadow_adapter.render_frame(None).expect("frame 2");
    assert!(f2.presented);
    assert_eq!(f2.dirty_bytes, full_bytes);
    assert_eq!(shadow_adapter.flip_count(), 2);

    // Frame 3: small badge color change -> partial dirty copy strictly smaller than full frame.
    app.set_badge_color(slint::Color::from_rgb_u8(239, 68, 68));
    let f3 = shadow_adapter.render_frame(None).expect("frame 3");
    assert!(f3.presented);
    assert!(
        f3.dirty_bytes > 0 && f3.dirty_bytes < full_bytes,
        "expected partial copy on warm page, got {} / {}",
        f3.dirty_bytes,
        full_bytes
    );
    assert_eq!(shadow_adapter.flip_count(), 3);
    let f3_pixels = shadow_adapter.front_pixels().expect("front pixels f3");
    assert_ne!(f3_pixels, f1_pixels);

    // Frame 4: syncs the same small dirty rect to the opposite page.
    let f4 = shadow_adapter.render_frame(None).expect("frame 4");
    assert!(f4.presented);
    assert_eq!(f4.dirty_bytes, f3.dirty_bytes);
    assert_eq!(shadow_adapter.flip_count(), 4);

    // Frame 5: both pages synchronized and nothing changed -> zero copy, zero flip.
    let f5 = shadow_adapter.render_frame(None).expect("frame 5");
    assert!(!f5.presented);
    assert_eq!(f5.dirty_bytes, 0);
    assert_eq!(shadow_adapter.flip_count(), 4);

    // Verify full pixel-for-pixel parity against DirectDmaBuf & fresh NewBuffer render.
    let direct_surface = Box::new(HeadlessDisplay::new(w, h).expect("direct surface"));
    let direct_adapter = SolionWindowAdapter::new(direct_surface, PresentMode::DirectDmaBuf)
        .expect("direct adapter");
    direct_adapter
        .renderer
        .set_window_adapter(&(shadow_adapter.clone() as Rc<dyn WindowAdapter>));
    let d1 = direct_adapter.render_frame(None).expect("direct frame 1");
    assert!(d1.presented);
    let direct_pixels = direct_adapter.front_pixels().expect("direct pixels");
    assert_eq!(f3_pixels, direct_pixels);

    // Frame 2 syncs SwappedBuffers prev_frame_dirty; frame 3 skips flip cleanly.
    let _d2 = direct_adapter.render_frame(None).expect("direct frame 2");
    let d3 = direct_adapter.render_frame(None).expect("direct frame 3");
    assert!(!d3.presented);
    assert_eq!(d3.dirty_bytes, 0);

    let ref_pixels = render_reference_frame(&direct_adapter.renderer, w, h);
    assert_eq!(direct_pixels, ref_pixels);
}
