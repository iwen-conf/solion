//! Upgrade & PR gate tests:
//! 1. Frozen C-ABI v2 struct sizes & field offsets + `solion_telemetry_json` / `solion_doctor_json`.
//! 2. Seed-pinned (`0x5011_0700`) 10,000-iteration differential property test for SIMD/SWAR & scroll.
//! 3. `InputStats` debounce counters, enriched `TelemetrySnapshot` JSON round-trip & budget gate.

use std::time::Instant;

use solion::{
    Canvas2d, DamageRegion, FrameComposer, HeadlessDisplay, HealthGrade, InputConfig, InputManager,
    PixelArgb8888, PremulColor, PresentMode, RawInputEvent, Rect, TelemetryBudget,
    blend_span_premul, parse_telemetry_json, run_doctor, verify_zero_fb0_fd,
};

fn ref_blend(dst: u32, c: PremulColor) -> u32 {
    if c.alpha == 0 {
        return dst;
    }
    if c.alpha == 255 {
        return PixelArgb8888::from_rgb_u8(c.red, c.green, c.blue).0;
    }
    let inv = (255 - c.alpha) as u32;
    let sr = c.red.min(c.alpha) as u32;
    let sg = c.green.min(c.alpha) as u32;
    let sb = c.blue.min(c.alpha) as u32;
    let ch = |v: u32| (((v & 0xff) * inv) as f32 / 255.0).round() as u32;
    0xff00_0000 | ((ch(dst >> 16) + sr) << 16) | ((ch(dst >> 8) + sg) << 8) | (ch(dst) + sb)
}

#[cfg(feature = "capi")]
#[test]
fn capi_v2_struct_sizes_and_field_offsets_frozen() {
    use core::mem::{offset_of, size_of};
    use solion::capi::*;

    assert_eq!(SOLION_ABI_VERSION, 2);
    assert_eq!(size_of::<SolionCConfig>(), 32);
    assert_eq!(offset_of!(SolionCConfig, vsync_mode), 28);
    assert_eq!(size_of::<SolionCRect>(), 16);
    assert_eq!(size_of::<SolionCInputEvent>(), 24);
    assert_eq!(offset_of!(SolionCInputEvent, x), 8);
    assert_eq!(size_of::<SolionCTelemetry>(), 56);
    assert_eq!(offset_of!(SolionCTelemetry, vsync_wait_us), 32);
    assert_eq!(offset_of!(SolionCTelemetry, dma_sync_errors), 40);
    assert_eq!(offset_of!(SolionCTelemetry, presented), 52);

    unsafe {
        let doc_need = solion_doctor_json(std::ptr::null_mut(), 0);
        assert!(doc_need > 50);
        let mut doc_buf = vec![0u8; doc_need as usize + 1];
        let doc_n = solion_doctor_json(doc_buf.as_mut_ptr(), doc_buf.len());
        assert_eq!(doc_n, doc_need);
        let doc_str = std::str::from_utf8(&doc_buf[..doc_n as usize]).expect("utf8");
        assert!(doc_str.contains("\"passed\":true") && doc_str.contains("\"abi_version\":2"));

        let cfg = SolionCConfig {
            backend: 4,
            width: 48,
            height: 24,
            ..Default::default()
        };
        let h = solion_open(&cfg);
        assert!(!h.is_null());
        let tel_need = solion_telemetry_json(h, std::ptr::null_mut(), 0);
        assert!(tel_need > 50);
        assert_eq!(solion_telemetry_json(h, doc_buf.as_mut_ptr(), 4), -1);
        let mut tel_buf = vec![0u8; tel_need as usize + 1];
        let tel_n = solion_telemetry_json(h, tel_buf.as_mut_ptr(), tel_buf.len());
        assert_eq!(tel_n, tel_need);
        let tel_str = std::str::from_utf8(&tel_buf[..tel_n as usize]).expect("utf8");
        let parsed = parse_telemetry_json(tel_str).expect("parse capi tel");
        assert_eq!(parsed.backend, "headless");
        assert_eq!(parsed.health, "healthy");

        let tag = b"capi-test";
        let msg = b"hello flight recorder";
        assert_eq!(
            solion_log_write(3, tag.as_ptr(), tag.len(), msg.as_ptr(), msg.len()),
            0
        );
        assert_eq!(
            solion_log_write(2, std::ptr::null(), 4, msg.as_ptr(), msg.len()),
            -1
        );
        let lneed = solion_logs_json(std::ptr::null_mut(), 0, 16);
        assert!(lneed > 20);
        let mut lbuf = vec![0u8; lneed as usize + 1];
        let ln = solion_logs_json(lbuf.as_mut_ptr(), lbuf.len(), 16);
        assert_eq!(ln, lneed);
        let lstr = std::str::from_utf8(&lbuf[..ln as usize]).expect("utf8 logs");
        assert!(lstr.contains("capi-test") && lstr.contains("hello flight recorder"));
        solion_close(h);
    }
}

