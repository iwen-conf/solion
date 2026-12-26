//! Zero-Slint benchmark demo for generic `Canvas2d` + Mygo RGBA/BGRA diff-present paths.

use std::time::Instant;

use solion::{DamageRegion, FrameComposer, HeadlessDisplay, PremulColor, PresentMode, Rect};

fn median_us(mut f: impl FnMut(), iters: usize) -> f64 {
    for _ in 0..5 {
        f();
    }
    let mut xs = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t = Instant::now();
        f();
        xs.push(t.elapsed().as_nanos() as f64 / 1000.0);
    }
    xs.sort_by(f64::total_cmp);
    xs[iters / 2]
}

fn main() {
    let (w, h) = (1024u32, 600u32);
    let bench = std::env::args().any(|a| a == "--bench");
    let iters = if bench { 40 } else { 1 };
    let mut comp = FrameComposer::new(
        Box::new(HeadlessDisplay::new(w, h).expect("headless")),
        PresentMode::DirectDmaBuf,
    );

    let full_cv_us = median_us(
        || {
            let _ = comp.render_canvas(None, |cv| {
                cv.clear(PremulColor::opaque(10, 18, 38));
                cv.draw_rounded_rect(
                    [24, 24, 1000, 110],
                    [12, 12, 12, 12],
                    PremulColor::opaque(22, 34, 62),
                );
                cv.fill_rect(
                    Rect::new(40, 140, 944, 420),
                    PremulColor::from_rgba(14, 165, 233, 96),
                );
                DamageRegion::full(w, h)
            });
        },
        iters,
    );

    let mut rgba = vec![0u8; (w * h * 4) as usize];
    let mut bgra = vec![0u8; (w * h * 4) as usize];
    for y in 0..h as usize {
        for x in 0..w as usize {
            let (r, g, b) = ((x & 0xff) as u8, (y & 0xff) as u8, 0x40u8);
            let i = (y * w as usize + x) * 4;
            rgba[i..i + 4].copy_from_slice(&[r, g, b, 0xff]);
            bgra[i..i + 4].copy_from_slice(&[b, g, r, 0xff]);
        }
    }
    let _ = comp.present_rgba(&rgba, w as usize * 4, w, h, None, None);

    let skip_rgba_us = median_us(
        || {
            let _ = comp.present_rgba(&rgba, w as usize * 4, w, h, None, None);
        },
        iters,
    );

    let hud_rect = [Rect::new(60, 40, 240, 40)];
    let mut tick = 0u8;
    let partial_rgba_us = median_us(
        || {
            tick = tick.wrapping_add(1);
            for y in 40..80 {
                let off = (y * w as usize + 60) * 4;
                rgba[off] = tick;
                rgba[off + 1] = tick.wrapping_add(40);
                rgba[off + 2] = 0xc0;
                rgba[off + 3] = 0xff;
            }
            let _ = comp.present_rgba(&rgba, w as usize * 4, w, h, Some(&hud_rect), None);
        },
        iters,
    );

    let _ = comp.present_bgra(&bgra, w as usize * 4, w, h, None, None);
    let partial_bgra_us = median_us(
        || {
            tick = tick.wrapping_add(1);
            for y in 40..80 {
                let off = (y * w as usize + 60) * 4;
                bgra[off] = 0xc0;
                bgra[off + 1] = tick.wrapping_add(40);
                bgra[off + 2] = tick;
                bgra[off + 3] = 0xff;
            }
            let _ = comp.present_bgra(&bgra, w as usize * 4, w, h, Some(&hud_rect), None);
        },
        iters,
    );

    let (mut pipe_tx, mut pipe_rx) = solion::data_pipe(0u64, None);
    let mut seq = 0u64;
    let pipe_poll_ns = median_us(
        || {
            seq = seq.wrapping_add(1);
            pipe_tx.publish(seq);
            std::hint::black_box(pipe_rx.poll());
        },
        iters.max(200),
    ) * 1000.0;

    // Smoothness benchmark 2: full Canvas2d viewport redraw vs in-place scroll_rect_expose + 8px strip.
    let vp = Rect::new(24, 142, 976, 434);
    let mut scroll_buf = vec![solion::PixelArgb8888(0xff10_2030); (w * h) as usize];
    let full_scroll_us = median_us(
        || {
            let mut cv = solion::Canvas2d::new(&mut scroll_buf, w as usize, w as i32, h as i32);
            for row in 0..9 {
                cv.fill_rect(
                    Rect::new(24, 142 + row * 48, 976, 40),
                    PremulColor::from_rgba(24, 48, 84, 220),
                );
            }
            std::hint::black_box(scroll_buf[142 * w as usize + 24].0);
        },
        iters,
    );
    let fast_scroll_us = median_us(
        || {
            let mut cv = solion::Canvas2d::new(&mut scroll_buf, w as usize, w as i32, h as i32);
            let exp = cv.scroll_rect_expose(vp, 0, -8);
            for &r in exp.as_slice() {
                cv.fill_rect(r, PremulColor::from_rgba(24, 48, 84, 220));
            }
            std::hint::black_box(scroll_buf[142 * w as usize + 24].0);
        },
        iters,
    );

    println!("universal_mygo_demo (1024x600, DirectDmaBuf, zero-Slint):");
    println!("  canvas2d_full_us      : {full_cv_us:.1}");
    println!("  mygo_rgba_skip_us     : {skip_rgba_us:.1}");
    println!("  mygo_rgba_hud_diff_us : {partial_rgba_us:.1}");
    println!("  mygo_bgra_hud_diff_us : {partial_bgra_us:.1}");
    println!("  datapipe_pub_poll_ns  : {pipe_poll_ns:.1}");
    println!(
        "  scroll_976x434_us     : full={full_scroll_us:.1} fast={fast_scroll_us:.1} speedup={:.2}x",
        full_scroll_us / fast_scroll_us.max(0.01)
    );
}
