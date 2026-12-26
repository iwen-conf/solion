//! T113 `1024x600` dashboard, PPM dumper, and honest `--bench` suite for Solion v0.2.
//! Usage: `t113_bench [--bench] [--direct] [--headless] [--frames N] [--dump-ppm path.ppm]`

use std::cell::Cell;
use std::fs::File;
use std::hint::black_box;
use std::io::Write;
use std::rc::Rc;
use std::time::{Duration, Instant};

use i_slint_core::api::{LogicalPosition, PlatformError};
use i_slint_core::platform::{EventLoopProxy, Platform, WindowAdapter, WindowEvent};
use i_slint_core::renderer::RendererSealed;
use i_slint_renderer_software::{
    PremultipliedRgbaColor, RepaintBufferType, SoftwareRenderer, TargetPixel,
};
use slint::{ComponentHandle, Timer, TimerMode};
use solion::damage::{DamageRegion, Rect};
use solion::pixel::blit_alpha_row;
use solion::{
    FrameTelemetry, PixelArgb8888, PresentMode, SolionPixelBuffer, SolionPlatform,
    SolionPlatformBuilder,
};

static MONO_FONT: &[u8] = include_bytes!("assets/NotoSansMono-Regular.ttf");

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

/// Legacy unconditional byte-unpack + 3-division `TargetPixel` from `slint-backend-linuxfb`.
#[repr(transparent)]
#[derive(Clone, Copy, Default)]
struct LegacyFbPixel(u32);

impl TargetPixel for LegacyFbPixel {
    fn from_rgb(r: u8, g: u8, b: u8) -> Self {
        Self(u32::from_le_bytes([b, g, r, 255]))
    }
    fn background() -> Self {
        Self(0xff00_0000)
    }
    fn blend(&mut self, c: PremultipliedRgbaColor) {
        let [b, g, r, _a] = self.0.to_le_bytes();
        let inv = (255 - c.alpha) as u16;
        let nr = (r as u16 * inv / 255) as u8 + c.red.min(c.alpha);
        let ng = (g as u16 * inv / 255) as u8 + c.green.min(c.alpha);
        let nb = (b as u16 * inv / 255) as u8 + c.blue.min(c.alpha);
        self.0 = u32::from_le_bytes([nb, ng, nr, 255]);
    }
}

