//! Interactive 1024x600 Allwinner T113 dashboard & frame-timing benchmark for Solion.
//!
//! Usage:
//!   t113_bench [--direct] [--headless] [--frames N] [--dump-ppm path.ppm]

use std::cell::Cell;
use std::fs::File;
use std::io::Write;
use std::rc::Rc;
use std::time::Duration;

use i_slint_core::api::PlatformError;
use i_slint_core::platform::{EventLoopProxy, Platform, WindowAdapter};
use slint::{ComponentHandle, Timer, TimerMode};
use solion::{FrameTelemetry, PresentMode, SolionPlatform, SolionPlatformBuilder};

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

slint::slint! {
    #[edition = "1.19"]
    export component BenchDashboard inherits Window {
        width: 1024px;
        height: 600px;
        background: rgb(10, 16, 29);

        in-out property <int> active_tab: 0;
        in-out property <int> tick: 0;
        in-out property <int> tap_count: 0;
        in-out property <float> progress: 0.35;
        in-out property <string> mode_label: "ShadowDirty";
        in-out property <string> render_ms_text: "0.00 ms";
        in-out property <string> present_ms_text: "0.00 ms";
        in-out property <string> dirty_kb_text: "0.0 KB";
        in-out property <string> frame_count_text: "0";

        // Header bar with live telemetry HUD
        Rectangle {
            x: 0px;
            y: 0px;
            width: 1024px;
            height: 68px;
            background: rgb(17, 27, 46);

            Text {
                x: 24px;
                y: 16px;
                text: "SOLION  //  SUNXI DISP2 + ION  1024x600";
                color: rgb(248, 250, 252);
                font-size: 20px;
                font-family: "Noto Sans Mono";
                font-weight: 700;
            }

            Rectangle {
                x: 560px;
                y: 14px;
                width: 136px;
                height: 40px;
                border-radius: 8px;
                background: rgb(30, 41, 59);
                border-width: 1px;
                border-color: rgb(51, 65, 85);
                Text {
                    text: root.mode_label;
                    color: rgb(56, 189, 248);
                    font-size: 13px;
                    font-family: "Noto Sans Mono";
                    horizontal-alignment: center;
                    vertical-alignment: center;
                }
            }

            Text {
                x: 712px;
                y: 14px;
                width: 288px;
                text: "R " + root.render_ms_text + "  |  P " + root.present_ms_text + "\nD " + root.dirty_kb_text + "  |  F #" + root.frame_count_text;
                color: rgb(148, 163, 184);
                font-size: 13px;
                font-family: "Noto Sans Mono";
            }
        }

        // Tab strip
        HorizontalLayout {
            x: 24px;
            y: 84px;
            width: 976px;
            height: 48px;
            spacing: 12px;

            for tab_info[idx] in ["Overview & Alpha", "Gauges & Stress", "Touch & Scroll"]: Rectangle {
                border-radius: 10px;
                background: root.active_tab == idx ? rgb(37, 99, 235) : rgb(19, 32, 56);
                border-width: 1px;
                border-color: root.active_tab == idx ? rgb(96, 165, 250) : rgb(38, 56, 89);

                Text {
                    text: tab_info;
                    color: root.active_tab == idx ? rgb(255, 255, 255) : rgb(203, 213, 225);
                    font-size: 15px;
                    font-family: "Noto Sans Mono";
                    horizontal-alignment: center;
                    vertical-alignment: center;
                }

                TouchArea {
                    clicked => { root.active_tab = idx; }
                }
            }
        }

        // Tab 0: Overview & translucent SWAR alpha cards
        if root.active_tab == 0: Rectangle {
            x: 24px;
            y: 148px;
            width: 976px;
            height: 428px;
            background: transparent;

            // Back accent plate to exercise SWAR alpha blending
            Rectangle {
                x: 18px;
                y: 28px;
                width: 940px;
                height: 152px;
                border-radius: 18px;
                background: @linear-gradient(90deg, rgb(29, 78, 216) 0%, rgb(14, 165, 233) 50%, rgb(16, 185, 129) 100%);
                opacity: 0.28;
            }

            for card[i] in [
                { title: "DISPLAY PATH", value: "Disp2 + ION", sub: "DE2 ch=1 lyr=1 z=20" },
                { title: "PIXEL FORMAT", value: "ARGB8888", sub: "SWAR RB + div255" },
                { title: "FB0 / TTY", value: "ZERO", sub: "No linuxfb, no C deps" },
                { title: "FRAME PULSE", value: "60 Hz", sub: "Zero-spin poll loop" },
            ]: Rectangle {
                x: i * 246px;
                y: 12px;
                width: 234px;
                height: 160px;
                border-radius: 14px;
                background: rgb(19, 32, 56);
                border-width: 1px;
                border-color: rgb(44, 67, 107);
                opacity: 0.88;

                Text {
                    x: 18px;
                    y: 20px;
                    text: card.title;
                    color: rgb(125, 211, 252);
                    font-size: 13px;
                    font-family: "Noto Sans Mono";
                }
                Text {
                    x: 18px;
                    y: 58px;
                    text: card.value;
                    color: rgb(248, 250, 252);
                    font-size: 24px;
                    font-family: "Noto Sans Mono";
                    font-weight: 700;
                }
                Text {
                    x: 18px;
                    y: 112px;
                    text: card.sub;
                    color: rgb(148, 163, 184);
                    font-size: 12px;
                    font-family: "Noto Sans Mono";
                }
            }

            // Animated alpha progress panel
            Rectangle {
                x: 0px;
                y: 196px;
                width: 976px;
                height: 212px;
                border-radius: 14px;
                background: rgb(17, 27, 46);
                border-width: 1px;
                border-color: rgb(36, 54, 82);

                Text {
                    x: 24px;
                    y: 20px;
                    text: "LIVE SWAR ALPHA BAR  //  TICK " + root.tick;
                    color: rgb(226, 232, 240);
                    font-size: 15px;
                    font-family: "Noto Sans Mono";
                }

                Rectangle {
                    x: 24px;
                    y: 66px;
                    width: 928px;
                    height: 36px;
                    border-radius: 10px;
                    background: rgb(11, 19, 34);

                    Rectangle {
                        x: 0px;
                        y: 0px;
                        width: 928px * root.progress;
                        height: 36px;
                        border-radius: 10px;
                        background: rgb(34, 211, 238);
                        opacity: 0.78;
                    }
                }

                Rectangle {
                    x: 24px;
                    y: 124px;
                    width: 280px;
                    height: 58px;
                    border-radius: 10px;
                    background: rgb(15, 118, 110);
                    Text {
                        text: "TAP COUNTER: " + root.tap_count;
                        color: rgb(255, 255, 255);
                        font-size: 16px;
                        font-family: "Noto Sans Mono";
                        horizontal-alignment: center;
                        vertical-alignment: center;
                    }
                    TouchArea {
                        clicked => { root.tap_count += 1; }
                    }
                }

                Rectangle {
                    x: 326px;
                    y: 124px;
                    width: 626px;
                    height: 58px;
                    border-radius: 10px;
                    background: rgb(30, 41, 59);
                    opacity: 0.7;
                    Text {
                        x: 20px;
                        text: "Compare modes:  --direct (Zero-Copy SwappedBuffers)  vs  default (ShadowDirty)";
                        color: rgb(203, 213, 225);
                        font-size: 13px;
                        font-family: "Noto Sans Mono";
                        vertical-alignment: center;
                    }
                }
            }
        }

        // Tab 1: Layered alpha bars stress test
        if root.active_tab == 1: Rectangle {
            x: 24px;
            y: 148px;
            width: 976px;
            height: 428px;
            border-radius: 14px;
            background: rgb(17, 27, 46);
            border-width: 1px;
            border-color: rgb(36, 54, 82);

            for row_idx in 10: Rectangle {
                x: 24px;
                y: 22px + row_idx * 38px;
                width: 928px;
                height: 28px;
                border-radius: 6px;
                background: rgb(11, 19, 34);

                Rectangle {
                    x: 0px;
                    y: 0px;
                    width: 928px * (0.15 + 0.8 * Math.mod(root.progress + row_idx * 0.09, 1.0));
                    height: 28px;
                    border-radius: 6px;
                    background: Math.mod(row_idx, 2) == 0 ? rgb(56, 189, 248) : rgb(52, 211, 153);
                    opacity: 0.65;
                }
            }
        }

        // Tab 2: Touch & scrollable rows
        if root.active_tab == 2: Flickable {
            x: 24px;
            y: 148px;
            width: 976px;
            height: 428px;
            content-height: 24 * 56px;

            for i in 24: Rectangle {
                x: 0px;
                y: i * 56px;
                width: 976px;
                height: 48px;
                border-radius: 8px;
                background: Math.mod(i, 2) == 0 ? rgb(19, 32, 56) : rgb(23, 39, 68);
                border-width: 1px;
                border-color: rgb(36, 54, 82);

                Text {
                    x: 20px;
                    text: "CELL PACK #" + (i + 1) + "  //  3.284 V  |  24.6 C  |  NORMAL";
                    color: rgb(226, 232, 240);
                    font-size: 14px;
                    font-family: "Noto Sans Mono";
                    vertical-alignment: center;
                }
            }
        }
    }
}

