#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/utils/timestamp_helper.py`.
//!
//! Upstream: `get_timestamp_str()` → `"run_" + datetime.now().strftime("%Y%m%d_%H%M%S")`.
//! Also exposes the local strftime helper shared by the logger (`now_str`).

use chrono::Local;

/// Generate a timestamp string in the format `run_YYYYMMDD_HHMMSS`.
pub fn get_timestamp_str() -> String {
    format!("run_{}", now_str("%Y%m%d_%H%M%S"))
}

/// Local-time strftime helper (`%Y%m%d_%H%M%S`, `%Y-%m-%d %H:%M:%S`, ...).
/// Python's `strftime` subset used by this codebase.
pub fn now_str(fmt: &str) -> String {
    let now = Local::now();
    let mut out = String::with_capacity(fmt.len() + 8);
    let bytes = fmt.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 1 < bytes.len() {
            let c = bytes[i + 1];
            match c {
                b'Y' => out.push_str(&format!("{:04}", now.year())),
                b'm' => out.push_str(&format!("{:02}", now.month())),
                b'd' => out.push_str(&format!("{:02}", now.day())),
                b'H' => out.push_str(&format!("{:02}", now.hour())),
                b'M' => out.push_str(&format!("{:02}", now.minute())),
                b'S' => out.push_str(&format!("{:02}", now.second())),
                b'f' => out.push_str(&format!("{:06}", now.timestamp_subsec_micros())),
                b'%' => out.push('%'),
                other => {
                    // Unknown directive: Python would raise; we keep it literal
                    // to avoid panicking in logging paths.
                    out.push('%');
                    out.push(other as char);
                }
            }
            i += 2;
        } else {
            out.push(bytes[i] as char);
            i += 1;
        }
    }
    out
}

use chrono::{Datelike, Timelike};
