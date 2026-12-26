//! Bounded in-memory flight-recorder log ring (256 entries, zero extra deps).
//!
//! Captures structured runtime events (display open, VSync state/timeouts, DMA sync errors,
//! G2D offloads/fallbacks, slow frames, and external Go/C log entries via `solion_log_write`)
//! so field operators and CI tools can inspect recent events without unbounded disk growth.

use std::collections::VecDeque;
use std::io::Write;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

/// Maximum number of entries retained in the global flight-recorder ring buffer.
pub const FLIGHT_LOG_CAPACITY: usize = 256;
/// Default cap for atomic JSONL flight-log persistence (`128 KiB`).
pub const DEFAULT_LOG_MAX_BYTES: usize = 128 * 1024;
const MAX_SUBSYSTEM_BYTES: usize = 32;
const MAX_MESSAGE_BYTES: usize = 256;

/// Severity level for [`LogEntry`] records.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd)]
pub enum LogLevel {
    Debug = 1,
    #[default]
    Info = 2,
    Warn = 3,
    Error = 4,
}

impl LogLevel {
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Debug,
            3 => Self::Warn,
            4 => Self::Error,
            _ => Self::Info,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "debug" | "trace" => Some(Self::Debug),
            "info" => Some(Self::Info),
            "warn" | "warning" => Some(Self::Warn),
            "error" | "err" => Some(Self::Error),
            _ => None,
        }
    }
}

/// Single structured flight-recorder event.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LogEntry {
    pub seq: u64,
    pub uptime_ms: u64,
    pub level: LogLevel,
    pub subsystem: String,
    pub message: String,
}

struct FlightRing {
    next_seq: u64,
    entries: VecDeque<LogEntry>,
}

impl FlightRing {
    fn new() -> Self {
        Self {
            next_seq: 1,
            entries: VecDeque::with_capacity(FLIGHT_LOG_CAPACITY),
        }
    }

    fn push(&mut self, uptime_ms: u64, level: LogLevel, subsystem: &str, message: String) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        if self.entries.len() >= FLIGHT_LOG_CAPACITY {
            let _ = self.entries.pop_front();
        }
        self.entries.push_back(LogEntry {
            seq,
            uptime_ms,
            level,
            subsystem: truncate_utf8(subsystem, MAX_SUBSYSTEM_BYTES),
            message: truncate_utf8(&message, MAX_MESSAGE_BYTES),
        });
        seq
    }
}

static EPOCH: OnceLock<Instant> = OnceLock::new();
static RING: OnceLock<Mutex<FlightRing>> = OnceLock::new();
static STDERR_LEVEL: OnceLock<Option<LogLevel>> = OnceLock::new();

fn epoch() -> Instant {
    *EPOCH.get_or_init(Instant::now)
}

fn ring() -> &'static Mutex<FlightRing> {
    RING.get_or_init(|| Mutex::new(FlightRing::new()))
}

fn stderr_threshold() -> Option<LogLevel> {
    *STDERR_LEVEL.get_or_init(|| {
        let raw = std::env::var("SOLION_LOG").unwrap_or_default();
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed == "0" || trimmed.eq_ignore_ascii_case("off") {
            return None;
        }
        LogLevel::parse(trimmed)
    })
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

pub(crate) fn json_escape_into(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push(' '),
            c => out.push(c),
        }
    }
}

fn format_entry_json(out: &mut String, e: &LogEntry) {
    out.push_str("{\"seq\":");
    out.push_str(&e.seq.to_string());
    out.push_str(",\"uptime_ms\":");
    out.push_str(&e.uptime_ms.to_string());
    out.push_str(",\"level\":\"");
    out.push_str(e.level.as_str());
    out.push_str("\",\"subsystem\":\"");
    json_escape_into(out, &e.subsystem);
    out.push_str("\",\"message\":\"");
    json_escape_into(out, &e.message);
    out.push_str("\"}");
}

/// Records an event in the global ring buffer, forwards to `tracing`, and optionally writes to
/// `stderr` when `SOLION_LOG` enables that severity.
pub fn record_log(level: LogLevel, subsystem: &str, message: impl Into<String>) -> u64 {
    let msg = message.into();
    let uptime_ms = epoch().elapsed().as_millis().min(u64::MAX as u128) as u64;
    match level {
        LogLevel::Debug => tracing::debug!(target: "solion", subsystem = %subsystem, "{msg}"),
        LogLevel::Info => tracing::info!(target: "solion", subsystem = %subsystem, "{msg}"),
        LogLevel::Warn => tracing::warn!(target: "solion", subsystem = %subsystem, "{msg}"),
        LogLevel::Error => tracing::error!(target: "solion", subsystem = %subsystem, "{msg}"),
    }
    if let Some(min_lvl) = stderr_threshold()
        && level >= min_lvl
    {
        let mut stderr = std::io::stderr().lock();
        let _ = writeln!(
            stderr,
            "[solion {:>5} +{}ms {}] {}",
            level.as_str(),
            uptime_ms,
            subsystem,
            msg
        );
    }
    match ring().lock() {
        Ok(mut guard) => guard.push(uptime_ms, level, subsystem, msg),
        Err(poisoned) => poisoned.into_inner().push(uptime_ms, level, subsystem, msg),
    }
}

