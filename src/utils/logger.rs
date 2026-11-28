#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/utils/logger.py`.
//!
//! Upstream uses Python `logging` + python-json-logger. Here we keep the same
//! surface: `configure_logger(level)`, `set_log_level(level)`,
//! `get_log_file_path()`, plus leveled macros writing to stderr.
//!
//! Text format (default): `[%(asctime)s] %(levelname)s {%(filename)s:%(lineno)d} - %(message)s`
//! JSON format (LOG_MESSAGES_FORMAT=json): flat JSON object with the same keys.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::utils::timestamp_helper::now_str;

/// Log levels, ordered exactly like Python's logging module.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Notset = 0,
    Debug = 10,
    Info = 20,
    Warning = 30,
    Error = 40,
    Critical = 50,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Notset => "NOTSET",
            Level::Debug => "DEBUG",
            Level::Info => "INFO",
            Level::Warning => "WARNING",
            Level::Error => "ERROR",
            Level::Critical => "CRITICAL",
        }
    }

    /// Python's `logging.getLevelName(level.upper())` tolerant parse; unknown
    /// names raise upstream, here they return `None`.
    pub fn parse(name: &str) -> Option<Level> {
        match name.trim().to_ascii_uppercase().as_str() {
            "NOTSET" => Some(Level::Notset),
            "DEBUG" => Some(Level::Debug),
            "INFO" => Some(Level::Info),
            "WARNING" => Some(Level::Warning),
            "ERROR" => Some(Level::Error),
            "CRITICAL" => Some(Level::Critical),
            _ => None,
        }
    }
}

/// Error returned when an invalid log level name is supplied.
#[derive(Debug)]
pub struct LogLevelError(pub String);

impl fmt::Display for LogLevelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Unknown level: {}", self.0)
    }
}

impl std::error::Error for LogLevelError {}

static LEVEL: AtomicU8 = AtomicU8::new(Level::Info as u8);
static LOG_FILE: OnceLock<Option<Mutex<Option<File>>>> = OnceLock::new();

fn file_slot() -> &'static Option<Mutex<Option<File>>> {
    LOG_FILE.get_or_init(|| None)
}

/// Resolve the current local time in the upstream `datefmt` shape
/// `%Y-%m-%d %H:%M:%S`.
fn asctime() -> String {
    now_str("%Y-%m-%d %H:%M:%S")
}

fn emit_text(level: Level, file: &str, line: u32, message: &str) {
    let _ = writeln!(
        std::io::stderr(),
        "[{}] {} {{{}:{}}} - {}",
        asctime(),
        level.as_str(),
        file,
        line,
        message
    );
}

fn emit_json(level: Level, file: &str, line: u32, message: &str) {
    let obj = serde_json::json!({
        "asctime": asctime(),
        "name": "testzeus_hercules.utils.logger",
        "levelname": level.as_str(),
        "message": message,
        "filename": file,
        "lineno": line,
    });
    let _ = writeln!(std::io::stderr(), "{}", obj);
}

fn emit(level: Level, file: &str, line: u32, message: &str) {
    let current = Level::from_level_int(LEVEL.load(Ordering::Relaxed));
    if level < current {
        return;
    }
    let json_mode = std::env::var("LOG_MESSAGES_FORMAT")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        == "json";
    if json_mode {
        emit_json(level, file, line, message);
    } else {
        emit_text(level, file, line, message);
    }
    if let Some(slot) = file_slot() {
        if let Ok(mut guard) = slot.lock() {
            if let Some(fh) = guard.as_mut() {
                let rendered = format!(
                    "[{}] {} {{{}:{}}} - {}\n",
                    asctime(),
                    level.as_str(),
                    file,
                    line,
                    message
                );
                let _ = fh.write_all(rendered.as_bytes());
            }
        }
    }
}

impl Level {
    fn from_level_int(v: u8) -> Level {
        match v {
            0 => Level::Notset,
            10 => Level::Debug,
            20 => Level::Info,
            30 => Level::Warning,
            40 => Level::Error,
            _ => Level::Critical,
        }
    }
}

pub fn configure_logger(level: &str) -> Result<(), LogLevelError> {
    let parsed = Level::parse(level).ok_or_else(|| LogLevelError(level.to_string()))?;
    LEVEL.store(parsed as u8, Ordering::Relaxed);

    let path_raw = std::env::var("LOG_FILE_PATH").unwrap_or_default();
    let path_trim = path_raw.trim();
    if path_trim.is_empty() {
        return Ok(());
    }
    let path = PathBuf::from(path_trim);
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    rotate_if_large(&path, 10_000_000, 5);
    if let Ok(f) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = LOG_FILE.set(Some(Mutex::new(Some(f))));
    }
    // Ignore file-open errors so logging initialization never crashes offline execution.
    Ok(())
}

fn rotate_if_large(path: &Path, max_bytes: u64, backups: usize) {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(_) => return,
    };
    if meta.len() <= max_bytes {
        return;
    }
    // backups-1 .. 1 shift
    for i in (1..backups).rev() {
        let from = path.with_extension(format!("log.{}", i));
        let to = path.with_extension(format!("log.{}", i + 1));
        let _ = std::fs::rename(&from, &to);
    }
    let _ = std::fs::rename(path, path.with_extension("log.1"));
}

/// `set_log_level(level)` — re-runs configure_logger.
pub fn set_log_level(level: &str) -> Result<(), LogLevelError> {
    configure_logger(level)
}

/// `get_log_file_path()` — `Some(path)` when file logging is enabled.
pub fn get_log_file_path() -> Option<String> {
    std::env::var("LOG_FILE_PATH")
        .ok()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
}

#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => { $crate::utils::logger::log_at($crate::utils::logger::Level::Info, module_path!(), line!(), &format!($($arg)*)) };
}

#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => { $crate::utils::logger::log_at($crate::utils::logger::Level::Warning, module_path!(), line!(), &format!($($arg)*)) };
}

#[macro_export]
macro_rules! log_error {
    ($($arg:tt)*) => { $crate::utils::logger::log_at($crate::utils::logger::Level::Error, module_path!(), line!(), &format!($($arg)*)) };
}

#[macro_export]
macro_rules! log_debug {
    ($($arg:tt)*) => { $crate::utils::logger::log_at($crate::utils::logger::Level::Debug, module_path!(), line!(), &format!($($arg)*)) };
}

/// Helper for the macros: last path segment of module_path!() approximates the
/// upstream `%(filename)s` field.
#[doc(hidden)]
pub fn log_at(level: Level, module_path: &str, line: u32, message: &str) {
    let file = module_path.rsplit("::").next().unwrap_or(module_path);
    emit(level, file, line, message);
}
