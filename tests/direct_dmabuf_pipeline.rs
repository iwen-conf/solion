//! Multi-frame `DirectDmaBuf` (`SwappedBuffers`) integration test.

use std::rc::Rc;

use i_slint_core::api::PlatformError;
use i_slint_core::platform::{EventLoopProxy, Platform, WindowAdapter};
use slint::ComponentHandle;
use solion::{PresentMode, SolionPlatform, SolionPlatformBuilder};

struct SharedPlatform(Rc<SolionPlatform>);

impl Platform for SharedPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        self.0.create_window_adapter()
    }

    fn run_event_loop(&self) -> Result<(), PlatformError> {
        self.0.run_event_loop()
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        self.0.new_event_loop_proxy()
    }
}

slint::slint! {
    #[edition = "1.19"]
    export component DirectPanel inherits Window {
        width: 320px;
        height: 200px;
        background: rgb(15, 23, 42);
        in-out property <length> bar_width: 60px;

        Rectangle {
            x: 20px;
            y: 80px;
            width: 280px;
            height: 40px;
            border-radius: 8px;
            background: rgb(30, 41, 59);
        }

        Rectangle {
            x: 20px;
            y: 80px;
            width: root.bar_width;
            height: 40px;
            border-radius: 8px;
            background: rgb(56, 189, 248);
            opacity: 0.85;
        }
    }
}

#[test]
fn direct_dmabuf_partial_updates_sync_both_pages_then_skip_idle() {
    let full_bytes = 320usize * 200usize * 4usize;
    let platform = Rc::new(
        SolionPlatformBuilder::new()
            .with_present_mode(PresentMode::DirectDmaBuf)
            .build_headless(320, 200)
            .expect("build headless direct platform"),
    );

    i_slint_core::platform::set_platform(Box::new(SharedPlatform(platform.clone())))
        .expect("install platform");

    let app = DirectPanel::new().expect("create DirectPanel");
    app.show().expect("show DirectPanel");
    let adapter = platform.adapter().expect("adapter created");

    // Frame 1 & Frame 2 warm both SwappedBuffers pages.
    let f1 = adapter.render_frame(None).expect("frame 1");
    assert!(f1.presented);
    assert_eq!(f1.dirty_bytes, full_bytes);
    assert_eq!(adapter.flip_count(), 1);
    let p1 = adapter.front_pixels().expect("front pixels 1");
    assert!(p1.iter().any(|&p| p != 0xff00_0000));

    let f2 = adapter.render_frame(None).expect("frame 2");
    assert!(f2.presented);
    assert_eq!(adapter.flip_count(), 2);

    // Frame 3: widen progress bar -> partial zero-copy dirty render on back buffer.
    app.set_bar_width(220.0);
    let f3 = adapter.render_frame(None).expect("frame 3");
    assert!(f3.presented);
    assert!(
        f3.dirty_bytes > 0 && f3.dirty_bytes < full_bytes,
        "expected partial dirty render on warm page, got {} / {}",
        f3.dirty_bytes,
        full_bytes
    );
    assert_eq!(adapter.flip_count(), 3);
    let p3 = adapter.front_pixels().expect("front pixels 3");
    assert_ne!(p3, p1);

    // Frame 4: SwappedBuffers syncs previous dirty rect onto the opposite page.
    let f4 = adapter.render_frame(None).expect("frame 4");
    assert!(f4.presented);
    assert_eq!(adapter.flip_count(), 4);
    let p4 = adapter.front_pixels().expect("front pixels 4");
    assert_eq!(p4, p3);

    // Frame 5: both pages match with zero changes -> abort write, skip flip.
    let f5 = adapter.render_frame(None).expect("frame 5");
    assert!(!f5.presented);
    assert_eq!(f5.dirty_bytes, 0);
    assert_eq!(adapter.flip_count(), 4);
}