#[test]
fn simd_swar_differential_property_10k() {
    let mut seed = 0x5011_0700_u32;
    let mut next = || {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        seed
    };

    for _ in 0..10_000 {
        let len = (next() % 35) as usize;
        let a = (next() & 0xff) as u8;
        let c = PremulColor {
            red: (next() as u8).min(a),
            green: (next() as u8).min(a),
            blue: (next() as u8).min(a),
            alpha: a,
        };
        let mut fast: Vec<PixelArgb8888> = (0..len)
            .map(|_| PixelArgb8888(0xff00_0000 | (next() & 0xff_ffff)))
            .collect();
        let expected: Vec<PixelArgb8888> = fast
            .iter()
            .map(|p| PixelArgb8888(ref_blend(p.0, c)))
            .collect();
        blend_span_premul(&mut fast, c);
        assert_eq!(fast, expected);
    }

    // Verify dirty-band RGBA/BGRA diff copy matches naive full conversion pixel-for-pixel.
    let (w, h) = (37u32, 19u32);
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for i in 0..(w * h) as usize {
        let v = next();
        rgba[i * 4..i * 4 + 4].copy_from_slice(&[v as u8, (v >> 8) as u8, (v >> 16) as u8, 0xff]);
    }
    let mut dst = vec![PixelArgb8888(0xff00_0000); (w * h) as usize];
    let (actual, bytes) =
        DamageRegion::full(w, h).diff_copy_rgba_bytes(&rgba, w as usize * 4, &mut dst, w as usize);
    assert!(!actual.is_empty() && bytes > 0);
    for (i, px) in dst.iter().enumerate() {
        let s = &rgba[i * 4..i * 4 + 4];
        assert_eq!(px.0, PixelArgb8888::from_rgb_u8(s[0], s[1], s[2]).0);
    }

    // Diagonal Canvas2d scroll_rect_expose smoke check.
    let mut buf: Vec<_> = (0..64 * 48)
        .map(|i| PixelArgb8888(0xff00_0000 | i))
        .collect();
    let orig = buf.clone();
    let mut cv = Canvas2d::new(&mut buf, 64, 64, 48);
    let exp = cv.scroll_rect_expose(Rect::new(4, 4, 40, 30), -3, 5);
    assert!(!exp.is_empty());
    assert_eq!(buf[9 * 64 + 4], orig[4 * 64 + 7]);

    // Verify SIMD blit_alpha_row (AVX2/NEON) matches scalar bit-for-bit across 5,000 random rows.
    for _ in 0..5_000 {
        let len = (next() % 73) as usize;
        let r = (next() & 0xff) as u8;
        let g = ((next() >> 8) & 0xff) as u8;
        let b = ((next() >> 16) & 0xff) as u8;
        let ta = next() % 256;
        let op = PixelArgb8888::from_rgb_u8(r, g, b);
        let rb = ((r as u32) << 16) | b as u32;
        let mut fast: Vec<PixelArgb8888> = (0..len).map(|_| PixelArgb8888(next())).collect();
        let mut expected = fast.clone();
        let mask: Vec<u8> = (0..len).map(|_| (next() & 0xff) as u8).collect();
        solion::blit_alpha_row(&mut fast, &mask, op, rb, g as u32, ta);
        for (d, &m) in expected.iter_mut().zip(&mask) {
            if m == 0 {
                continue;
            }
            let sa = if ta == 255 {
                m as u32
            } else {
                solion::div255(m as u32 * ta)
            };
            if sa == 255 {
                *d = op;
            } else if sa > 0 {
                d.0 = solion::swar_mix(d.0, rb, g as u32, sa);
            }
        }
        assert_eq!(fast, expected);
    }

    // Full-screen 1024x600 Canvas2d clear/blend + RGBA diff-copy equivalence under multi-core pool.
    let (fw, fh) = (1024u32, 600u32);
    let mut screen = vec![PixelArgb8888(0); (fw * fh) as usize];
    let mut fcv = Canvas2d::new(&mut screen, fw as usize, fw as i32, fh as i32);
    fcv.clear(PremulColor::opaque(10, 20, 30));
    let blend_c = PremulColor::from_rgba(120, 180, 240, 128);
    fcv.fill_box_clipped(
        [0, 0, fw as i32, fh as i32],
        [0, 0, fw as i32, fh as i32],
        blend_c,
    );
    let mut ref_px = PixelArgb8888::from_rgb_u8(10, 20, 30);
    ref_px.blend_premul(blend_c);
    assert!(screen.iter().all(|&p| p == ref_px));

    let mut full_rgba = vec![0u8; (fw * fh * 4) as usize];
    for (i, ch) in full_rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        *ch = [
            (i & 0xff) as u8,
            ((i >> 3) & 0xff) as u8,
            ((i >> 7) & 0xff) as u8,
            0xff,
        ];
    }
    let mut dst_full = vec![PixelArgb8888(0xff00_0000); (fw * fh) as usize];
    let (dreg, dbytes) = DamageRegion::full(fw, fh).diff_copy_rgba_bytes(
        &full_rgba,
        fw as usize * 4,
        &mut dst_full,
        fw as usize,
    );
    assert!(!dreg.is_empty() && dbytes > 0);
    for idx in [0usize, 1023, 1024 * 300 + 511, 1024 * 599 + 1023] {
        let s = &full_rgba[idx * 4..idx * 4 + 4];
        assert_eq!(
            dst_full[idx].0,
            PixelArgb8888::from_rgb_u8(s[0], s[1], s[2]).0
        );
    }
}