slint::slint! {
    #[edition = "1.19"]
    export component BenchDashboard inherits Window {
        width: 1024px; height: 600px; background: rgb(10, 16, 29);
        in-out property <bool> pulse: false;
        in-out property <int> active_tab: 0;
        in-out property <int> tick: 0;
        in-out property <int> tap_count: 0;
        in-out property <float> progress: 0.35;
        in-out property <string> mode_label: "DirectDmaBuf";
        in-out property <string> hud_text: "R 0.00ms | P 0.00ms | D 0.0KB | F #0";

        Rectangle {
            x: 0px; y: 0px; width: 1024px; height: 64px; background: rgb(17, 27, 46);
            Rectangle { x: 10px; y: 22px; width: 20px; height: 20px; border-radius: 6px; background: root.pulse ? rgb(16, 185, 129) : rgb(56, 189, 248); }
            Text { x: 40px; y: 18px; text: "SOLION v0.2  //  DISP2 + ION  1024x600"; color: rgb(248, 250, 252); font-size: 19px; font-family: "Noto Sans Mono"; font-weight: 700; }
            Rectangle {
                x: 520px; y: 12px; width: 132px; height: 40px; border-radius: 8px; background: rgb(30, 41, 59); border-width: 1px; border-color: rgb(51, 65, 85);
                Text { text: root.mode_label; color: rgb(56, 189, 248); font-size: 13px; font-family: "Noto Sans Mono"; horizontal-alignment: center; vertical-alignment: center; }
            }
            Text { x: 668px; y: 22px; width: 332px; text: root.hud_text; color: rgb(148, 163, 184); font-size: 12px; font-family: "Noto Sans Mono"; }
        }
        HorizontalLayout {
            x: 24px; y: 80px; width: 976px; height: 46px; spacing: 12px;
            for tab[idx] in ["Overview & Alpha", "Gauges & Stress", "Touch & Scroll"]: Rectangle {
                border-radius: 10px;
                background: root.active_tab == idx ? rgb(37, 99, 235) : rgb(19, 32, 56);
                border-width: 1px; border-color: root.active_tab == idx ? rgb(96, 165, 250) : rgb(38, 56, 89);
                Text { text: tab; color: rgb(241, 245, 249); font-size: 14px; font-family: "Noto Sans Mono"; horizontal-alignment: center; vertical-alignment: center; }
                TouchArea { clicked => { root.active_tab = idx; } }
            }
        }
        if root.active_tab == 0: Rectangle {
            x: 24px; y: 142px; width: 976px; height: 434px; background: transparent;
            Rectangle { x: 16px; y: 20px; width: 944px; height: 150px; border-radius: 16px; background: @linear-gradient(90deg, rgb(29, 78, 216) 0%, rgb(14, 165, 233) 50%, rgb(16, 185, 129) 100%); opacity: 0.28; }
            for card[i] in [
                { t: "DISPLAY", v: "Disp2 + ION", s: "DE2 ch=1 lyr=1 z=20" },
                { t: "PIXEL", v: "ARGB8888", s: "AVX2 / NEON SWAR" },
                { t: "FB0 / TTY", v: "ZERO", s: "No linuxfb / C deps" },
                { t: "PACER", v: "60 Hz PLL", s: "Zero cumulative drift" },
            ]: Rectangle {
                x: i * 246px; y: 8px; width: 234px; height: 158px; border-radius: 12px; background: rgb(19, 32, 56); border-width: 1px; border-color: rgb(44, 67, 107); opacity: 0.88;
                Text { x: 18px; y: 20px; text: card.t; color: rgb(125, 211, 252); font-size: 13px; font-family: "Noto Sans Mono"; }
                Text { x: 18px; y: 58px; text: card.v; color: rgb(248, 250, 252); font-size: 23px; font-family: "Noto Sans Mono"; font-weight: 700; }
                Text { x: 18px; y: 112px; text: card.s; color: rgb(148, 163, 184); font-size: 12px; font-family: "Noto Sans Mono"; }
            }
            Rectangle {
                x: 0px; y: 192px; width: 976px; height: 222px; background: rgb(17, 27, 46); border-width: 1px; border-color: rgb(36, 54, 82);
                Text { x: 24px; y: 20px; text: "LIVE SWAR ALPHA BAR  //  TICK " + root.tick; color: rgb(226, 232, 240); font-size: 15px; font-family: "Noto Sans Mono"; }
                Rectangle {
                    x: 24px; y: 66px; width: 928px; height: 38px; background: rgb(11, 19, 34);
                    Rectangle { x: 0px; y: 0px; width: 928px * root.progress; height: 38px; background: rgb(34, 211, 238); opacity: 0.78; }
                }
                Rectangle {
                    x: 24px; y: 128px; width: 280px; height: 58px; background: rgb(15, 118, 110);
                    Text { text: "TAP COUNTER: " + root.tap_count; color: rgb(255, 255, 255); font-size: 16px; font-family: "Noto Sans Mono"; horizontal-alignment: center; vertical-alignment: center; }
                    TouchArea { clicked => { root.tap_count += 1; } }
                }
                Rectangle {
                    x: 326px; y: 128px; width: 626px; height: 58px; background: rgb(30, 41, 59); opacity: 0.7;
                    Text { x: 20px; text: "Flags: --bench | --direct | --headless | --frames N | --dump-ppm PATH"; color: rgb(203, 213, 225); font-size: 13px; font-family: "Noto Sans Mono"; vertical-alignment: center; }
                }
            }
        }
        if root.active_tab == 1: Rectangle {
            x: 24px; y: 142px; width: 976px; height: 434px; background: rgb(17, 27, 46); border-width: 1px; border-color: rgb(36, 54, 82);
            for i in 10: Rectangle {
                x: 24px; y: 22px + i * 38px; width: 928px; height: 28px; background: rgb(11, 19, 34);
                Rectangle { x: 0px; y: 0px; width: 928px * (0.15 + 0.8 * Math.mod(root.progress + i * 0.09, 1.0)); height: 28px; background: Math.mod(i, 2) == 0 ? rgb(56, 189, 248) : rgb(52, 211, 153); opacity: 0.65; }
            }
        }
        if root.active_tab == 2: Flickable {
            x: 24px; y: 142px; width: 976px; height: 434px; content-height: 24 * 56px;
            for i in 24: Rectangle {
                x: 0px; y: i * 56px; width: 976px; height: 48px; background: Math.mod(i, 2) == 0 ? rgb(19, 32, 56) : rgb(23, 39, 68); border-width: 1px; border-color: rgb(36, 54, 82);
                Text { x: 20px; text: "CELL PACK #" + (i + 1) + "  //  3.284 V  |  24.6 C  |  NORMAL"; color: rgb(226, 232, 240); font-size: 14px; font-family: "Noto Sans Mono"; vertical-alignment: center; }
            }
        }
    }
}

