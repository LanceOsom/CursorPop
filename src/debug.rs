//! Opt-in diagnostics (`--debug`).
//!
//! Off by default. Every call site is guarded by one relaxed atomic load
//! ([`enabled`]), so when `--debug` is omitted nothing is opened, allocated
//! or written: the idle profile is unchanged.
//!
//! When enabled, lines are appended and flushed one at a time to
//! `%TEMP%\cursorpop-debug.log`, prefixed with milliseconds since startup.
//! The file is truncated once at startup.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use windows_sys::Win32::System::SystemInformation::GetTickCount64;

static ENABLED: AtomicBool = AtomicBool::new(false);

struct Sink {
    file: File,
    start_ms: u64,
}

static SINK: Mutex<Option<Sink>> = Mutex::new(None);

/// Fixed log location: `%TEMP%\cursorpop-debug.log`.
pub fn log_path() -> PathBuf {
    std::env::temp_dir().join("cursorpop-debug.log")
}

/// True when `--debug` was passed and the log file was opened.
#[inline]
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Turn diagnostics on when `--debug` was passed. Returns the log path when
/// enabled. If the file cannot be opened the app keeps running with logging
/// off (never a fatal error).
pub fn init(debug: bool) -> Option<PathBuf> {
    if !debug {
        return None;
    }
    let path = log_path();
    let mut file = match OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&path)
    {
        Ok(f) => f,
        Err(_) => return None,
    };
    let now = unsafe { GetTickCount64() };
    let _ = writeln!(
        file,
        "CursorPop debug trace (pid {}) -> {}",
        std::process::id(),
        path.display()
    );
    let _ = file.flush();
    let mut guard = SINK.lock().ok()?;
    *guard = Some(Sink {
        file,
        start_ms: now,
    });
    ENABLED.store(true, Ordering::Release);
    Some(path)
}

/// Append one formatted line. Cheap no-op unless [`init`] enabled logging.
#[inline]
pub fn write(args: fmt::Arguments<'_>) {
    if !enabled() {
        return;
    }
    let now = unsafe { GetTickCount64() };
    if let Ok(mut guard) = SINK.lock() {
        if let Some(sink) = guard.as_mut() {
            let elapsed = now.saturating_sub(sink.start_ms);
            let _ = writeln!(
                sink.file,
                "[{:>7}.{:03}] {}",
                elapsed / 1000,
                elapsed % 1000,
                args
            );
            let _ = sink.file.flush();
        }
    }
}

/// Log a line to the debug trace when `--debug` is active.
#[macro_export]
macro_rules! dlog {
    ($($arg:tt)*) => {
        if $crate::debug::enabled() {
            $crate::debug::write(format_args!($($arg)*));
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_init_is_a_noop() {
        // `init(false)` must not create or truncate any file.
        assert_eq!(init(false), None);
        assert!(!enabled());
    }
}