#[test]
fn telemetry_budget_input_counters_and_doctor_self_check() {
    let doc = run_doctor();
    assert!(doc.passed, "{}", doc.to_human_report());
    assert!(verify_zero_fb0_fd().is_ok());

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
        tv_sec: 10,
        tv_usec: (ms * 1000) as _,
        ev_type,
        code,
        value,
    };
    for p in [
        ev(0, 3, 0x2f, 0),
        ev(0, 3, 0x39, 1),
        ev(0, 3, 0x35, 200),
        ev(0, 3, 0x36, 200),
        ev(0, 0, 0, 0),
        // Stationary +/-1px jitter (filtered)
        ev(10, 3, 0x35, 201),
        ev(10, 0, 0, 0),
        ev(20, 3, 0x39, -1),
        ev(20, 0, 0, 0),
        // Contact bounce within 35ms (suppressed)
        ev(30, 3, 0x39, 2),
        ev(30, 3, 0x35, 202),
        ev(30, 3, 0x36, 201),
        ev(30, 0, 0, 0),
        ev(38, 3, 0x39, -1),
        ev(38, 0, 0, 0),
    ] {
        mgr.inject_raw(tid, p);
    }
    let _ = mgr.poll_events();
    let ist = mgr.stats();
    assert_eq!(ist.touch_bounces_suppressed, 1);
    assert_eq!(ist.touch_jitter_filtered, 1);
    assert!(ist.raw_events >= 10 && ist.emitted_events >= 2);
    let _ = Instant::now();

    let mut comp = FrameComposer::new(
        Box::new(HeadlessDisplay::new(64, 32).expect("h")),
        PresentMode::DirectDmaBuf,
    );
    comp.attach_runtime_stats(true, 2, ist);
    let _ = comp
        .render_canvas(None, |cv| {
            cv.clear(PremulColor::opaque(1, 2, 3));
            DamageRegion::full(64, 32)
        })
        .expect("render");
    let _ = comp
        .render_canvas(None, |_| DamageRegion::EMPTY)
        .expect("skip");
    let snap = comp.telemetry_snapshot();
    assert_eq!(snap.health, HealthGrade::Healthy);
    assert_eq!(snap.skip_ratio_permille, 500);
    assert_eq!(snap.vsync_transitions, 2);
    assert_eq!(snap.input.touch_bounces_suppressed, 1);
    assert!(TelemetryBudget::t113_60hz().evaluate_snapshot(&snap).passed);

    let json = snap.to_json();
    let parsed = parse_telemetry_json(&json).expect("parse");
    assert_eq!(parsed.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(parsed.skipped_frames, 1);
    let bad = json.replace("\"dma_sync_errors\":0", "\"dma_sync_errors\":3");
    let v = TelemetryBudget::t113_60hz()
        .evaluate_json(&bad)
        .expect("eval");
    assert!(!v.passed);
    assert!(v.violations.iter().any(|m| m.contains("dma_sync_errors")));
}