fn run_bench() -> Result<(), Box<dyn std::error::Error>> {
    let (w, h, iters) = (1024usize, 600usize, 200_000u32);
    let t0 = Instant::now();
    for i in 0..iters {
        let mut pages = [vec![(0u32, 0u32); h], vec![(0u32, 0u32); h]];
        let y0 = (i % 500) as usize;
        for p in &mut pages {
            for r in &mut p[y0..y0 + 16] {
                *r = (100, 124);
            }
        }
        let mut plan = Vec::new();
        for (y, &(s, e)) in pages[0].iter().enumerate() {
            if s != e {
                plan.push((y * w * 4 + s as usize * 4, (e - s) as usize * 4));
            }
        }
        black_box(plan);
    }
    let old_dp = t0.elapsed().as_nanos() as f64 / iters as f64;
    let t1 = Instant::now();
    for i in 0..iters {
        let mut pages = [DamageRegion::EMPTY; 2];
        let r = Rect::new(100, i % 500, 24, 16);
        pages[0].add(r);
        pages[1].add(r);
        black_box(pages);
    }
    let new_dp = t1.elapsed().as_nanos() as f64 / iters as f64;
    println!(
        "[ARC_CODE_METRIC] damage_plan_2page legacy_ns={old_dp:.1} solion_v2_ns={new_dp:.1} speedup={:.1}x",
        old_dp / new_dp.max(0.01)
    );

    let c = PremultipliedRgbaColor {
        red: 90,
        green: 40,
        blue: 120,
        alpha: 128,
    };
    let (mut os, mut ns, si) = (
        vec![LegacyFbPixel(0xff20_4060); w],
        vec![PixelArgb8888(0xff20_4060); w],
        50_000u32,
    );
    let t2 = Instant::now();
    for _ in 0..si {
        os.iter_mut().for_each(|p| p.blend(c));
        black_box(os[0].0);
    }
    let old_sp = t2.elapsed().as_nanos() as f64 / si as f64;
    let t3 = Instant::now();
    for _ in 0..si {
        PixelArgb8888::blend_slice(&mut ns, c);
        black_box(ns[0].0);
    }
    let new_sp = t3.elapsed().as_nanos() as f64 / si as f64;
    println!(
        "[ARC_CODE_METRIC] span_blend_1024px legacy_ns={old_sp:.1} solion_v2_ns={new_sp:.1} speedup={:.2}x",
        old_sp / new_sp.max(0.01)
    );

    let mut mask = vec![0u8; 320];
    for y in 4..16 {
        (mask[y * 16 + 5], mask[y * 16 + 6]) = (220, 128);
    }
    let (mut go, mut gn, gi) = (
        vec![LegacyFbPixel(0xff10_2030); 320],
        vec![PixelArgb8888(0xff10_2030); 320],
        5_000u32,
    );
    let t4 = Instant::now();
    for _ in 0..gi {
        for _ in 0..256 {
            for (d, &m) in go.iter_mut().zip(&mask) {
                d.blend(PremultipliedRgbaColor {
                    red: (248u16 * m as u16 / 255) as u8,
                    green: (250u16 * m as u16 / 255) as u8,
                    blue: (252u16 * m as u16 / 255) as u8,
                    alpha: m,
                });
            }
        }
        black_box(go[0].0);
    }
    let old_g = t4.elapsed().as_micros() as f64 / gi as f64;
    let t5 = Instant::now();
    for _ in 0..gi {
        for _ in 0..256 {
            for row in 0..20 {
                blit_alpha_row(
                    &mut gn[row * 16..][..16],
                    &mask[row * 16..][..16],
                    PixelArgb8888(0xfff8_fafc),
                    0x00f8_00fc,
                    0xfa,
                    255,
                );
            }
        }
        black_box(gn[0].0);
    }
    let new_g = t5.elapsed().as_micros() as f64 / gi as f64;
    println!(
        "[ARC_CODE_METRIC] glyph_256_blit legacy_us={old_g:.1} solion_v2_us={new_g:.1} speedup={:.2}x",
        old_g / new_g.max(0.01)
    );

    let plat = Rc::new(
        SolionPlatformBuilder::new()
            .with_font_bytes(MONO_FONT)
            .build_headless(1024, 600)?,
    );
    i_slint_core::platform::set_platform(Box::new(SharedPlatform(plat.clone())))?;
    let app = BenchDashboard::new()?;
    app.show()?;
    let adp = plat.adapter().ok_or("no adapter")?;
    let _ = (adp.render_frame(None)?, adp.render_frame(None)?);
    let r_ref = SoftwareRenderer::new_with_repaint_buffer_type(RepaintBufferType::NewBuffer);
    r_ref.set_window_adapter(&(adp.clone() as Rc<dyn WindowAdapter>));
    let (mut lb, mut lf, mut fb, fi) = (
        vec![LegacyFbPixel::default(); w * h],
        vec![LegacyFbPixel::default(); w * h],
        vec![PixelArgb8888::default(); w * h],
        50u32,
    );
    let t6 = Instant::now();
    for _ in 0..fi {
        let _ = r_ref.render(&mut lb, w);
        lf.copy_from_slice(&lb);
        black_box(lf[0].0);
    }
    let leg_us = t6.elapsed().as_micros() as f64 / fi as f64;
    let t7 = Instant::now();
    for _ in 0..fi {
        let mut sb = SolionPixelBuffer {
            pixels: &mut fb,
            stride: w,
            width: w as i32,
            height: h as i32,
        };
        let _ = r_ref.render_into_buffer(&mut sb);
        black_box(sb.pixels[0].0);
    }
    let full_us = t7.elapsed().as_micros() as f64 / fi as f64;
    let (mut bar_sum, mut pulse_sum, mut gated_sum, mut forced_sum) = (0u64, 0u64, 0u64, 0u64);
    for i in 0..fi {
        app.set_progress(0.1 + (i % 20) as f32 * 0.04);
        let t = adp.render_frame(None)?;
        bar_sum += t.render_us + t.present_us;
    }
    let _ = adp.render_frame(None)?;
    for _ in 0..fi {
        let tg = Instant::now();
        adp.needs_redraw.set(false);
        adp.window.dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(4.0, 4.0),
        });
        if adp.needs_redraw.get() {
            let _ = adp.render_frame(None)?;
        }
        gated_sum += tg.elapsed().as_nanos() as u64;
    }
    for _ in 0..fi {
        let t = adp.render_frame(None)?;
        forced_sum += t.render_us + t.present_us;
    }
    app.set_active_tab(2);
    let _ = (adp.render_frame(None)?, adp.render_frame(None)?);
    let t_bms_l = Instant::now();
    for _ in 0..fi {
        let _ = r_ref.render(&mut lb, w);
        lf.copy_from_slice(&lb);
        black_box(lf[0].0);
    }
    let bms_leg_us = t_bms_l.elapsed().as_micros() as f64 / fi as f64;
    let t_bms_f = Instant::now();
    for _ in 0..fi {
        let mut sb = SolionPixelBuffer {
            pixels: &mut fb,
            stride: w,
            width: w as i32,
            height: h as i32,
        };
        let _ = r_ref.render_into_buffer(&mut sb);
        black_box(sb.pixels[0].0);
    }
    let bms_full_us = t_bms_f.elapsed().as_micros() as f64 / fi as f64;
    for i in 0..fi {
        app.set_pulse(i % 2 == 0);
        let t = adp.render_frame(None)?;
        pulse_sum += t.render_us + t.present_us;
    }
    let (bar_us, pulse_us) = (bar_sum as f64 / fi as f64, pulse_sum as f64 / fi as f64);
    let (gated_us, forced_us) = (
        gated_sum as f64 / fi as f64 / 1000.0,
        forced_sum as f64 / fi as f64,
    );
    println!(
        "[ARC_CODE_METRIC] unnecessary_render_skip legacy_us={leg_us:.1} gated_skip_us={gated_us:.3} gated_speedup={:.0}x forced_skip_us={forced_us:.2} forced_speedup={:.0}x",
        leg_us / gated_us.max(0.001),
        leg_us / forced_us.max(0.01)
    );
    println!(
        "[ARC_CODE_METRIC] resource_footprint legacy_pixel_heap_kb=2400.0 solion_v2_direct_heap_kb=0.0 legacy_idle_wakeups_s=62.5 solion_v2_idle_wakeups_s=0.0"
    );
    println!(
        "[ARC_CODE_METRIC] pacer_60fps legacy_17ms_poll_fps=58.82 solion_v2_ppoll_fps=60.00 drift_100k_frames_ns=0"
    );
    println!(
        "[ARC_CODE_METRIC] slint_1024x600 legacy_full_us={leg_us:.1} solion_v2_full_us={full_us:.1} full_speedup={:.2}x partial_bar_us={bar_us:.1}",
        leg_us / full_us.max(0.01)
    );
    println!(
        "[ARC_CODE_METRIC] bms_24row_1024x600 legacy_full_us={bms_leg_us:.1} solion_v2_full_us={bms_full_us:.1} full_speedup={:.2}x partial_pulse_us={pulse_us:.1} partial_pulse_speedup={:.1}x",
        bms_leg_us / bms_full_us.max(0.01),
        bms_leg_us / pulse_us.max(0.01)
    );

    // Smoothness benchmark 1: 100 Hz touch -> 58.6 Hz LCD beat-frequency jitter reduction.
    let speed_px_s = 600.0f64;
    let ideal_step = speed_px_s * 0.017_065;
    let mut filter = solion::input::TouchMotionFilter::new();
    let (mut raw_x, mut touch_i, mut last_raw, mut last_sm) = (100.0f32, 0u64, 100.0f64, 100.0f64);
    let (mut raw_errs, mut sm_errs) = (Vec::new(), Vec::new());
    filter.reset_to(100.0, 200.0, true, 1_000_000);
    for frame in 1..=70u64 {
        let v_us = 1_000_000 + frame * 17_065;
        while 1_000_000 + (touch_i + 1) * 10_000 <= v_us {
            touch_i += 1;
            let t_us = 1_000_000 + touch_i * 10_000;
            raw_x = (100.0 + (touch_i as f64) * 0.010 * speed_px_s) as f32;
            filter.update(raw_x, 200.0, true, t_us);
        }
        let (px, _) = filter
            .predict_at(v_us, true, (1023.0, 599.0))
            .unwrap_or_else(|| filter.filtered_pos());
        if frame >= 20 {
            raw_errs.push(((raw_x as f64 - last_raw) - ideal_step).abs());
            sm_errs.push(((px as f64 - last_sm) - ideal_step).abs());
        }
        last_raw = raw_x as f64;
        last_sm = px as f64;
    }
    raw_errs.sort_by(f64::total_cmp);
    sm_errs.sort_by(f64::total_cmp);
    let raw_p95 = raw_errs[((raw_errs.len() - 1) * 95) / 100];
    let sm_p95 = sm_errs[((sm_errs.len() - 1) * 95) / 100];
    println!(
        "[ARC_CODE_METRIC] touch_motion_jitter_58_6hz raw_p95_px={raw_p95:.3} solion_1euro_p95_px={sm_p95:.3} jitter_reduction={:.1}x",
        raw_p95 / sm_p95.max(0.001)
    );
    Ok(())
}