/// Returns up to `max_entries` most recent flight-recorder entries (oldest to newest).
pub fn recent_logs(max_entries: usize) -> Vec<LogEntry> {
    let limit = if max_entries == 0 {
        FLIGHT_LOG_CAPACITY
    } else {
        max_entries.min(FLIGHT_LOG_CAPACITY)
    };
    let guard = match ring().lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    let skip = guard.entries.len().saturating_sub(limit);
    guard.entries.iter().skip(skip).cloned().collect()
}

/// Returns the latest assigned monotonic log sequence number (`0` if empty).
pub fn log_sequence() -> u64 {
    let guard = match ring().lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    guard.next_seq.saturating_sub(1)
}

/// Clears all entries currently stored in the flight-recorder ring buffer.
pub fn clear_logs() {
    let mut guard = match ring().lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    guard.entries.clear();
}

/// Serializes recent flight-recorder entries to compact valid JSON.
pub fn logs_to_json(max_entries: usize) -> String {
    let entries = recent_logs(max_entries);
    let seq = entries.last().map_or_else(log_sequence, |e| e.seq);
    let mut out = String::with_capacity(entries.len() * 96 + 64);
    out.push_str("{\"seq\":");
    out.push_str(&seq.to_string());
    out.push_str(",\"capacity\":");
    out.push_str(&FLIGHT_LOG_CAPACITY.to_string());
    out.push_str(",\"count\":");
    out.push_str(&entries.len().to_string());
    out.push_str(",\"entries\":[");
    for (i, e) in entries.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        format_entry_json(&mut out, e);
    }
    out.push_str("]}\n");
    out
}

/// Atomically writes recent flight-recorder entries as bounded JSONL (`<= max_bytes`).
/// Keeps the newest entries when the full ring exceeds `max_bytes`.
pub fn flush_logs_jsonl_bounded(path: &Path, max_bytes: usize) -> std::io::Result<usize> {
    let cap = if max_bytes == 0 {
        DEFAULT_LOG_MAX_BYTES
    } else {
        max_bytes
    };
    let entries = recent_logs(FLIGHT_LOG_CAPACITY);
    let mut lines: Vec<String> = Vec::with_capacity(entries.len());
    let mut total = 0usize;
    for e in entries.iter().rev() {
        let mut line = String::with_capacity(96);
        format_entry_json(&mut line, e);
        line.push('\n');
        if total + line.len() > cap && !lines.is_empty() {
            break;
        }
        if line.len() > cap {
            break;
        }
        total += line.len();
        lines.push(line);
    }
    lines.reverse();
    let mut payload = String::with_capacity(total);
    for l in &lines {
        payload.push_str(l);
    }
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(payload.as_bytes())?;
    drop(f);
    std::fs::rename(&tmp, path)?;
    Ok(payload.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_wraps_at_capacity_escapes_json_and_flushes_bounded() {
        let mut local = FlightRing::new();
        for i in 0..(FLIGHT_LOG_CAPACITY + 25) {
            local.push(
                i as u64,
                if i % 2 == 0 {
                    LogLevel::Info
                } else {
                    LogLevel::Warn
                },
                "test\"sub",
                format!("msg #{i} \"quoted\"\nline2"),
            );
        }
        assert_eq!(local.entries.len(), FLIGHT_LOG_CAPACITY);
        assert_eq!(local.entries.front().expect("front").seq, 26);
        assert_eq!(
            local.entries.back().expect("back").seq,
            FLIGHT_LOG_CAPACITY as u64 + 25
        );

        let marker = format!("flight-log-marker-{}", std::process::id());
        let seq = record_log(
            LogLevel::Warn,
            "test\"sub",
            format!("{marker} \"quoted\"\nline2"),
        );
        assert!(seq >= 1);
        let json = logs_to_json(0);
        assert!(json.contains(&format!("{marker} \\\"quoted\\\"\\nline2")));
        assert!(json.contains("\\\"sub"));

        let tmp = std::env::temp_dir().join(format!(
            "solion-flight-log-test-{}.jsonl",
            std::process::id()
        ));
        let written = flush_logs_jsonl_bounded(&tmp, 512).expect("flush bounded");
        assert!(written > 0 && written <= 512);
        let content = std::fs::read_to_string(&tmp).expect("read");
        let _ = std::fs::remove_file(&tmp);
        assert!(content.len() <= 512);
        assert!(
            content.contains(&marker)
                || content.contains("\"entries\"")
                || content.contains("\"seq\"")
        );
    }
}
