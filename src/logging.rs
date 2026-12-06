//! Structured file + in-memory ring-buffer logging and process memory diagnostics.

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use chrono::Local;
use log::{Level, LevelFilter, Metadata, Record};

use crate::constants::LAUNCH_MARKER;
use crate::paths::{existing_data_path, migrate_legacy_file};

const MAX_LOG_LINES: usize = 1000;
const MAX_LOG_BYTES: usize = 64 * 1024;

struct LogState {
    log_path: PathBuf,
    file: Option<File>,
    lines: VecDeque<String>,
    total_bytes: usize,
    revision: u64,
}

impl LogState {
    fn push_line(&mut self, line: String) {
        self.total_bytes += line.len() + 1;
        self.lines.push_back(line);
        while self.lines.len() > MAX_LOG_LINES || self.total_bytes > MAX_LOG_BYTES {
            if let Some(old) = self.lines.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(old.len() + 1);
            } else {
                break;
            }
        }
        self.revision = self.revision.wrapping_add(1);
    }
}

struct AppLogger {
    level: LevelFilter,
    state: Mutex<LogState>,
}

static LOGGER: OnceLock<AppLogger> = OnceLock::new();

impl log::Log for AppLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        let target = metadata.target();
        if !target.starts_with("kovaaks_tracker") {
            return metadata.level() <= Level::Warn;
        }
        metadata.level() <= self.level
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let now = Local::now();
        let level_name = match record.level() {
            Level::Error => "ERROR",
            Level::Warn => "WARNING",
            Level::Info => "INFO",
            Level::Debug => "DEBUG",
            Level::Trace => "TRACE",
        };
        let file_line = format!(
            "{} [{}] {}",
            now.format("%Y-%m-%d %H:%M:%S"),
            level_name,
            record.args()
        );
        let stderr_line = format!(
            "{} [{}] {}",
            now.format("%H:%M:%S"),
            level_name,
            record.args()
        );
        let _ = writeln!(std::io::stderr(), "{stderr_line}");

        if let Ok(mut guard) = self.state.lock() {
            if let Some(file) = guard.file.as_mut() {
                let _ = writeln!(file, "{file_line}");
            }
            guard.push_line(file_line);
        }
    }

    fn flush(&self) {
        if let Ok(mut guard) = self.state.lock()
            && let Some(file) = guard.file.as_mut()
        {
            let _ = file.flush();
        }
    }
}

/// Trim `kovaaks.log` so at most `keep` previous launch sessions remain.
pub fn trim_log_file(path: &Path, keep: usize) {
    let Ok(content) = fs::read_to_string(path) else {
        return;
    };
    let marker_positions: Vec<usize> = content
        .match_indices(LAUNCH_MARKER)
        .map(|(idx, _)| idx)
        .collect();
    if marker_positions.len() > keep {
        let keep_marker = marker_positions[marker_positions.len() - keep];
        // Walk back to the beginning of the line containing that launch marker.
        let line_start = content[..keep_marker]
            .rfind('\n')
            .map(|pos| pos + 1)
            .unwrap_or(0);
        let _ = fs::write(path, &content[line_start..]);
    }
}

/// Initialize global logging to `data_dir/kovaaks.log` and stderr.
pub fn init_logging(data_dir: &Path, debug: bool) {
    let desired_path = data_dir.join("kovaaks.log");
    let previous = existing_data_path(&desired_path);
    let mut active_path = desired_path.clone();
    if previous != desired_path
        && let Err(err) = migrate_legacy_file(&previous, &desired_path)
    {
        let _ = writeln!(
            std::io::stderr(),
            "Could not move log to data directory: {err}"
        );
        active_path = previous;
    }

    if let Some(parent) = active_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    trim_log_file(&active_path, 2);

    let mut initial_lines = VecDeque::new();
    let mut initial_bytes = 0usize;
    if let Ok(existing) = fs::read_to_string(&active_path) {
        let tail = if existing.len() > MAX_LOG_BYTES {
            let cut = existing.len() - MAX_LOG_BYTES;
            let start = existing
                .ceil_char_boundary(cut);
            match existing[start..].find('\n') {
                Some(idx) => &existing[start + idx + 1..],
                None => &existing[start..],
            }
        } else {
            existing.as_str()
        };
        for line in tail.lines() {
            initial_bytes += line.len() + 1;
            initial_lines.push_back(line.to_string());
        }
        while initial_lines.len() > MAX_LOG_LINES {
            if let Some(old) = initial_lines.pop_front() {
                initial_bytes = initial_bytes.saturating_sub(old.len() + 1);
            }
        }
    }

    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&active_path)
        .ok();

    let level = if debug {
        LevelFilter::Debug
    } else {
        LevelFilter::Info
    };

    let logger = LOGGER.get_or_init(|| AppLogger {
        level,
        state: Mutex::new(LogState {
            log_path: active_path,
            file,
            lines: initial_lines,
            total_bytes: initial_bytes,
            revision: 1,
        }),
    });

    if log::set_logger(logger).is_ok() {
        log::set_max_level(level);
        log::info!("{LAUNCH_MARKER}");
    }
}