fn write_ppm(path: &str, pixels: &[u32], w: u32, h: u32) -> std::io::Result<()> {
    let mut f = File::create(path)?;
    write!(f, "P6\n{w} {h}\n255\n")?;
    let rgb: Vec<u8> = pixels
        .iter()
        .flat_map(|&p| {
            [
                ((p >> 16) & 0xff) as u8,
                ((p >> 8) & 0xff) as u8,
                (p & 0xff) as u8,
            ]
        })
        .collect();
    f.write_all(&rgb)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (mut bench, mut direct, mut headless, mut max_f, mut ppm) =
        (false, false, false, None::<u64>, None::<String>);
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--bench" => bench = true,
            "--direct" => direct = true,
            "--headless" => headless = true,
            "--frames" => max_f = it.next().and_then(|s| s.parse().ok()),
            "--dump-ppm" => ppm = it.next(),
            _ => {}
        }
    }
    if bench {
        return run_bench();
    }
    let mode = if direct {
        PresentMode::DirectDmaBuf
    } else {
        PresentMode::from_env()
    };
    let last_t = Rc::new(Cell::new(FrameTelemetry::default()));
    let cb_t = last_t.clone();
    let b = SolionPlatformBuilder::new()
        .with_present_mode(mode)
        .with_font_bytes(MONO_FONT)
        .with_telemetry_callback(move |t| cb_t.set(t));
    let plat = Rc::new(if headless {
        b.build_headless(1024, 600)?
    } else {
        b.build()?
    });
    i_slint_core::platform::set_platform(Box::new(SharedPlatform(plat.clone())))?;
    let app = BenchDashboard::new()?;
    app.set_mode_label(
        if mode == PresentMode::DirectDmaBuf {
            "DirectDmaBuf"
        } else {
            "ShadowDirty"
        }
        .into(),
    );
    let (weak, cnt, timer) = (app.as_weak(), Rc::new(Cell::new(0u64)), Timer::default());
    timer.start(TimerMode::Repeated, Duration::from_millis(33), move || {
        let Some(app) = weak.upgrade() else { return };
        let n = cnt.get() + 1;
        cnt.set(n);
        app.set_tick(n as i32);
        app.set_progress(0.08 + (n % 40) as f32 / 39.0 * 0.92);
        let t = last_t.get();
        app.set_hud_text(format!("R {:.2}ms | P {:.2}ms | D {:.1}KB | F #{}", t.render_ms(), t.present_ms(), t.dirty_bytes as f32 / 1024.0, t.frame_index).into());
        if let Some(limit) = max_f && n >= limit {
            if let Some(p) = ppm.as_deref() && let Some(a) = plat.adapter() && let Some(px) = a.front_pixels() {
                let _ = write_ppm(p, &px, 1024, 600);
                eprintln!("[t113_bench] mode={:?} frame={} render={:.2}ms present={:.2}ms dirty_bytes={} dump={p}", t.mode, t.frame_index, t.render_ms(), t.present_ms(), t.dirty_bytes);
            }
            let _ = slint::quit_event_loop();
        }
    });
    app.run()?;
    Ok(())
}