struct CliArgs {
    direct: bool,
    headless: bool,
    max_frames: Option<u64>,
    dump_ppm: Option<String>,
}

fn parse_args() -> CliArgs {
    let mut args = CliArgs {
        direct: false,
        headless: false,
        max_frames: None,
        dump_ppm: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--direct" => args.direct = true,
            "--headless" => args.headless = true,
            "--frames" => {
                args.max_frames = it.next().and_then(|s| s.parse().ok());
            }
            "--dump-ppm" => {
                args.dump_ppm = it.next();
            }
            _ => {}
        }
    }
    args
}

fn write_ppm(path: &str, pixels: &[u32], width: u32, height: u32) -> std::io::Result<()> {
    let mut file = File::create(path)?;
    write!(file, "P6\n{width} {height}\n255\n")?;
    let mut rgb = Vec::with_capacity((width as usize) * (height as usize) * 3);
    for &px in pixels {
        rgb.push(((px >> 16) & 0xff) as u8);
        rgb.push(((px >> 8) & 0xff) as u8);
        rgb.push((px & 0xff) as u8);
    }
    file.write_all(&rgb)?;
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = parse_args();
    let mode = if cli.direct {
        PresentMode::DirectDmaBuf
    } else {
        PresentMode::from_env()
    };

    let last_t = Rc::new(Cell::new(FrameTelemetry::default()));
    let last_t_cb = last_t.clone();
    let builder = SolionPlatformBuilder::new()
        .with_present_mode(mode)
        .with_font_bytes(MONO_FONT)
        .with_telemetry_callback(move |t| {
            last_t_cb.set(t);
        });

    let platform = Rc::new(if cli.headless {
        builder.build_headless(1024, 600)?
    } else {
        builder.build()?
    });

    i_slint_core::platform::set_platform(Box::new(SharedPlatform(platform.clone())))?;

    let app = BenchDashboard::new()?;
    app.set_mode_label(
        match mode {
            PresentMode::ShadowDirty => "ShadowDirty",
            PresentMode::DirectDmaBuf => "DirectDmaBuf",
        }
        .into(),
    );

    let dump_path = cli.dump_ppm.clone();
    let max_frames = cli.max_frames;
    let weak_app = app.as_weak();
    let timer = Timer::default();
    let count = Rc::new(Cell::new(0u64));
    let count_cb = count.clone();

    timer.start(
        TimerMode::Repeated,
        Duration::from_millis(33),
        move || {
            let Some(app) = weak_app.upgrade() else {
                return;
            };
            let n = count_cb.get() + 1;
            count_cb.set(n);
            app.set_tick(n as i32);
            let p = ((n % 40) as f32) / 39.0;
            app.set_progress(0.08 + p * 0.92);

            let t = last_t.get();
            app.set_render_ms_text(format!("{:.2} ms", t.render_ms()).into());
            app.set_present_ms_text(format!("{:.2} ms", t.present_ms()).into());
            app.set_dirty_kb_text(format!("{:.1} KB", t.dirty_bytes as f32 / 1024.0).into());
            app.set_frame_count_text(format!("{}", t.frame_index).into());

            if let Some(limit) = max_frames
                && n >= limit
            {
                if let Some(path) = dump_path.as_deref()
                    && let Some(adapter) = platform.adapter()
                {
                    if let Some(pixels) = adapter.front_pixels() {
                        let _ = write_ppm(path, &pixels, 1024, 600);
                        eprintln!(
                            "[t113_bench] dumped real frame: mode={:?} frame={} render={:.2}ms present={:.2}ms dirty_bytes={} dump={}",
                            t.mode,
                            t.frame_index,
                            t.render_ms(),
                            t.present_ms(),
                            t.dirty_bytes,
                            path
                        );
                    } else {
                        eprintln!(
                            "[t113_bench] reached limit (hardware surface not readable for PPM): mode={:?} frame={} render={:.2}ms present={:.2}ms dirty_bytes={}",
                            t.mode,
                            t.frame_index,
                            t.render_ms(),
                            t.present_ms(),
                            t.dirty_bytes
                        );
                    }
                }
                let _ = slint::quit_event_loop();
            }
        },
    );

    app.run()?;
    Ok(())
}