/// Return current log text and its monotonic revision counter for the UI log drawer.
pub fn get_logs_snapshot() -> (u64, String) {
    let Some(logger) = LOGGER.get() else {
        return (0, String::new());
    };
    let Ok(guard) = logger.state.lock() else {
        return (0, String::new());
    };
    if guard.lines.is_empty() {
        return (guard.revision, String::new());
    }
    let mut out = String::with_capacity(guard.total_bytes);
    for (idx, line) in guard.lines.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(line);
    }
    (guard.revision, out)
}

/// Return current log revision without allocating a string.
pub fn log_revision() -> u64 {
    LOGGER
        .get()
        .and_then(|l| l.state.lock().ok())
        .map(|g| g.revision)
        .unwrap_or(0)
}

/// Clear both `kovaaks.log` and the in-memory UI ring buffer.
pub fn clear_logs() -> bool {
    let Some(logger) = LOGGER.get() else {
        return false;
    };
    let Ok(mut guard) = logger.state.lock() else {
        return false;
    };
    guard.file = None;
    let ok = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&guard.log_path)
        .is_ok();
    guard.file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&guard.log_path)
        .ok();
    guard.lines.clear();
    guard.total_bytes = 0;
    guard.revision = guard.revision.wrapping_add(1);
    ok
}

/// Best-effort process memory usage (current RSS and peak RSS in bytes).
#[derive(Debug, Clone, Copy, Default)]
pub struct ProcessMemory {
    pub rss_bytes: Option<u64>,
    pub peak_rss_bytes: Option<u64>,
}

pub fn get_process_memory() -> ProcessMemory {
    #[cfg(target_os = "linux")]
    {
        read_linux_memory(Path::new("/proc/self/status"))
    }
    #[cfg(windows)]
    {
        read_windows_memory()
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        ProcessMemory::default()
    }
}

#[cfg(target_os = "linux")]
pub fn read_linux_memory(path: &Path) -> ProcessMemory {
    let mut out = ProcessMemory::default();
    let Ok(text) = fs::read_to_string(path) else {
        return out;
    };
    for line in text.lines() {
        let Some((name, rest)) = line.split_once(':') else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        let (Some(num), Some(unit), None) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if unit != "kB" {
            continue;
        }
        let Ok(kib) = num.parse::<u64>() else {
            continue;
        };
        match name {
            "VmRSS" => out.rss_bytes = Some(kib * 1024),
            "VmHWM" => out.peak_rss_bytes = Some(kib * 1024),
            _ => {}
        }
    }
    out
}

#[cfg(windows)]
fn read_windows_memory() -> ProcessMemory {
    use std::mem::size_of;
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    counters.cb = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    let ok = unsafe {
        K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut counters,
            counters.cb,
        )
    };
    if ok != 0 {
        ProcessMemory {
            rss_bytes: Some(counters.WorkingSetSize as u64),
            peak_rss_bytes: Some(counters.PeakWorkingSetSize as u64),
        }
    } else {
        ProcessMemory::default()
    }
}

/// Ask glibc on Linux to return free heap pages to the OS after large transient work.
pub fn release_unused_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        unsafe {
            let _ = malloc_trim(0);
        }
    }
}

pub fn log_memory(stage: &str) -> ProcessMemory {
    let mem = get_process_memory();
    let fmt = |v: Option<u64>| match v {
        Some(bytes) => format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0)),
        None => "unavailable".to_string(),
    };
    log::info!(
        "Memory [{}] RSS={} peak={}",
        stage,
        fmt(mem.rss_bytes),
        fmt(mem.peak_rss_bytes)
    );
    mem
}
