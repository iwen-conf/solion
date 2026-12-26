//! Integration test: zero-Slint generic `FrameComposer`, `Canvas2d`, Mygo RGBA/BGRA diff upload,
//! rotated synthetic `evdev` touch injection, and C-ABI `solion_*` lifecycle.

use solion::{
    DamageRegion, FrameComposer, HeadlessDisplay, InputConfig, InputEvent, InputManager,
    PointerSource, PremulColor, PresentMode, RawInputEvent, Rect,
};

#[test]
fn universal_canvas_and_mygo_rgba_bgra_zero_redundant_flip() {
    for mode in [PresentMode::DirectDmaBuf, PresentMode::ShadowDirty] {
        let mut comp =
            FrameComposer::new(Box::new(HeadlessDisplay::new(160, 96).expect("h")), mode);
        let t1 = comp
            .render_canvas(None, |cv| {
                cv.clear(PremulColor::opaque(10, 20, 35));
                cv.fill_rect(
                    Rect::new(8, 8, 60, 32),
                    PremulColor::from_rgba(14, 165, 233, 180),
                );
                cv.draw_rounded_rect(
                    [80, 12, 148, 60],
                    [10, 10, 10, 10],
                    PremulColor::opaque(16, 185, 129),
                );
                let mask = [0u8, 128, 255, 0, 255, 255, 128, 0];
                cv.blit_alpha_mask(Rect::new(16, 60, 8, 1), &mask, 8, [255, 255, 255], 255);
                DamageRegion::full(160, 96)
            })
            .expect("render 1");
        assert!(t1.presented && comp.flip_count() == 1);

        let t2 = comp
            .render_canvas(None, |_cv| DamageRegion::EMPTY)
            .expect("render 2");
        assert!(!t2.presented && t2.dirty_bytes == 0 && comp.flip_count() == 1);

        // Mygo *image.RGBA diff upload
        let (w, h) = (160u32, 96u32);
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        for i in 0..(w * h) as usize {
            rgba[i * 4..i * 4 + 4].copy_from_slice(&[0x12, 0x34, 0x56, 0xff]);
        }
        let tr1 = comp
            .present_rgba(&rgba, w as usize * 4, w, h, None, None)
            .expect("rgba 1");
        assert!(tr1.presented && comp.flip_count() == 2);
        let tr2 = comp
            .present_rgba(&rgba, w as usize * 4, w, h, None, None)
            .expect("rgba 2");
        assert!(!tr2.presented && tr2.dirty_bytes == 0 && comp.flip_count() == 2);

        // Single-pixel Mygo BGRA DamageSurface update
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for i in 0..(w * h) as usize {
            bgra[i * 4..i * 4 + 4].copy_from_slice(&[0x56, 0x34, 0x12, 0xff]);
        }
        let off = (20 * w as usize + 40) * 4;
        bgra[off..off + 4].copy_from_slice(&[0x99, 0x77, 0x55, 0xaa]);
        let tb = comp
            .present_bgra(
                &bgra,
                w as usize * 4,
                w,
                h,
                Some(&[Rect::new(38, 18, 6, 6)]),
                None,
            )
            .expect("bgra");
        assert!(tb.presented && comp.flip_count() == 3);
        if mode == PresentMode::DirectDmaBuf {
            assert_eq!(tb.dirty_bytes, 4);
        } else {
            // Page 0 lagged behind tr1 (written to page 1), so page 0 catches up here;
            // page 1 is already at tr1 so the next 1-pixel update only copies 4 bytes.
            assert!(tb.dirty_bytes >= 4);
            let off2 = (21 * w as usize + 41) * 4;
            bgra[off2..off2 + 4].copy_from_slice(&[0x11, 0x22, 0x33, 0xff]);
            let tb2 = comp
                .present_bgra(
                    &bgra,
                    w as usize * 4,
                    w,
                    h,
                    Some(&[Rect::new(38, 18, 6, 6)]),
                    None,
                )
                .expect("bgra 2");
            assert!(tb2.presented && tb2.dirty_bytes == 8 && comp.flip_count() == 4);
        }
        let px = comp.front_pixels().expect("front");
        assert_eq!(px[20 * w as usize + 40], 0xff55_7799);
        assert_eq!(px[0], 0xff12_3456);
    }
}

#[test]
fn rotated_synthetic_evdev_touch_emits_generic_events() {
    let mut cfg = InputConfig {
        autodiscovery: false,
        rotation_deg: 90,
        ..Default::default()
    };
    cfg.swap_xy = false;
    let mut mgr = InputManager::new(100, 60, 1.0, cfg);
    let idx = mgr.add_virtual_touch(0, 99, 0, 59);
    for (ev_type, code, value) in [
        (3, 0x2f, 0),
        (3, 0x39, 1),
        (3, 0x35, 10),
        (3, 0x36, 25),
        (0, 0, 0),
        (3, 0x39, -1),
        (0, 0, 0),
    ] {
        mgr.inject_raw(
            idx,
            RawInputEvent {
                ev_type,
                code,
                value,
                ..Default::default()
            },
        );
    }
    let evs = mgr.poll_events();
    assert!(evs.iter().any(|e| matches!(
        e,
        InputEvent::PointerPressed { position, source: PointerSource::Touch, .. }
            if (position.x - 25.0).abs() < 0.01 && (position.y - 89.0).abs() < 0.01
    )));
    assert!(evs.iter().any(|e| matches!(
        e,
        InputEvent::PointerExited {
            source: PointerSource::Touch
        }
    )));
}

