//! Log levels. Release builds, as deployed, show warnings and errors only; debug
//! builds show everything. `SPLITSECPC_LOG` (`error`, `warn`, `info` or
//! `debug`) overrides either.
//!
//! Errors are failures. Warnings are whatever we do not fully understand (an
//! unknown call, message or packet) and packets or clients turned away; they
//! carry the address or data needed to look into it. `info` follows players
//! around, and `debug` adds every packet.

use std::fs::File;
use std::io::Write;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

static DEFAULT: OnceLock<Level> = OnceLock::new();
static FILE: OnceLock<Mutex<File>> = OnceLock::new();

/// Seconds since the first log line, so a live session can be timed.
fn stamp() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Error,
    Warn,
    Info,
    Debug,
}

impl Level {
    fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "error" => Some(Level::Error),
            "warn" | "warning" => Some(Level::Warn),
            "info" => Some(Level::Info),
            "debug" => Some(Level::Debug),
            _ => None,
        }
    }
}

/// For a program with its own default level and no terminal to write to. Call
/// before logging anything. `SPLITSECPC_LOG` still wins.
#[allow(dead_code)]
pub fn set_up(default: Level, file: Option<File>) {
    let _ = DEFAULT.set(default);
    if let Some(file) = file {
        let _ = FILE.set(Mutex::new(file));
    }
}

fn chosen(setting: Option<&str>, default: Level) -> Level {
    setting.and_then(Level::parse).unwrap_or(default)
}

pub fn enabled(level: Level) -> bool {
    static CHOSEN: OnceLock<Level> = OnceLock::new();
    level
        <= *CHOSEN.get_or_init(|| {
            let setting = std::env::var("SPLITSECPC_LOG").ok();
            let default = DEFAULT.get().copied().unwrap_or(if cfg!(debug_assertions) {
                Level::Debug
            } else {
                Level::Warn
            });
            chosen(setting.as_deref(), default)
        })
}

pub fn write(level: Level, message: std::fmt::Arguments) {
    match FILE.get() {
        Some(file) => {
            if let Ok(mut file) = file.lock() {
                // Nowhere to report a failure to.
                let _ = writeln!(file, "{:>9.3} {level:?}: {message}", stamp());
            }
        }
        None if level <= Level::Warn => eprintln!("{:>9.3} {message}", stamp()),
        None => println!("{:>9.3} {message}", stamp()),
    }
}

/// The message is only formatted if it is shown.
#[macro_export]
macro_rules! log_error {
    ($($message:tt)*) => {
        if $crate::logging::enabled($crate::logging::Level::Error) {
            $crate::logging::write($crate::logging::Level::Error, format_args!($($message)*))
        }
    };
}
#[macro_export]
macro_rules! log_warn {
    ($($message:tt)*) => {
        if $crate::logging::enabled($crate::logging::Level::Warn) {
            $crate::logging::write($crate::logging::Level::Warn, format_args!($($message)*))
        }
    };
}
#[macro_export]
macro_rules! log_info {
    ($($message:tt)*) => {
        if $crate::logging::enabled($crate::logging::Level::Info) {
            $crate::logging::write($crate::logging::Level::Info, format_args!($($message)*))
        }
    };
}
#[macro_export]
macro_rules! log_debug {
    ($($message:tt)*) => {
        if $crate::logging::enabled($crate::logging::Level::Debug) {
            $crate::logging::write($crate::logging::Level::Debug, format_args!($($message)*))
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_setting_beats_the_default() {
        assert_eq!(chosen(None, Level::Warn), Level::Warn);
        assert_eq!(chosen(Some("DEBUG"), Level::Warn), Level::Debug);
        assert_eq!(chosen(Some("error"), Level::Info), Level::Error);
        assert_eq!(chosen(Some("nonsense"), Level::Info), Level::Info);
    }
}
