//! CLI doctor, telemetry JSON inspector, and 60 Hz budget gate for Solion upgrades & PR checks.
//! Works under `--no-default-features --features capi` (zero Slint dependency).
//!
//! Usage:
//!   solion_doctor [--json] [--inspect-stats PATH] [--dump-logs] [--inspect-logs PATH]
//!                 [--budget-check] [--max-render-p95-us N] [--max-jitter-p95-us N]

use std::process::ExitCode;

use solion::{
    DamageRegion, FrameComposer, HeadlessDisplay, PremulColor, PresentMode, Rect, TelemetryBudget,
    logs_to_json, recent_logs, run_doctor,
};

fn run_synthetic_budget(budget: &TelemetryBudget) -> Result<solion::TelemetrySnapshot, String> {
    let (w, h) = (1024u32, 600u32);
    let mut comp = FrameComposer::new(
        Box::new(HeadlessDisplay::new(w, h).map_err(|e| e.to_string())?),
        PresentMode::DirectDmaBuf,
    );
    for i in 0..30u32 {
        comp.render_canvas(None, |cv| {
            if i == 0 {
                cv.clear(PremulColor::opaque(12, 20, 36));
                cv.draw_rounded_rect(
                    [20, 20, 1004, 100],
                    [12, 12, 12, 12],
                    PremulColor::opaque(24, 38, 66),
                );
                return DamageRegion::full(w, h);
            }
            let r = Rect::new(40 + (i % 20) * 8, 160, 160, 36);
            cv.fill_rect(r, PremulColor::from_rgba(14, 165, 233, 180));
            let mut reg = DamageRegion::EMPTY;
            reg.add(r);
            reg
        })
        .map_err(|e| e.to_string())?;
    }
    let snap = comp.telemetry_snapshot();
    // Unpaced synthetic loop verifies render/present latency & health without sleeping 500ms.
    let mut unpaced = *budget;
    unpaced.max_jitter_p95_us = u64::MAX;
    let verdict = unpaced.evaluate_snapshot(&snap);
    if !verdict.passed {
        return Err(format!(
            "synthetic 30-frame budget failed: {}",
            verdict.violations.join("; ")
        ));
    }
    Ok(snap)
}

fn main() -> ExitCode {
    let (mut json_out, mut budget_check, mut dump_logs) = (false, false, false);
    let mut inspect_path: Option<String> = None;
    let mut inspect_logs_path: Option<String> = None;
    let mut budget = TelemetryBudget::t113_60hz();
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--json" => json_out = true,
            "--budget-check" => budget_check = true,
            "--dump-logs" => dump_logs = true,
            "--inspect-stats" => inspect_path = it.next(),
            "--inspect-logs" => inspect_logs_path = it.next(),
            "--max-render-p95-us" => {
                if let Some(v) = it.next().and_then(|s| s.parse().ok()) {
                    budget.max_render_p95_us = v;
                }
            }
            "--max-jitter-p95-us" => {
                if let Some(v) = it.next().and_then(|s| s.parse().ok()) {
                    budget.max_jitter_p95_us = v;
                }
            }
            "--help" | "-h" => {
                println!(
                    "Usage: solion_doctor [--json] [--inspect-stats PATH] [--dump-logs] [--inspect-logs PATH] [--budget-check] [--max-render-p95-us N] [--max-jitter-p95-us N]"
                );
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("solion_doctor: unknown argument {other:?}");
                return ExitCode::from(2);
            }
        }
    }

    let doc = run_doctor();
    if json_out {
        print!("{}", doc.to_json());
    } else {
        print!("{}", doc.to_human_report());
    }
    let mut ok = doc.passed;

    if let Some(path) = inspect_path {
        match std::fs::read_to_string(&path) {
            Ok(raw) => match budget.evaluate_json(&raw) {
                Ok(v) => {
                    if !json_out {
                        println!(
                            "\n[Stats Inspect] {path} -> {}",
                            if v.passed { "PASS" } else { "FAIL" }
                        );
                        for msg in &v.violations {
                            println!("  [VIOLATION] {msg}");
                        }
                    }
                    ok &= v.passed;
                }
                Err(e) => {
                    eprintln!("solion_doctor: failed to parse {path}: {e}");
                    ok = false;
                }
            },
            Err(e) => {
                eprintln!("solion_doctor: failed to read {path}: {e}");
                ok = false;
            }
        }
    } else if budget_check {
        match run_synthetic_budget(&budget) {
            Ok(snap) => {
                if !json_out {
                    println!(
                        "\n[Synthetic Budget] PASS (render_p95={}us present_p95={}us jitter_p95={}us health={})",
                        snap.render.p95_us,
                        snap.present.p95_us,
                        snap.frame_jitter.p95_us,
                        snap.health.as_str()
                    );
                }
            }
            Err(msg) => {
                eprintln!("[Synthetic Budget] FAIL: {msg}");
                ok = false;
            }
        }
    }

    if let Some(lpath) = inspect_logs_path {
        match std::fs::read_to_string(&lpath) {
            Ok(raw) => {
                let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
                let warns = lines
                    .iter()
                    .filter(|l| l.contains("\"level\":\"warn\""))
                    .count();
                let errs = lines
                    .iter()
                    .filter(|l| l.contains("\"level\":\"error\""))
                    .count();
                if !json_out {
                    println!(
                        "\n[Logs Inspect] {lpath} (entries={} warns={warns} errors={errs})",
                        lines.len()
                    );
                    for line in lines.iter().rev().take(10).rev() {
                        println!("  {line}");
                    }
                }
            }
            Err(e) => {
                eprintln!("solion_doctor: failed to read logs {lpath}: {e}");
                ok = false;
            }
        }
    }

    if dump_logs {
        if json_out {
            print!("{}", logs_to_json(0));
        } else {
            let entries = recent_logs(0);
            println!("\n[Flight Log] ({} entries)", entries.len());
            for e in entries {
                println!(
                    "  #{:<4} +{:<6}ms [{:>5}] {:<10} {}",
                    e.seq,
                    e.uptime_ms,
                    e.level.as_str(),
                    e.subsystem,
                    e.message
                );
            }
        }
    }

    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