#[test]
fn telemetry_snapshot_stats_json_and_ppm_capture() {
    let mut comp = FrameComposer::new(
        Box::new(HeadlessDisplay::new(32, 16).expect("h")),
        PresentMode::DirectDmaBuf,
    );
    let _ = comp
        .render_canvas(None, |cv| {
            cv.clear(PremulColor::opaque(0x11, 0x22, 0x33));
            DamageRegion::full(32, 16)
        })
        .expect("render");
    let snap = comp.telemetry_snapshot();
    assert_eq!(snap.total_frames, 1);
    assert_eq!(snap.presented_frames, 1);
    assert_eq!(snap.flips, 1);
    let json = snap.to_json();
    assert!(json.contains("\"backend\":\"headless\"") && json.contains("\"p50\":"));

    let dir = std::env::temp_dir();
    let stats_p = dir.join("solion_unit_stats.json");
    let ppm_p = dir.join("solion_unit_front.ppm");
    comp.write_stats_json(&stats_p).expect("stats");
    comp.capture_front_ppm(&ppm_p).expect("ppm");
    let ppm = std::fs::read(&ppm_p).expect("read ppm");
    assert!(ppm.starts_with(b"P6\n32 16\n255\n"));
    let _ = std::fs::remove_file(&stats_p);
    let _ = std::fs::remove_file(&ppm_p);
}

#[cfg(feature = "capi")]
#[test]
fn capi_lifecycle_rgba_bgra_and_touch_injection() {
    use solion::capi::*;
    assert_eq!(solion_abi_version(), SOLION_ABI_VERSION);
    let cfg = SolionCConfig {
        backend: 4, // headless
        present_mode: 0,
        rotation_deg: 0,
        target_fps: 60,
        width: 80,
        height: 48,
        show_cursor: 0,
        swap_xy: 0,
        invert_x: 0,
        invert_y: 0,
        vsync_mode: 0,
        reserved: [0; 3],
    };
    unsafe {
        let h = solion_open(&cfg);
        assert!(!h.is_null());
        let (mut w, mut ht, mut st) = (0u32, 0u32, 0u32);
        assert_eq!(solion_dimensions(h, &mut w, &mut ht, &mut st), 0);
        assert_eq!((w, ht, st), (80, 48, 80));
        let name = std::ffi::CStr::from_ptr(solion_backend_name(h))
            .to_str()
            .expect("utf8");
        assert_eq!(name, "headless");

        let mut rgba = vec![0u8; (w * ht * 4) as usize];
        rgba[0..4].copy_from_slice(&[0xaa, 0xbb, 0xcc, 0xff]);
        let mut tel = SolionCTelemetry::default();
        assert_eq!(
            solion_present_rgba(
                h,
                rgba.as_ptr(),
                rgba.len(),
                w as usize * 4,
                w,
                ht,
                std::ptr::null(),
                0,
                &mut tel
            ),
            0
        );
        assert_eq!(tel.presented, 1);
        assert_eq!(solion_flip_count(h), 1);

        assert_eq!(
            solion_present_rgba(
                h,
                rgba.as_ptr(),
                rgba.len(),
                w as usize * 4,
                w,
                ht,
                std::ptr::null(),
                0,
                &mut tel
            ),
            0
        );
        assert_eq!(tel.presented, 0);
        assert_eq!(tel.dirty_bytes, 0);

        let mut front = vec![0u32; (w * ht) as usize];
        assert_eq!(
            solion_front_pixels_copy(h, front.as_mut_ptr(), front.len()),
            (w * ht) as i32
        );
        assert_eq!(front[0], 0xffaa_bbcc);

        assert_eq!(solion_inject_touch_test(h, 1, 15, 20), 0);
        assert_eq!(solion_inject_touch_test(h, 3, 15, 20), 0);
        let mut evs = [SolionCInputEvent::default(); 8];
        let n = solion_poll_events(h, evs.as_mut_ptr(), evs.len());
        assert!(n >= 2);
        assert!(
            evs[..n as usize]
                .iter()
                .any(|e| e.kind == 2 && e.source == 0)
        );

        let pipe = solion_pipe_create(h);
        assert!(!pipe.is_null());
        let msg = b"bms:52.3V";
        assert_eq!(solion_pipe_publish(pipe, msg.as_ptr(), msg.len(), 1), 1);
        assert_eq!(solion_pipe_publish(pipe, msg.as_ptr(), msg.len(), 1), 0);
        let mut out = [0u8; 32];
        let pn = solion_pipe_poll(pipe, out.as_mut_ptr(), out.len());
        assert_eq!(&out[..pn as usize], msg);
        solion_pipe_destroy(pipe);

        assert_eq!(solion_request_quit(h), 0);
        solion_close(h);
    }
}
