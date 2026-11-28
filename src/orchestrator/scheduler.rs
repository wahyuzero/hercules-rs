#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/orchestrator/scheduler.py` — the monitoring
//! daemon's PURE functions (config loading/validation, state persistence,
//! regression math, retention sweeps).
//!
//! Ported surface (1:1): [`_resolve_state_file`], [`load_monitor_config`],
//! [`load_state`], [`save_state`], [`retention_hours`],
//! [`_effective_retention_hours`], [`_sweep_old_trees`],
//! [`sweep_old_suite_runs`], [`sweep_old_parallel_workroots`],
//! [`scenario_map_checked`], [`pass_rate_checked`],
//! [`evaluate_regression_checked`] plus the pure webhook-formatting helpers
//! [`_format_summary`] / [`_should_notify`].
//!
//! Intentionally skipped (documented exclusions, non-deterministic or
//! process/integration-bound):
//!
//! * `_post_webhook` — network POST (httpx).
//! * `run_monitor_once` / `monitor_loop` — the async daemon cycle; they
//!   integrate `orchestrator.suites.run_suite` (not ported here) and asyncio.
//! * `main` — the `hercules-monitor` argparse CLI entry point.
//! * `RUN_SEQ` (`itertools.count`) — daemon-cycle run-id generation only.
//!
//! Adaptations (documented, semantics-preserving):
//!
//! * `yaml.safe_load` is replaced by a hand-rolled YAML subset parser
//!   (`yaml_safe_load`) covering exactly the monitor-config shapes: top-level
//!   mapping with nested scalar mappings, block sequences of scalars and
//!   flow sequences (`[smoke, regression]`), quoted/plain scalars with the
//!   PyYAML 1.1 null/bool/int/float resolver. Anything outside the subset
//!   raises the `YAMLError` class. (The shared `crate::config` YAML helper is
//!   `pub(crate)` but rejects unquoted flow sequences of plain scalars, which
//!   the shipped monitor example uses, so scheduler carries its own subset.)
//! * `resolve_config_path` is implemented locally for scheduler config resolution.
//! * State JSON uses Python `json.dump(state, indent=2, sort_keys=True)` formatting
//!   written atomically via temp file + rename.
//! * Checked regression helpers replicate Python `ValueError`/`TypeError`/`AttributeError`
//!   exceptions on malformed state shapes.
//! * `os.path.*` helpers are reproduced with POSIX semantics.

use std::fmt;

use serde_json::{json, Map, Value};

use crate::utils::py_json;
use crate::{log_info, log_warn};

pub const DEFAULT_CONFIG_PATH: &str = ".hercules/monitor.yaml";
pub const DEFAULT_SUITES_CONFIG: &str = ".hercules/suites.yaml";
pub const DEFAULT_STATE_FILE: &str = ".hercules/monitor_state.json";
pub const NOTIFY_ON_OPTIONS: [&str; 3] = ["always", "failure", "regression"];
/// Python repr of the NOTIFY_ON_OPTIONS tuple, used verbatim in error text.
const NOTIFY_ON_OPTIONS_REPR: &str = "('always', 'failure', 'regression')";
pub const MAX_KEPT_RUNS: usize = 10;
pub const HERCULES_DIR: &str = ".hercules";
pub const SUITE_RUNS_DIR: &str = ".hercules/suite_runs";
pub const PARALLEL_WORKROOT_PREFIX: &str = "parallel_";
pub const DEFAULT_RETENTION_HOURS: i64 = 72;
pub const RETENTION_HOURS_ENV: &str = "HERCULES_RUN_RETENTION_HOURS";
/// Grace window: sweeps must never touch trees younger than this even when
/// HERCULES_RUN_RETENTION_HOURS=0 asks for immediate deletion.
pub const MIN_RETENTION_HOURS: i64 = 1;

/// Domain error carrying the upstream exception class name (`ValueError`,
/// `FileNotFoundError`, `OSError`, `YAMLError`, ...).
#[derive(Debug, Clone)]
pub struct SchedulerError {
    class: &'static str,
    message: String,
}

impl SchedulerError {
    pub fn new(class: &'static str, message: impl Into<String>) -> Self {
        Self { class, message: message.into() }
    }

    pub fn class(&self) -> &'static str {
        self.class
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for SchedulerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

impl std::error::Error for SchedulerError {}

fn yaml_error(message: impl Into<String>) -> SchedulerError {
    SchedulerError::new("YAMLError", message)
}

fn io_error_class(err: &std::io::Error) -> &'static str {
    match err.kind() {
        std::io::ErrorKind::NotFound => "FileNotFoundError",
        std::io::ErrorKind::PermissionDenied => "PermissionError",
        std::io::ErrorKind::InvalidData => "UnicodeDecodeError",
        _ => "OSError",
    }
}

fn path_join(base: &str, name: &str) -> String {
    if base.is_empty() {
        return name.to_string();
    }
    if base.ends_with('/') {
        format!("{}{}", base, name)
    } else {
        format!("{}/{}", base, name)
    }
}

fn isabs(path: &str) -> bool {
    path.starts_with('/')
}

/// `os.path.normpath` (POSIX): collapse duplicate separators, resolve `.` and
/// lexical `..`, return `"."` for the empty path.
fn normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let absolute = path.starts_with('/');
    let mut stack: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                if let Some(top) = stack.last() {
                    if *top != ".." {
                        stack.pop();
                        continue;
                    }
                }
                if !absolute {
                    stack.push("..");
                }
            }
            other => stack.push(other),
        }
    }
    let joined = stack.join("/");
    if absolute {
        format!("/{}", joined)
    } else if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

/// `os.path.abspath`: cwd-join for relative paths, then `normpath`.
fn abspath(path: &str) -> String {
    if path.starts_with('/') {
        normpath(path)
    } else {
        match std::env::current_dir() {
            Ok(cwd) => normpath(&format!("{}/{}", cwd.to_string_lossy(), path)),
            Err(_) => normpath(path),
        }
    }
}

fn dirname(path: &str) -> String {
    match path.rfind('/') {
        Some(idx) => {
            if idx == 0 {
                "/".to_string()
            } else {
                path[..idx].to_string()
            }
        }
        None => String::new(),
    }
}

/// `os.path.realpath` — resolve symlinks where the target exists; paths that
/// do not exist resolve lexically like Python's realpath.
fn realpath_best_effort(path: &str) -> String {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon.to_string_lossy().to_string();
    }
    let abs = abspath(path);
    let mut prefix = abs.clone();
    let mut suffix: Vec<String> = Vec::new();
    loop {
        if std::fs::metadata(&prefix).is_ok() {
            if let Ok(canon) = std::fs::canonicalize(&prefix) {
                let mut result = canon.to_string_lossy().to_string();
                while let Some(part) = suffix.pop() {
                    result = format!("{}/{}", result, part);
                }
                return result;
            }
        }
        match prefix.rfind('/') {
            Some(idx) if idx > 0 => {
                suffix.push(prefix[idx + 1..].to_string());
                prefix = prefix[..idx].to_string();
            }
            _ => return abs,
        }
    }
}

fn path_exists(path: &str) -> bool {
    std::fs::metadata(path).is_ok()
}

/// Python truthiness of a JSON-decoded value (`bool(obj)`).
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => py_json::number_truthy(n),
        Value::String(s) => !s.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// Python `type(obj).__name__` for a JSON-decoded value.
fn python_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) => py_json::number_type_name(n),
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// Python `repr(float)` — shortest round-trip digits, positional when the
/// decimal exponent is within `[-4, 16)`, scientific otherwise (`1e+21`,
/// `1.5e-07`).
fn python_repr_f64(x: f64) -> String {
    if x.is_nan() {
        return "nan".to_string();
    }
    if x.is_infinite() {
        return if x < 0.0 { "-inf".to_string() } else { "inf".to_string() };
    }
    let neg = x < 0.0 || (x == 0.0 && x.is_sign_negative());
    let a = x.abs();
    if a == 0.0 {
        return if neg { "-0.0".to_string() } else { "0.0".to_string() };
    }
    let sci = format!("{:e}", a);
    let (mant, exp_str) = match sci.split_once('e') {
        Some((m, e)) => (m.to_string(), e.to_string()),
        None => (sci.clone(), "0".to_string()),
    };
    let exp10: i64 = exp_str.parse().unwrap_or(0);
    let raw_digits: String = mant.chars().filter(|c| *c != '.').collect();
    let trimmed = raw_digits.trim_end_matches('0');
    let digits = if trimmed.is_empty() { "0" } else { trimmed };

    let mut out = String::new();
    if neg {
        out.push('-');
    }
    if (-4..16).contains(&exp10) {
        if exp10 < 0 {
            out.push_str("0.");
            for _ in 0..(-exp10 - 1) {
                out.push('0');
            }
            out.push_str(digits);
        } else {
            // Positional form: the decimal point sits after exp10+1 digits
            // (mantissa is in d.ddd form).
            let point = (exp10 + 1) as usize;
            if digits.len() > point {
                out.push_str(&digits[..point]);
                out.push('.');
                out.push_str(&digits[point..]);
            } else {
                out.push_str(digits);
                for _ in 0..(point - digits.len()) {
                    out.push('0');
                }
                out.push_str(".0");
            }
        }
    } else {
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        out.push(if exp10 < 0 { '-' } else { '+' });
        let mag = exp10.abs();
        if mag < 10 {
            out.push('0');
        }
        out.push_str(&mag.to_string());
    }
    out
}

/// Python `str.isprintable()` for a char — bounded, exact for the Cc/Zs/Zl/
/// Zp/Cf ranges reachable through JSON string input (nonprintable = Unicode
/// Other/Separator categories, except the ASCII space).
fn python_char_printable(c: char) -> bool {
    let cp = c as u32;
    match cp {
        0x20 => true,
        0x00..=0x1f | 0x7f..=0x9f => false, // Cc (surrogates never stored raw)
        0xa0 | 0xad | 0x1680 => false,      // Zs / Cf / Zs
        0x2000..=0x200f => false,           // Zs 2000-200a + Cf 200b-200f
        0x2028..=0x202f => false,           // Zl/Zp/Cf 202a-202e/Zs 202f
        0x205f | 0x2060..=0x2064 | 0x3000 | 0xfeff => false,
        0xd800..=0xdfff => false, // surrogate code points (via markers only)
        _ => true,
    }
}

/// Python `repr()` of a string (single quotes preferred); nonprintable
/// encodes a real U+0000 as two NULs and a lone surrogate as
/// `MARK 'u' + 4 hex` — both decode back to the Python-level string before
/// escaping (`'5\x005'` shows ONE escape; a surrogate renders `\ud800`).
fn python_repr_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    let use_double = s.contains('\'') && !s.contains('"');
    let quote = if use_double { '"' } else { '\'' };
    out.push(quote);
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == py_json::MARK {
            if chars.get(i + 1) == Some(&py_json::MARK) {
                out.push_str("\\x00");
                i += 2;
                continue;
            }
            if i + 5 < chars.len() && chars[i + 1] == 'u' {
                let hex: String = chars[i + 2..i + 6].iter().collect();
                if let Ok(cp) = u32::from_str_radix(&hex, 16) {
                    if (0xD800..=0xDFFF).contains(&cp) {
                        out.push_str(&format!("\\u{:04x}", cp));
                        i += 6;
                        continue;
                    }
                }
            }
            // Defensive: a lone MARK (never produced by the parser) renders
            // like a bare NUL.
            out.push_str("\\x00");
            i += 1;
            continue;
        }
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if !python_char_printable(c) => {
                let cp = c as u32;
                if cp < 0x100 {
                    out.push_str(&format!("\\x{:02x}", cp));
                } else if cp < 0x10000 {
                    out.push_str(&format!("\\u{:04x}", cp));
                } else {
                    out.push_str(&format!("\\U{:08x}", cp));
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    out.push(quote);
    out
}

/// Python `str()` of a JSON-decoded value; containers render as Python
/// literals (best-effort; the reachable surface passes strings).
fn python_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        // nan/inf/-inf, floats via Python repr.
        Value::Number(n) => py_json::py_repr_number(n),
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(python_repr).collect();
            format!("[{}]", inner.join(", "))
        }
        Value::Object(map) => {
            let inner: Vec<String> = map
                .iter()
                .map(|(k, val)| format!("{}: {}", python_repr_str(k), python_repr(val)))
                .collect();
            format!("{{{}}}", inner.join(", "))
        }
    }
}

/// Python `repr()` of a JSON-decoded value.
fn python_repr(v: &Value) -> String {
    match v {
        Value::String(s) => python_repr_str(s),
        other => python_str(other),
    }
}

/// Unicode Nd (decimal digit) ranges as `(start, end, base)`: the digit value
/// of `c` is `c as u32 - base` when `start <= c as u32 <= end`. Generated from
/// contiguous runs so `int(str)` accepts all Unicode decimal digits Python accepts
/// (`"٥"` → 5, `"１２３"` → 123, `"٥5"` → 55) and rejects look-alikes
/// (`"²"`, `"Ⅴ"` — Nl/No, not Nd).
const UNICODE_ND_RANGES: [(u32, u32, u32); 76] = [
    (0x0030, 0x0039, 0x0030),
    (0x0660, 0x0669, 0x0660),
    (0x06F0, 0x06F9, 0x06F0),
    (0x07C0, 0x07C9, 0x07C0),
    (0x0966, 0x096F, 0x0966),
    (0x09E6, 0x09EF, 0x09E6),
    (0x0A66, 0x0A6F, 0x0A66),
    (0x0AE6, 0x0AEF, 0x0AE6),
    (0x0B66, 0x0B6F, 0x0B66),
    (0x0BE6, 0x0BEF, 0x0BE6),
    (0x0C66, 0x0C6F, 0x0C66),
    (0x0CE6, 0x0CEF, 0x0CE6),
    (0x0D66, 0x0D6F, 0x0D66),
    (0x0DE6, 0x0DEF, 0x0DE6),
    (0x0E50, 0x0E59, 0x0E50),
    (0x0ED0, 0x0ED9, 0x0ED0),
    (0x0F20, 0x0F29, 0x0F20),
    (0x1040, 0x1049, 0x1040),
    (0x1090, 0x1099, 0x1090),
    (0x17E0, 0x17E9, 0x17E0),
    (0x1810, 0x1819, 0x1810),
    (0x1946, 0x194F, 0x1946),
    (0x19D0, 0x19D9, 0x19D0),
    (0x1A80, 0x1A89, 0x1A80),
    (0x1A90, 0x1A99, 0x1A90),
    (0x1B50, 0x1B59, 0x1B50),
    (0x1BB0, 0x1BB9, 0x1BB0),
    (0x1C40, 0x1C49, 0x1C40),
    (0x1C50, 0x1C59, 0x1C50),
    (0xA620, 0xA629, 0xA620),
    (0xA8D0, 0xA8D9, 0xA8D0),
    (0xA900, 0xA909, 0xA900),
    (0xA9D0, 0xA9D9, 0xA9D0),
    (0xA9F0, 0xA9F9, 0xA9F0),
    (0xAA50, 0xAA59, 0xAA50),
    (0xABF0, 0xABF9, 0xABF0),
    (0xFF10, 0xFF19, 0xFF10),
    (0x104A0, 0x104A9, 0x104A0),
    (0x10D30, 0x10D39, 0x10D30),
    (0x10D40, 0x10D49, 0x10D40),
    (0x11066, 0x1106F, 0x11066),
    (0x110F0, 0x110F9, 0x110F0),
    (0x11136, 0x1113F, 0x11136),
    (0x111D0, 0x111D9, 0x111D0),
    (0x112F0, 0x112F9, 0x112F0),
    (0x11450, 0x11459, 0x11450),
    (0x114D0, 0x114D9, 0x114D0),
    (0x11650, 0x11659, 0x11650),
    (0x116C0, 0x116C9, 0x116C0),
    (0x116D0, 0x116D9, 0x116D0),
    (0x116DA, 0x116E3, 0x116DA),
    (0x11730, 0x11739, 0x11730),
    (0x118E0, 0x118E9, 0x118E0),
    (0x11950, 0x11959, 0x11950),
    (0x11BF0, 0x11BF9, 0x11BF0),
    (0x11C50, 0x11C59, 0x11C50),
    (0x11D50, 0x11D59, 0x11D50),
    (0x11DA0, 0x11DA9, 0x11DA0),
    (0x11F50, 0x11F59, 0x11F50),
    (0x16130, 0x16139, 0x16130),
    (0x16A60, 0x16A69, 0x16A60),
    (0x16AC0, 0x16AC9, 0x16AC0),
    (0x16B50, 0x16B59, 0x16B50),
    (0x16D70, 0x16D79, 0x16D70),
    (0x1CCF0, 0x1CCF9, 0x1CCF0),
    (0x1D7CE, 0x1D7D7, 0x1D7CE),
    (0x1D7D8, 0x1D7E1, 0x1D7D8),
    (0x1D7E2, 0x1D7EB, 0x1D7E2),
    (0x1D7EC, 0x1D7F5, 0x1D7EC),
    (0x1D7F6, 0x1D7FF, 0x1D7F6),
    (0x1E140, 0x1E149, 0x1E140),
    (0x1E2F0, 0x1E2F9, 0x1E2F0),
    (0x1E4F0, 0x1E4F9, 0x1E4F0),
    (0x1E5F1, 0x1E5FA, 0x1E5F1),
    (0x1E950, 0x1E959, 0x1E950),
    (0x1FBF0, 0x1FBF9, 0x1FBF0),
];

/// Return the Unicode decimal digit (`Nd`) numeric value of `c` per CPython `Py_UNICODE_TODECIMAL`.
pub fn python_digit_value(c: char) -> Option<u32> {
    let cp = c as u32;
    // Fast path: ASCII digits (the overwhelmingly common case).
    if (b'0' as u32..=b'9' as u32).contains(&cp) {
        return Some(cp - b'0' as u32);
    }
    for &(start, end, base) in &UNICODE_ND_RANGES {
        if cp < start {
            break; // ranges are sorted by start
        }
        if cp <= end {
            return Some(cp - base);
        }
    }
    None
}

pub fn python_int_from_str_checked(raw: &str) -> Result<py_json::big::Big, SchedulerError> {
    let invalid = || {
        SchedulerError::new(
            "ValueError",
            format!("invalid literal for int() with base 10: {}", python_repr_str(raw)),
        )
    };
    let s = raw.trim();
    let (sign_len, neg) = match s.strip_prefix(['+', '-']) {
        Some(_) => (1usize, s.starts_with('-')),
        None => (0usize, false),
    };
    let body = &s[sign_len..];
    if body.is_empty() {
        // `int("")`, `int("   ")`, `int("+")` → ValueError (bool("") is False,
        // so `or 0` only masks the EMPTY summary field, never this call).
        return Err(invalid());
    }
    let chars: Vec<char> = s.chars().collect();
    if s.contains('_') {
        // Underscore rule is on the full literal: an underscore must sit
        // between two digits (`1_0` ok; `_1`, `1_`, `1__0` invalid; Unicode
        // Nd digits count as digit neighbors, like CPython PEP 515).
        for (i, c) in chars.iter().enumerate() {
            if *c == '_' {
                let prev_digit = i > 0 && python_digit_value(chars[i - 1]).is_some();
                let next_digit = i + 1 < chars.len() && python_digit_value(chars[i + 1]).is_some();
                if !prev_digit || !next_digit {
                    return Err(invalid());
                }
            }
        }
    }
    let mut digits = String::with_capacity(body.len() + 1);
    if neg {
        digits.push('-');
    }
    for c in body.chars() {
        if c == '_' {
            continue;
        }
        match python_digit_value(c) {
            Some(d) => digits.push((b'0' + d as u8) as char),
            None => return Err(invalid()),
        }
    }
    py_json::big::Big::parse_signed_digits(&digits).ok_or_else(invalid)
}

fn python_int_from_str(raw: &str) -> Option<py_json::big::Big> {
    python_int_from_str_checked(raw).ok()
}

fn python_float_from_str(raw: &str) -> Option<f64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let cleaned: String = if s.contains('_') {
        let chars: Vec<char> = s.chars().collect();
        for (i, c) in chars.iter().enumerate() {
            if *c == '_' {
                let prev_digit = i > 0 && chars[i - 1].is_ascii_digit();
                let next_digit = i + 1 < chars.len() && chars[i + 1].is_ascii_digit();
                if !prev_digit || !next_digit {
                    return None;
                }
            }
        }
        s.replace('_', "")
    } else {
        s.to_string()
    };
    cleaned.parse::<f64>().ok()
}

/// Python `int(value)` on a JSON-decoded value (truncation toward zero for
/// floats; `ValueError`/`TypeError` paths map to `None`).
fn python_int_from_value(v: &Value) -> Option<i64> {
    match v {
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).ok()
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    Some(f.trunc() as i64)
                } else {
                    None // int(nan)/int(inf) raise ValueError/OverflowError
                }
            } else {
                None
            }
        }
        Value::String(s) => {
            python_int_from_str(s).and_then(|b| b.to_i64())
        }
        _ => None,
    }
}

fn python_float_from_value(v: &Value) -> Option<f64> {
    match v {
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i as f64)
            } else if let Some(u) = n.as_u64() {
                Some(u as f64)
            } else {
                n.as_f64()
            }
        }
        Value::String(s) => python_float_from_str(s),
        _ => None,
    }
}

/// `int(summary.get(key, 0) or 0)` semantics: falsy values yield 0; truthy
/// values are `int()`-coerced (would-be ValueError/TypeError crashes yield 0,
/// a documented deviation for the fixed f64/Value signatures).
fn int_or_zero(v: Option<&Value>) -> i64 {
    match v {
        Some(val) if truthy(val) => python_int_from_value(val).unwrap_or(0),
        _ => 0,
    }
}

// ---------------------------------------------------------------------------
// YAML subset (hand-rolled — see module docs).
// ---------------------------------------------------------------------------

/// Strip a ` #` trailing comment outside quotes (PyYAML behavior for plain
/// scalars).
fn strip_trailing_comment(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_single = false;
    let mut in_double = false;
    let mut prev_space = true;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if in_double => {
                out.push(c);
                if let Some(n) = chars.next() {
                    out.push(n);
                }
                prev_space = false;
                continue;
            }
            '\'' if !in_double => {
                in_single = !in_single;
            }
            '"' if !in_single => {
                in_double = !in_double;
            }
            '#' if !in_single && !in_double && prev_space => break,
            _ => {}
        }
        out.push(c);
        prev_space = c == ' ' || c == '\t';
    }
    out.trim_end().to_string()
}

/// YAML 1.1 plain-scalar resolution (PyYAML resolver subset).
fn yaml_plain_scalar(s: &str) -> Value {
    let s = s.trim();
    if s.is_empty() || matches!(s, "~" | "null" | "Null" | "NULL") {
        return Value::Null;
    }
    match s.to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" => return Value::Bool(true),
        "false" | "no" | "off" => return Value::Bool(false),
        _ => {}
    }
    if let Some(i) = yaml_scalar_int(s) {
        return json!(i);
    }
    if let Some(f) = yaml_scalar_float(s) {
        // `.inf`/`.nan`/overflowing tokens are real float values (json.dumps
        // emits NaN/Infinity tokens) — Number::from_f64 would render null.
        return Value::Number(py_json::number_from_f64_py(f));
    }
    Value::String(s.to_string())
}

/// PyYAML int resolver subset: decimal/hex/octal/binary with underscores.
fn yaml_scalar_int(s: &str) -> Option<i64> {
    let (sign, rest) = match s.strip_prefix('-') {
        Some(rest) => (-1i64, rest),
        None => (1i64, s.strip_prefix('+').unwrap_or(s)),
    };
    let cleaned = rest.replace('_', "");
    if cleaned.is_empty() {
        return None;
    }
    let parsed = if let Some(hex) = cleaned.strip_prefix("0x").or_else(|| cleaned.strip_prefix("0X")) {
        i64::from_str_radix(hex, 16).ok()
    } else if let Some(oct) = cleaned.strip_prefix("0o").or_else(|| cleaned.strip_prefix("0O")) {
        i64::from_str_radix(oct, 8).ok()
    } else if let Some(bin) = cleaned.strip_prefix("0b").or_else(|| cleaned.strip_prefix("0B")) {
        i64::from_str_radix(bin, 2).ok()
    } else {
        if !cleaned.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        cleaned.parse::<i64>().ok()
    };
    parsed.map(|v| sign * v)
}

/// PyYAML float resolver subset: decimal floats with optional exponent,
/// `.inf`/`.nan` forms.
fn yaml_scalar_float(s: &str) -> Option<f64> {
    let (neg, rest) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let lower = rest.to_ascii_lowercase();
    if lower == ".inf" {
        return Some(if neg { f64::NEG_INFINITY } else { f64::INFINITY });
    }
    if lower == ".nan" {
        return Some(f64::NAN);
    }
    let cleaned = rest.replace('_', "");
    // A plain integer was already handled by the int resolver; require a
    // decimal point or an exponent here.
    if !cleaned.contains('.') && !cleaned.contains('e') && !cleaned.contains('E') {
        return None;
    }
    cleaned.parse::<f64>().ok().map(|f| if neg { -f } else { f })
}

/// Unquote a quoted YAML scalar ('...' with '' escape, "..." with backslash
/// escapes).
fn yaml_unquote(raw: &str) -> Option<String> {
    let bytes: Vec<char> = raw.chars().collect();
    if bytes.len() < 2 {
        return None;
    }
    let (quote, inner): (char, String) = match (bytes[0], bytes[bytes.len() - 1]) {
        ('\'', '\'') => ('\'', bytes[1..bytes.len() - 1].iter().collect()),
        ('"', '"') => ('"', bytes[1..bytes.len() - 1].iter().collect()),
        _ => return None,
    };
    if quote == '\'' {
        return Some(inner.replace("''", "'"));
    }
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('0') => out.push('\0'),
            Some('\\') => out.push('\\'),
            Some('"') => out.push('"'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    Some(out)
}

/// Resolve a scalar token (quoted or plain) to its JSON value.
fn yaml_scalar_value(raw: &str) -> Result<Value, SchedulerError> {
    let trimmed = raw.trim();
    if trimmed.starts_with('[') && trimmed.ends_with(']') {
        return yaml_flow_sequence(trimmed);
    }
    if let Some(unq) = yaml_unquote(trimmed) {
        return Ok(Value::String(unq));
    }
    Ok(yaml_plain_scalar(trimmed))
}

/// Flow sequence `[a, b, c]` with quote-aware top-level comma splitting
/// (nested flow collections recurse through [`yaml_scalar_value`]).
fn yaml_flow_sequence(raw: &str) -> Result<Value, SchedulerError> {
    let inner = &raw[1..raw.len() - 1];
    let mut items: Vec<Value> = Vec::new();
    let mut depth = 0i64;
    let mut in_single = false;
    let mut in_double = false;
    let mut current = String::new();
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if in_double => {
                current.push(c);
                if let Some(n) = chars.next() {
                    current.push(n);
                }
                continue;
            }
            '\'' if !in_double => {
                in_single = !in_single;
                current.push(c);
            }
            '"' if !in_single => {
                in_double = !in_double;
                current.push(c);
            }
            '[' if !in_single && !in_double => {
                depth += 1;
                current.push(c);
            }
            ']' if !in_single && !in_double => {
                depth -= 1;
                current.push(c);
            }
            ',' if !in_single && !in_double && depth == 0 => {
                let item = current.trim().to_string();
                if !item.is_empty() {
                    items.push(yaml_scalar_value(&item)?);
                }
                current.clear();
            }
            _ => current.push(c),
        }
    }
    if in_single || in_double || depth != 0 {
        return Err(yaml_error("unterminated flow sequence"));
    }
    let item = current.trim().to_string();
    if !item.is_empty() {
        items.push(yaml_scalar_value(&item)?);
    }
    Ok(Value::Array(items))
}

/// Split `key: value` on the first `: ` separator (or a trailing `:`),
/// honoring quoted keys.
fn yaml_split_key(content: &str) -> Option<(String, String)> {
    let chars: Vec<char> = content.chars().collect();
    if chars.first() == Some(&'\'') || chars.first() == Some(&'"') {
        let quote = chars[0];
        let mut i = 1usize;
        while i < chars.len() {
            if quote == '\'' && chars[i] == '\'' {
                if i + 1 < chars.len() && chars[i + 1] == '\'' {
                    i += 2;
                    continue;
                }
                break;
            }
            if quote == '"' && chars[i] == '\\' {
                i += 2;
                continue;
            }
            if quote == '"' && chars[i] == '"' {
                break;
            }
            i += 1;
        }
        if i >= chars.len() {
            return None;
        }
        let key: String = chars[1..i].iter().collect();
        let key = if quote == '\'' { key.replace("''", "'") } else { key };
        let mut rest = String::new();
        // Expect optional whitespace then ':'.
        let mut j = i + 1;
        while j < chars.len() && chars[j] == ' ' {
            j += 1;
        }
        if j >= chars.len() || chars[j] != ':' {
            return None;
        }
        j += 1;
        if j < chars.len() {
            if chars[j] != ' ' {
                return None;
            }
            rest = chars[j..].iter().collect();
        }
        return Some((key.trim().to_string(), rest.trim().to_string()));
    }
    let mut idx: Option<usize> = None;
    let chars: Vec<char> = content.chars().collect();
    for (i, c) in chars.iter().enumerate() {
        if *c == ':' && (i + 1 == chars.len() || chars[i + 1] == ' ') {
            idx = Some(i);
            break;
        }
    }
    let idx = idx?;
    let key: String = chars[..idx].iter().collect();
    let rest: String = if idx + 1 < chars.len() {
        chars[idx + 1..].iter().collect()
    } else {
        String::new()
    };
    Some((key.trim().to_string(), rest.trim().to_string()))
}

/// Parse a block of lines at `indent` into a Value (mapping/sequence/scalar).
fn yaml_parse_block(lines: &[(usize, String)], idx: usize, indent: usize) -> Result<(Value, usize), SchedulerError> {
    if idx >= lines.len() {
        return Ok((Value::Null, idx));
    }
    if lines[idx].1.starts_with("- ") || lines[idx].1 == "-" {
        // Block sequence of scalars.
        let mut items = Vec::new();
        let mut i = idx;
        while i < lines.len() && lines[i].0 == indent && (lines[i].1.starts_with("- ") || lines[i].1 == "-") {
            let item = lines[i].1.strip_prefix("- ").unwrap_or("").trim().to_string();
            if item.is_empty() {
                return Err(yaml_error("nested block items are outside the supported YAML subset"));
            }
            items.push(yaml_scalar_value(&item)?);
            i += 1;
        }
        return Ok((Value::Array(items), i));
    }

    let mut map = Map::new();
    let mut i = idx;
    while i < lines.len() {
        let (line_indent, content) = (&lines[i].0, &lines[i].1);
        if *line_indent < indent {
            break;
        }
        if *line_indent > indent {
            return Err(yaml_error(format!("unexpected indentation at '{}'", content)));
        }
        let (key, rest) = yaml_split_key(content)
            .ok_or_else(|| yaml_error(format!("could not find expected ':' in '{}'", content)))?;
        if rest.is_empty() {
            // Child block or null.
            if i + 1 < lines.len() && lines[i + 1].0 > indent {
                let (child, next) = yaml_parse_block(lines, i + 1, lines[i + 1].0)?;
                map.insert(key, child);
                i = next;
            } else {
                map.insert(key, Value::Null);
                i += 1;
            }
        } else {
            map.insert(key, yaml_scalar_value(&rest)?);
            i += 1;
        }
    }
    Ok((Value::Object(map), i))
}

/// `yaml.safe_load` replacement over the documented subset: top-level
/// mapping/sequence/scalar; values are scalars, nested scalar mappings, block
/// sequences of scalars or flow sequences; PyYAML 1.1 scalar resolution.
fn yaml_safe_load(text: &str) -> Result<Value, SchedulerError> {
    let mut lines: Vec<(usize, String)> = Vec::new();
    for raw_line in text.split('\n') {
        let without_comment = strip_trailing_comment(raw_line);
        let indent = without_comment.len() - without_comment.trim_start_matches(' ').len();
        let content = without_comment.trim_start_matches(' ').to_string();
        if content.starts_with('\t') {
            return Err(yaml_error("tab characters in indentation are outside the supported YAML subset"));
        }
        if content.is_empty() || content.starts_with('#') {
            continue;
        }
        lines.push((indent, content.trim_end().to_string()));
    }
    if lines.is_empty() {
        // yaml.safe_load("") -> None
        return Ok(Value::Null);
    }
    // A single bare scalar document (no ':' and no sequence dash) parses like
    // yaml.safe_load would: a plain scalar value, not a mapping.
    if !lines[0].1.starts_with("- ") && lines[0].1 != "-" && yaml_split_key(&lines[0].1).is_none() {
        if lines.len() == 1 {
            return yaml_scalar_value(&lines[0].1);
        }
        return Err(yaml_error("multi-line scalar documents are outside the supported YAML subset"));
    }
    let (value, _next) = yaml_parse_block(&lines, 0, lines[0].0)?;
    Ok(value)
}

// ---------------------------------------------------------------------------
// Config path resolution (upstream suites.resolve_config_path, shared).
// ---------------------------------------------------------------------------

/// Anchor a configured path: absolute as-is, else config dir, else cwd.
///
/// Paths that exist nowhere are returned cwd-relative so downstream code can
/// raise a precise error naming the missing path. (1:1 port of upstream
/// `orchestrator/suites.py::resolve_config_path`, shared with the scheduler.)
fn resolve_config_path(entry: &str, config_dir: &str) -> String {
    if isabs(entry) {
        return entry.to_string();
    }
    let anchored = normpath(&path_join(config_dir, entry));
    if path_exists(&anchored) {
        return abspath(&anchored);
    }
    if path_exists(entry) {
        return abspath(entry);
    }
    entry.to_string()
}

/// Resolve the `state_file` entry: absolute as-is, relative to the monitor
/// YAML's directory.
///
/// A relative state file that already exists in the YAML's directory, or (for
/// state written by older versions) in the cwd, keeps being used. One that
/// exists nowhere is created next to the YAML, never wherever the daemon
/// happened to be started from. The default (no `state_file` key) stays
/// relative to the cwd, i.e. the project root.
pub fn _resolve_state_file(data: &Value, config_dir: &str) -> String {
    let entry_opt = data.as_object().and_then(|map| map.get("state_file"));
    let entry = match entry_opt {
        None | Some(Value::Null) => return resolve_config_path(DEFAULT_STATE_FILE, config_dir),
        Some(value) => python_str(value),
    };
    let resolved = resolve_config_path(&entry, config_dir);
    if isabs(&resolved) {
        return resolved;
    }
    // An entry that already names a path inside the YAML's own directory when
    // read from the cwd must not be nested a second time under that directory.
    let from_cwd = abspath(&entry);
    if realpath_best_effort(&dirname(&from_cwd)) == realpath_best_effort(config_dir) {
        return from_cwd;
    }
    normpath(&path_join(config_dir, &entry))
}

/// Load and validate a monitor YAML file; returns a normalized config dict.
pub fn load_monitor_config(path: &str) -> Result<Value, SchedulerError> {
    let is_file = std::fs::metadata(path).map(|m| m.is_file()).unwrap_or(false);
    if !is_file {
        return Err(SchedulerError::new(
            "FileNotFoundError",
            format!("Monitor config not found: {}", path),
        ));
    }
    let text = std::fs::read_to_string(path)
        .map_err(|err| SchedulerError::new(io_error_class(&err), format!("{}", err)))?;
    let data = yaml_safe_load(&text)?;
    if !data.is_object() {
        return Err(SchedulerError::new(
            "ValueError",
            format!(
                "Monitor config {} must be a mapping, got: {}",
                path,
                python_type_name(&data)
            ),
        ));
    }
    let map = data.as_object().cloned().unwrap_or_default();

    let config_dir = dirname(&abspath(path));

    let suites_valid = match map.get("suites") {
        Some(Value::Array(items)) => !items.is_empty() && items.iter().all(|item| item.is_string()),
        _ => false,
    };
    if !suites_valid {
        return Err(SchedulerError::new(
            "ValueError",
            format!("Monitor config {}: 'suites' must be a non-empty list of suite names.", path),
        ));
    }
    let suites_list: Vec<Value> = map
        .get("suites")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let notify_on = map.get("notify_on").cloned().unwrap_or(json!("regression"));
    let notify_on_ok = notify_on.as_str().map(|s| NOTIFY_ON_OPTIONS.contains(&s)).unwrap_or(false);
    if !notify_on_ok {
        return Err(SchedulerError::new(
            "ValueError",
            format!(
                "Monitor config {}: 'notify_on' must be one of {}, got: {}.",
                path,
                NOTIFY_ON_OPTIONS_REPR,
                python_repr(&notify_on)
            ),
        ));
    }

    let interval_raw = map.get("interval_hours").cloned().unwrap_or(json!(24));
    let interval_hours = match python_float_from_value(&interval_raw) {
        Some(f) => f,
        None => {
            return Err(SchedulerError::new(
                "ValueError",
                format!(
                    "Monitor config {}: 'interval_hours' must be a number, got: {}.",
                    path,
                    python_repr(&interval_raw)
                ),
            ))
        }
    };
    if interval_hours <= 0.0 {
        return Err(SchedulerError::new(
            "ValueError",
            format!(
                "Monitor config {}: 'interval_hours' must be positive, got: {}.",
                path,
                python_repr_f64(interval_hours)
            ),
        ));
    }

    if let Some(webhook) = map.get("webhook_url") {
        if !webhook.is_null() && !webhook.is_string() {
            return Err(SchedulerError::new(
                "ValueError",
                format!("Monitor config {}: 'webhook_url' must be a string URL.", path),
            ));
        }
    }
    let webhook_url = map
        .get("webhook_url")
        .filter(|v| !v.is_null())
        .and_then(|v| v.as_str())
        .map(String::from);

    let baseline = map.get("baseline").cloned().unwrap_or(json!("last_run"));
    let baseline_ok = baseline.as_str().map(|s| !s.is_empty()).unwrap_or(false);
    if !baseline_ok {
        return Err(SchedulerError::new(
            "ValueError",
            format!("Monitor config {}: 'baseline' must be 'last_run' or a run_id string.", path),
        ));
    }

    let config_entry = match map.get("config") {
        Some(value) => python_str(value),
        None => DEFAULT_SUITES_CONFIG.to_string(),
    };

    Ok(json!({
        "suites": suites_list,
        "config": resolve_config_path(&config_entry, &config_dir),
        "interval_hours": Value::Number(py_json::number_from_f64_py(interval_hours)),
        "webhook_url": webhook_url.map(Value::String).unwrap_or(Value::Null),
        "notify_on": notify_on,
        "baseline": baseline,
        "state_file": _resolve_state_file(&Value::Object(map), &config_dir),
        "config_path": abspath(path),
    }))
}

/// Load the monitor state JSON; missing or corrupt files yield `{}`.
pub fn load_state(path: &str) -> Value {
    let is_file = std::fs::metadata(path).map(|m| m.is_file()).unwrap_or(false);
    if !is_file {
        return json!({});
    }
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) => {
            log_warn!("Could not read monitor state {} ({}); starting fresh.", path, err);
            return json!({});
        }
    };
    match crate::utils::py_json::parse(&text) {
        Ok(state) if state.is_object() => state,
        Ok(_) => json!({}),
        Err(err) => {
            log_warn!("Could not read monitor state {} ({}); starting fresh.", path, err);
            json!({})
        }
    }
}

/// Recursively sort object keys (Python `json.dump(..., sort_keys=True)`).
fn sort_json_keys(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut keys: Vec<String> = map.keys().cloned().collect();
            keys.sort();
            let mut out = Map::new();
            for key in keys {
                if let Some(val) = map.get(&key) {
                    out.insert(key, sort_json_keys(val));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(sort_json_keys).collect()),
        other => other.clone(),
    }
}

/// Persist the monitor state JSON atomically (tmp file + `os.replace`).
///
/// A crash mid-write can never truncate the previous state (which holds the
/// regression baseline): readers either see the old file or the new one,
/// never a partial write. Serialized like Python's
/// `json.dump(state, indent=2, sort_keys=True)`.
pub fn save_state(path: &str, state: &Value) -> Result<(), SchedulerError> {
    let parent = dirname(&abspath(path));
    if !parent.is_empty() {
        std::fs::create_dir_all(&parent)
            .map_err(|err| SchedulerError::new(io_error_class(&err), format!("{}", err)))?;
    }
    let tmp_path = format!("{}.tmp", path);
    let result = (|| -> Result<(), SchedulerError> {
        let sorted = sort_json_keys(state);
        let payload = serde_json::to_string_pretty(&sorted)
            .map_err(|err| SchedulerError::new("ValueError", format!("{}", err)))?;
        std::fs::write(&tmp_path, payload.as_bytes())
            .map_err(|err| SchedulerError::new(io_error_class(&err), format!("{}", err)))?;
        std::fs::rename(&tmp_path, path)
            .map_err(|err| SchedulerError::new(io_error_class(&err), format!("{}", err)))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    result
}

/// Retention window for old suite_runs trees (`HERCULES_RUN_RETENTION_HOURS`,
/// default 72).
///
/// `0` is a valid parse result ("delete as soon as possible"); the sweep
/// itself never deletes trees younger than [`MIN_RETENTION_HOURS`] (1 hour)
/// so a concurrent manual suite run cannot lose its workspace mid-run.
pub fn retention_hours() -> i64 {
    let raw = std::env::var(RETENTION_HOURS_ENV).unwrap_or_default();
    match python_int_from_str(raw.trim()).and_then(|b| b.to_i64()) {
        Some(hours) => hours.max(0),
        None => DEFAULT_RETENTION_HOURS,
    }
}

fn current_unix_time_f64() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Remove directories in `base_dir` (optionally only `name_prefix*`) older
/// than `hours`; returns the removed paths.
fn _sweep_old_trees(base_dir: &str, hours: i64, name_prefix: &str) -> Vec<String> {
    let is_dir = std::fs::metadata(base_dir).map(|m| m.is_dir()).unwrap_or(false);
    if !is_dir {
        return Vec::new();
    }
    let cutoff = current_unix_time_f64() - hours as f64 * 3600.0;
    let mut removed: Vec<String> = Vec::new();
    let mut names: Vec<String> = match std::fs::read_dir(base_dir) {
        Ok(entries) => entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect(),
        Err(_) => return Vec::new(),
    };
    names.sort();
    for name in names {
        if !name_prefix.is_empty() && !name.starts_with(name_prefix) {
            continue;
        }
        let path = path_join(base_dir, &name);
        let is_dir = std::fs::metadata(&path).map(|m| m.is_dir()).unwrap_or(false);
        if !is_dir {
            continue;
        }
        let mtime = match std::fs::metadata(&path).and_then(|meta| meta.modified()) {
            Ok(t) => t
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0),
            Err(_) => continue,
        };
        if mtime <= cutoff {
            let _ = std::fs::remove_dir_all(&path); // shutil.rmtree(..., ignore_errors=True)
            if !path_exists(&path) {
                removed.push(path);
            }
        }
    }
    removed
}

/// `max(retention_hours_override or retention_hours(), MIN_RETENTION_HOURS)`.
pub fn _effective_retention_hours(retention_hours_override: Option<i64>) -> i64 {
    let hours = match retention_hours_override {
        Some(hours) => hours,
        None => retention_hours(),
    };
    hours.max(MIN_RETENTION_HOURS)
}

/// Delete `suite_runs/` trees older than the retention window; returns
/// removed paths.
///
/// Only directories strictly older than the cutoff are removed; the cutoff
/// never lands within the last hour (`max(hours, 1)`) so a retention of `0`
/// cannot sweep away a concurrent run's seconds-old tree. Failures to remove
/// are ignored so monitoring never breaks over cleanup.
pub fn sweep_old_suite_runs(
    base_dir: Option<&str>,
    retention_hours_override: Option<i64>,
) -> Result<Vec<String>, SchedulerError> {
    let base = match base_dir {
        Some(base) => base.to_string(),
        None => {
            let cwd = std::env::current_dir()
                .map_err(|err| SchedulerError::new(io_error_class(&err), format!("{}", err)))?;
            path_join(&cwd.to_string_lossy(), SUITE_RUNS_DIR)
        }
    };
    let hours = _effective_retention_hours(retention_hours_override);
    let removed = _sweep_old_trees(&base, hours, "");
    if !removed.is_empty() {
        log_info!(
            "Retention sweep removed {} old suite run tree(s) older than {}h from {}",
            removed.len(),
            hours,
            base
        );
    }
    Ok(removed)
}

/// Delete `.hercules/parallel_*` workroots (hercules-run-manager) older than
/// the retention window. Same window and 1-hour floor as
/// [`sweep_old_suite_runs`]. Never raises (returns an Err only when the cwd
/// cannot be determined, like upstream's `os.getcwd()`).
pub fn sweep_old_parallel_workroots(
    base_dir: Option<&str>,
    retention_hours_override: Option<i64>,
) -> Result<Vec<String>, SchedulerError> {
    let base = match base_dir {
        Some(base) => base.to_string(),
        None => {
            let cwd = std::env::current_dir()
                .map_err(|err| SchedulerError::new(io_error_class(&err), format!("{}", err)))?;
            path_join(&cwd.to_string_lossy(), HERCULES_DIR)
        }
    };
    let hours = _effective_retention_hours(retention_hours_override);
    let removed = _sweep_old_trees(&base, hours, PARALLEL_WORKROOT_PREFIX);
    if !removed.is_empty() {
        log_info!(
            "Retention sweep removed {} old parallel workroot(s) older than {}h from {}",
            removed.len(),
            hours,
            base
        );
    }
    Ok(removed)
}

pub fn _scenario_map(summary: Option<&Value>) -> Value {
    match scenario_map_checked(summary) {
        Ok(v) => v,
        Err(_) => Value::Object(Map::new()),
    }
}

fn attr_get_error_t(t: &str) -> SchedulerError {
    SchedulerError::new("AttributeError", format!("'{}' object has no attribute 'get'", t))
}

fn attr_get_error(v: &Value) -> SchedulerError {
    attr_get_error_t(python_type_name(v))
}

fn not_iterable_error(v: &Value) -> SchedulerError {
    SchedulerError::new(
        "TypeError",
        format!("'{}' object is not iterable", python_type_name(v)),
    )
}

fn aggregate_per_scenario_entries(aggregate: &Value) -> Result<&Vec<Value>, SchedulerError> {
    let obj = match aggregate.as_object() {
        Some(obj) => obj,
        None => {
            if !truthy(aggregate) {
                // `(aggregate or {})` → `{}` → `.get` → None → `or []`.
                static EMPTY: Vec<Value> = Vec::new();
                return Ok(&EMPTY);
            }
            return Err(attr_get_error(aggregate));
        }
    };
    match obj.get("per_scenario") {
        None => {
            static EMPTY: Vec<Value> = Vec::new();
            Ok(&EMPTY)
        }
        Some(v) if !truthy(v) => {
            // `per_scenario or []` masks falsy shapes (None/{}/[]/""/0/false).
            static EMPTY: Vec<Value> = Vec::new();
            Ok(&EMPTY)
        }
        Some(Value::Array(entries)) => Ok(entries),
        Some(Value::String(_)) | Some(Value::Object(_)) => {
            // Iterating a str yields chars, a dict yields keys — every
            // element then fails `.get('scenario')` with the str error.
            Err(attr_get_error_t("str"))
        }
        Some(other) => Err(not_iterable_error(other)),
    }
}

fn scenario_map_internal_checked(summary: Option<&Value>) -> Result<Map<String, Value>, SchedulerError> {
    let mut mapping: Map<String, Value> = Map::new();
    let summary = match summary {
        Some(summary) => summary,
        None => return Ok(mapping),
    };
    let map = match summary.as_object() {
        Some(map) => map,
        // `if not summary` — falsy values (None/""/0/[]/{}) never reach .get;
        // truthy non-dicts raise in ensure_summary_dict first.
        None => return Ok(mapping),
    };
    // for suite_name, aggregate in (summary.get("suites") or {}).items()
    if let Some(suites) = map.get("suites") {
        if truthy(suites) {
            let suites_map = match suites.as_object() {
                Some(m) => m,
                None => {
                    return Err(SchedulerError::new(
                        "AttributeError",
                        format!("'{}' object has no attribute 'items'", python_type_name(suites)),
                    ))
                }
            };
            for (suite_name, aggregate) in suites_map.iter() {
                for entry in aggregate_per_scenario_entries(aggregate)? {
                    let entry_obj = match entry.as_object() {
                        Some(o) => o,
                        None => return Err(attr_get_error(entry)),
                    };
                    let scenario = entry_obj.get("scenario").cloned().unwrap_or(Value::Null);
                    let ok = entry_obj.get("ok").map(truthy).unwrap_or(false);
                    mapping.insert(
                        format!("{}::{}", suite_name, python_str(&scenario)),
                        Value::Bool(ok),
                    );
                }
            }
        }
    }
    // for entry in summary.get("per_scenario") or []
    if let Some(per_scenario) = map.get("per_scenario") {
        if truthy(per_scenario) {
            let entries = match per_scenario.as_array() {
                Some(entries) => entries,
                None => match per_scenario {
                    Value::String(_) | Value::Object(_) => {
                        // Iterating a str yields chars, a dict yields keys —
                        // every element then fails `.get('scenario')`.
                        return Err(attr_get_error_t("str"));
                    }
                    _ => return Err(not_iterable_error(per_scenario)),
                },
            };
            for entry in entries {
                let entry_obj = match entry.as_object() {
                    Some(o) => o,
                    None => return Err(attr_get_error(entry)),
                };
                let scenario = entry_obj.get("scenario").cloned().unwrap_or(Value::Null);
                let ok = entry_obj.get("ok").map(truthy).unwrap_or(false);
                mapping.insert(python_str(&scenario), Value::Bool(ok));
            }
        }
    }
    Ok(mapping)
}

fn py_int_big(v: Option<&Value>) -> Result<py_json::big::Big, SchedulerError> {
    let v = match v {
        None => return Ok(py_json::big::Big::zero()),
        Some(v) => v,
    };
    if !truthy(v) {
        return Ok(py_json::big::Big::zero());
    }
    match v {
        Value::Number(n) => match py_json::number_kind(n) {
            py_json::NumKind::Special => {
                if py_json::number_raw(n) == "NaN" {
                    Err(SchedulerError::new(
                        "ValueError",
                        "cannot convert float NaN to integer",
                    ))
                } else {
                    Err(SchedulerError::new(
                        "OverflowError",
                        "cannot convert float infinity to integer",
                    ))
                }
            }
            py_json::NumKind::Int => {
                // Stored int tokens are normalized digit strings (`-0` → `0`).
                Ok(py_json::big::Big::parse_signed_digits(py_json::number_raw(n))
                    .unwrap_or_else(py_json::big::Big::zero))
            }
            _ => {
                // Float token: `int(f)` truncates toward zero, exactly.
                let f = py_json::number_raw(n).parse::<f64>().unwrap_or(f64::NAN);
                Ok(py_json::big::Big::from_f64_trunc(f)
                    .unwrap_or_else(py_json::big::Big::zero))
            }
        },
        Value::Bool(b) => Ok(py_json::big::Big::from_i64(if *b { 1 } else { 0 })),
        Value::String(s) => python_int_from_str_checked(s),
        Value::Null => Ok(py_json::big::Big::zero()),
        Value::Array(_) | Value::Object(_) => Err(SchedulerError::new(
            "TypeError",
            format!(
                "int() argument must be a string, a bytes-like object or a real number, not '{}'",
                python_type_name(v),
            ),
        )),
    }
}

fn ensure_summary_dict(v: &Value) -> Result<(), SchedulerError> {
    if !v.is_object() && truthy(v) {
        return Err(SchedulerError::new(
            "AttributeError",
            format!("'{}' object has no attribute 'get'", python_type_name(v)),
        ));
    }
    Ok(())
}

pub fn pass_rate_checked(summary: Option<&Value>) -> Result<f64, SchedulerError> {
    let summary = match summary {
        Some(summary) => summary,
        None => return Ok(0.0),
    };
    ensure_summary_dict(summary)?;
    let map = match summary.as_object() {
        Some(map) => map,
        // Falsy non-dict (`[]`, `""`) → 0.0 (`if not summary` in Python).
        None => return Ok(0.0),
    };
    let total = py_int_big(map.get("total"))?;
    if total.is_zero() || total.is_negative() {
        return Ok(0.0);
    }
    let passed = py_int_big(map.get("passed"))?;
    py_json::big::big_div_round_f64(&passed, &total).map_err(|e| match e {
        py_json::big::BigDivError::Overflow => SchedulerError::new(
            "OverflowError",
            "integer division result too large for a float",
        ),
        py_json::big::BigDivError::ZeroDivision => {
            SchedulerError::new("ZeroDivisionError", "division by zero")
        }
    })
}

pub fn scenario_map_checked(summary: Option<&Value>) -> Result<Value, SchedulerError> {
    if let Some(s) = summary {
        ensure_summary_dict(s)?;
    }
    Ok(Value::Object(scenario_map_internal_checked(summary)?))
}

pub fn evaluate_regression_checked(
    current: &Value,
    baseline: Option<&Value>,
) -> Result<Value, SchedulerError> {
    ensure_summary_dict(current)?;
    let current_map = scenario_map_internal_checked(Some(current))?;
    let pass_rate_current = pass_rate_checked(Some(current))?;
    let baseline_absent = match baseline {
        None => true,
        Some(value) => !truthy(value),
    };
    if baseline_absent {
        return Ok(json!({
            "regressed": false,
            "new_failures": [],
            "fixed": [],
            "pass_rate_current": number_value(pass_rate_current),
            "pass_rate_baseline": Value::Null,
        }));
    }
    ensure_summary_dict(baseline.unwrap())?;
    let baseline_map = scenario_map_internal_checked(baseline)?;
    let mut new_failures: Vec<String> = Vec::new();
    let mut fixed: Vec<String> = Vec::new();
    for (scenario, ok) in current_map.iter() {
        let ok = ok.as_bool().unwrap_or(false);
        if !ok {
            if baseline_map.get(scenario).and_then(|v| v.as_bool()) == Some(true) {
                new_failures.push(scenario.clone());
            }
        } else if baseline_map.get(scenario).and_then(|v| v.as_bool()) == Some(false) {
            fixed.push(scenario.clone());
        }
    }
    new_failures.sort();
    fixed.sort();
    Ok(json!({
        "regressed": !new_failures.is_empty(),
        "new_failures": new_failures,
        "fixed": fixed,
        "pass_rate_current": number_value(pass_rate_current),
        "pass_rate_baseline": number_value(pass_rate_checked(baseline)?),
    }))
}

fn number_value(f: f64) -> Value {
    // Finite values render identically to Number::from_f64; a non-finite
    // result is a real Python float (NaN/Infinity token), never null.
    Value::Number(py_json::number_from_f64_py(f))
}

/// One-line human/Slack-readable run summary for webhook payloads.
pub fn _format_summary(summary: &Value) -> String {
    let regression = match summary.get("regression") {
        Some(reg) if reg.is_object() => reg.clone(),
        // Falsy `regression` -> `{}`; truthy non-dicts would AttributeError
        // upstream — treated as empty here (documented deviation).
        _ => json!({}),
    };
    let new_failures: Vec<String> = regression
        .get("new_failures")
        .and_then(|v| v.as_array())
        .map(|items| items.iter().map(python_str).collect())
        .unwrap_or_default();
    let new_failures_joined = if new_failures.is_empty() {
        "none".to_string()
    } else {
        new_failures.join(", ")
    };
    let run_id = summary.get("run_id").map(python_str).unwrap_or_else(|| "None".to_string());
    let passed = summary.get("passed").map(python_str).unwrap_or_else(|| "0".to_string());
    let total = summary.get("total").map(python_str).unwrap_or_else(|| "0".to_string());
    let failed = summary.get("failed").map(python_str).unwrap_or_else(|| "0".to_string());
    let errors = summary.get("errors").map(python_str).unwrap_or_else(|| "0".to_string());
    let regressed = regression.get("regressed").map(truthy).unwrap_or(false);
    format!(
        "Hercules monitor run {}: {}/{} passed, {} failed, {} errors; regressed={}; new failures: {}",
        run_id, passed, total, failed, errors, regressed, new_failures_joined
    )
}

/// Notification policy from the monitor config (pure part of the cycle).
pub fn _should_notify(cfg: &Value, summary: &Value) -> bool {
    let notify_on = cfg
        .get("notify_on")
        .and_then(|v| v.as_str())
        .unwrap_or("regression");
    if notify_on == "always" {
        return true;
    }
    if notify_on == "failure" {
        return int_or_zero(summary.get("failed")) > 0 || int_or_zero(summary.get("errors")) > 0;
    }
    summary
        .get("regression")
        .and_then(|reg| reg.get("regressed"))
        .map(truthy)
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yaml_plain_scalar_null_guard_cases() {
        for s in ["", "~", "null", "Null", "NULL"] {
            assert!(
                matches!(yaml_plain_scalar(s), Value::Null),
                "yaml_plain_scalar({s:?}) must be Null"
            );
        }
        // Non-null lookalikes stay on their own arms (guards both operands).
        assert!(matches!(yaml_plain_scalar("Nulls"), Value::String(_)));
        assert!(matches!(yaml_plain_scalar(" true "), Value::Bool(true)));
    }

    fn suite_aggregate(name: &str, scenarios: &[(&str, bool)]) -> Value {
        let per: Vec<Value> = scenarios
            .iter()
            .map(|(scenario, ok)| {
                json!({
                    "scenario": scenario,
                    "feature": "f",
                    "ok": ok,
                    "retries": 0,
                    "duration_s": 0.1,
                    "junit_xml": Value::Null,
                    "error": if *ok { Value::Null } else { json!("boom") },
                    "workspace": "ws",
                })
            })
            .collect();
        let passed = scenarios.iter().filter(|(_, ok)| *ok).count();
        json!({
            "suite": name,
            "total": scenarios.len(),
            "passed": passed,
            "failed": scenarios.len() - passed,
            "errors": 0,
            "retries_used": 0,
            "per_scenario": per,
            "merged_xml": Value::Null,
            "workroot": "ws",
        })
    }

    #[test]
    fn pass_rate_basic_and_edge() {
        assert_eq!(pass_rate_checked(None).unwrap(), 0.0);
        assert_eq!(pass_rate_checked(Some(&json!({"total": 4, "passed": 3}))).unwrap(), 0.75);
        assert_eq!(pass_rate_checked(Some(&json!({"total": 0, "passed": 0}))).unwrap(), 0.0);
        assert_eq!(pass_rate_checked(Some(&json!({}))).unwrap(), 0.0);
        assert_eq!(pass_rate_checked(Some(&json!({"total": 2, "passed": 1}))).unwrap(), 0.5);
        assert_eq!(pass_rate_checked(Some(&json!({"total": 3, "passed": 2}))).unwrap(), 2.0 / 3.0);
    }

    /// Parse summary JSON through the Python-compatible layer (the CLI path)
    /// so bigint int tokens keep their digit strings.
    fn rate_of(js: &str) -> Result<String, SchedulerError> {
        let v = py_json::parse(js).unwrap_or_else(|_| panic!("parse failed: {js}"));
        let vopt = if v.is_null() { None } else { Some(&v) };
        pass_rate_checked(vopt).map(|f| py_json::py_repr_f64(f))
    }

    #[test]
    fn pass_rate_bigint_string_literals() {
        assert_eq!(
            rate_of(r#"{"total":"100000000000000000000","passed":50000000000000000000}"#).unwrap(),
            "0.5"
        );
        assert_eq!(
            rate_of(r#"{"total":"100000000000000000000","passed":"50000000000000000000"}"#).unwrap(),
            "0.5"
        );
        assert_eq!(
            rate_of(r#"{"total":"  100000000000000000000  ","passed":50000000000000000000}"#).unwrap(),
            "0.5"
        );
        assert_eq!(
            rate_of(r#"{"total":"+100000000000000000000","passed":50000000000000000000}"#).unwrap(),
            "0.5"
        );
        assert_eq!(rate_of(r#"{"total":"1_0","passed":4}"#).unwrap(), "0.4");
        assert_eq!(
            rate_of(r#"{"total":"-100000000000000000000","passed":5}"#).unwrap(),
            "0.0"
        );
        // i64-clamped consumers (int_or_zero) keep the documented behavior.
        assert_eq!(int_or_zero(Some(&json!("100000000000000000000"))), 0);
        assert_eq!(int_or_zero(Some(&json!("7"))), 7);
    }

    #[test]
    fn pass_rate_invalid_literals_raise_value_error() {
        let cases = [
            (r#"{"total":"5.5","passed":2}"#, "'5.5'"),
            (r#"{"total":"0x10","passed":1}"#, "'0x10'"),
            (r#"{"total":"x","passed":1}"#, "'x'"),
            (r#"{"total":" ","passed":2}"#, "' '"),
            (r#"{"total":"5,5","passed":2}"#, "'5,5'"),
            (r#"{"total":"5.5 ","passed":2}"#, "'5.5 '"),
            (r#"{"total":"  5.5  ","passed":2}"#, "'  5.5  '"),
            (r#"{"total":"1__0","passed":4}"#, "'1__0'"),
            (r#"{"total":"_1","passed":1}"#, "'_1'"),
            (r#"{"total":"1_","passed":1}"#, "'1_'"),
            (r#"{"total":"5x","passed":1}"#, "'5x'"),
            (r#"{"total":"5'5","passed":2}"#, "\"5'5\""),
            (r#"{"total":"5\u00005","passed":2}"#, "'5\\x005'"),
            (r#"{"total":"\ud800","passed":1}"#, "'\\ud800'"),
            (r#"{"total":"5\ud800x","passed":2}"#, "'5\\ud800x'"),
            // `passed` is int()-coerced only after the total > 0 check.
            (r#"{"total":2,"passed":"x"}"#, "'x'"),
            (r#"{"total":2,"passed":"5.5"}"#, "'5.5'"),
        ];
        for (js, lit) in cases {
            let err = rate_of(js).unwrap_err();
            assert_eq!(err.class(), "ValueError", "{js}");
            assert_eq!(
                err.message(),
                format!("invalid literal for int() with base 10: {lit}"),
                "{js}"
            );
        }
    }

    #[test]
    fn pass_rate_unicode_digits_and_int_able_literals() {
        assert_eq!(rate_of(r#"{"total":"  5  ","passed":2}"#).unwrap(), "0.4");
        assert_eq!(rate_of(r#"{"total":"5\n","passed":2}"#).unwrap(), "0.4");
        assert_eq!(rate_of(r#"{"total":"5\t","passed":2}"#).unwrap(), "0.4");
        assert_eq!(rate_of(r#"{"total":"1_000","passed":4}"#).unwrap(), "0.004");
        assert_eq!(rate_of(r#"{"total":"\u0665","passed":2}"#).unwrap(), "0.4");
        assert_eq!(
            rate_of(r#"{"total":"\uff11\uff12\uff13","passed":61}"#).unwrap(),
            "0.4959349593495935"
        );
        assert_eq!(
            rate_of(r#"{"total":"\u06655","passed":2}"#).unwrap(),
            "0.03636363636363636"
        );
        assert_eq!(rate_of(r#"{"total":"","passed":2}"#).unwrap(), "0.0");
        assert_eq!(rate_of(r#"{"total":null,"passed":2}"#).unwrap(), "0.0");
        assert_eq!(rate_of(r#"{"total":0,"passed":"x"}"#).unwrap(), "0.0");
        assert_eq!(rate_of(r#"{"passed":2}"#).unwrap(), "0.0");
        assert_eq!(rate_of(r#"{"total":"-5","passed":2}"#).unwrap(), "0.0");
    }

    #[test]
    fn pass_rate_container_operands_raise_type_error() {
        let err = rate_of(r#"{"total":[1,2],"passed":2}"#).unwrap_err();
        assert_eq!(err.class(), "TypeError");
        assert_eq!(
            err.message(),
            "int() argument must be a string, a bytes-like object or a real number, not 'list'"
        );
        let err = rate_of(r#"{"total":{"a":1},"passed":2}"#).unwrap_err();
        assert_eq!(err.class(), "TypeError");
        assert_eq!(
            err.message(),
            "int() argument must be a string, a bytes-like object or a real number, not 'dict'"
        );
        assert_eq!(rate_of(r#"{"total":[],"passed":2}"#).unwrap(), "0.0");
        assert_eq!(rate_of(r#"{"total":{},"passed":2}"#).unwrap(), "0.0");
        assert_eq!(rate_of(r#"{"total":2,"passed":[1]}"#).unwrap_err().class(), "TypeError");
    }

    fn map_checked(js: &str) -> Result<serde_json::Map<String, Value>, SchedulerError> {
        let v = py_json::parse(js).unwrap_or_else(|_| panic!("parse failed: {js}"));
        let vopt = if v.is_null() { None } else { Some(&v) };
        scenario_map_checked(vopt).map(|v| v.as_object().cloned().unwrap_or_default())
    }

    #[test]
    fn scenario_map_suites_truthy_non_dict_raises_items() {
        for (js, ty) in [
            (r#"{"suites":"x"}"#, "str"),
            (r#"{"suites":5}"#, "int"),
            (r#"{"suites":[1,2]}"#, "list"),
            (r#"{"suites":NaN}"#, "float"),
            (r#"{"suites":true}"#, "bool"),
        ] {
            let err = map_checked(js).unwrap_err();
            assert_eq!(err.class(), "AttributeError", "{js}");
            assert_eq!(err.message(), format!("'{ty}' object has no attribute 'items'"), "{js}");
        }
    }

    #[test]
    fn scenario_map_aggregate_and_entries_raise_get() {
        // every truthy non-dict at a `.get` site raises AttributeError.
        for (js, ty) in [
            (r#"{"suites":{"s1":"x"}}"#, "str"),
            (r#"{"suites":{"s1":5}}"#, "int"),
            (r#"{"suites":{"s1":true}}"#, "bool"),
            (r#"{"suites":{"s1":NaN}}"#, "float"),
            (r#"{"suites":{"s1":[1]}}"#, "list"),
            (r#"{"per_scenario":["s","x"]}"#, "str"),
            (r#"{"per_scenario":[null]}"#, "NoneType"),
            (r#"{"per_scenario":[1,2]}"#, "int"),
            (r#"{"per_scenario":[1.5]}"#, "float"),
            (r#"{"per_scenario":[true]}"#, "bool"),
            (r#"{"suites":{"s1":{"per_scenario":[null]}}}"#, "NoneType"),
            (r#"{"suites":{"s1":{"per_scenario":[5]}}}"#, "int"),
        ] {
            let err = map_checked(js).unwrap_err();
            assert_eq!(err.class(), "AttributeError", "{js}");
            assert_eq!(err.message(), format!("'{ty}' object has no attribute 'get'"), "{js}");
        }
        // Iterating strings or string keys yields `str`, raising `'str' object has no attribute 'get'`.
        for js in [
            r#"{"per_scenario":"xy"}"#,
            r#"{"per_scenario":{"a":1}}"#,
            r#"{"suites":{"s1":{"per_scenario":"xy"}}}"#,
        ] {
            let err = map_checked(js).unwrap_err();
            assert_eq!(err.class(), "AttributeError", "{js}");
            assert_eq!(err.message(), "'str' object has no attribute 'get'", "{js}");
        }
    }

    #[test]
    fn scenario_map_per_scenario_not_iterable() {
        for (js, ty) in [
            (r#"{"per_scenario":5}"#, "int"),
            (r#"{"per_scenario":1.5}"#, "float"),
            (r#"{"per_scenario":NaN}"#, "float"),
            (r#"{"per_scenario":Infinity}"#, "float"),
            (r#"{"per_scenario":true}"#, "bool"),
            (r#"{"suites":{"s1":{"per_scenario":5}}}"#, "int"),
        ] {
            let err = map_checked(js).unwrap_err();
            assert_eq!(err.class(), "TypeError", "{js}");
            assert_eq!(err.message(), format!("'{ty}' object is not iterable"), "{js}");
        }
    }

    #[test]
    fn scenario_map_raise_order_suites_loop_first() {
        let err = map_checked(r#"{"suites":5,"per_scenario":5}"#).unwrap_err();
        assert_eq!(err.message(), "'int' object has no attribute 'items'");
        let err = map_checked(r#"{"suites":{"s1":"x"},"per_scenario":5}"#).unwrap_err();
        assert_eq!(err.message(), "'str' object has no attribute 'get'");
        let err = map_checked(r#"{"suites":{},"per_scenario":5}"#).unwrap_err();
        assert_eq!(err.message(), "'int' object is not iterable");
    }

    #[test]
    fn scenario_map_falsy_shapes_stay_empty() {
        // Falsy `suites` or `summary` values produce an empty map.
        for js in [
            r#"{"suites":{}}"#,
            r#"{"suites":null}"#,
            r#"{"suites":0}"#,
            r#"{"suites":""}"#,
            r#"{"suites":false}"#,
            r#"{"suites":{"s1":null}}"#,
            r#"{"suites":{"s1":{}}}"#,
            r#"{"suites":{"s1":{"per_scenario":[]}}}"#,
            r#"{"per_scenario":null}"#,
            r#"{"per_scenario":{}}"#,
            r#"{"per_scenario":[]}"#,
            r#"{"per_scenario":0}"#,
            "[]",
            r#""""#,
            "0",
            "false",
            "{}",
        ] {
            assert!(map_checked(js).unwrap().is_empty(), "{js}");
        }
        let err = map_checked("5").unwrap_err();
        assert_eq!(err.message(), "'int' object has no attribute 'get'");
        let err = map_checked("NaN").unwrap_err();
        assert_eq!(err.message(), "'float' object has no attribute 'get'");
    }

    #[test]
    fn scenario_map_ok_semantics_preserved() {
        let map = map_checked(r#"{"suites":{"s1":{"per_scenario":[{"scenario":"a","ok":true}]}}}"#).unwrap();
        assert_eq!(map.get("s1::a").and_then(|v| v.as_bool()), Some(true));
        let map = map_checked(r#"{"per_scenario":[{}]}"#).unwrap();
        assert_eq!(map.get("None").and_then(|v| v.as_bool()), Some(false));
        let map = map_checked(r#"{"per_scenario":[{"scenario":5,"ok":1}]}"#).unwrap();
        assert_eq!(map.get("5").and_then(|v| v.as_bool()), Some(true));
        let map = map_checked(r#"{"per_scenario":[{"scenario":"a","ok":0}]}"#).unwrap();
        assert_eq!(map.get("a").and_then(|v| v.as_bool()), Some(false));
        let map = map_checked(r#"{"per_scenario":[{"scenario":"a","ok":"false"}]}"#).unwrap();
        assert_eq!(map.get("a").and_then(|v| v.as_bool()), Some(true));
    }

    #[test]
    fn evaluate_regression_raises_for_junk_current_and_baseline() {
        for (js, ty) in [("\"x\"", "str"), ("[1,2]", "list"), ("5", "int"), ("NaN", "float"), ("true", "bool")] {
            let cur = py_json::parse(js).unwrap();
            let err = evaluate_regression_checked(&cur, None).unwrap_err();
            assert_eq!(err.class(), "AttributeError", "{js}");
            assert_eq!(err.message(), format!("'{ty}' object has no attribute 'get'"), "{js}");
        }
        let cur = py_json::parse(r#"{"per_scenario":5}"#).unwrap();
        let err = evaluate_regression_checked(&cur, None).unwrap_err();
        assert_eq!(err.class(), "TypeError");
        assert_eq!(err.message(), "'int' object is not iterable");
        let cur = py_json::parse(r#"{"suites":{"s1":"x"}}"#).unwrap();
        let err = evaluate_regression_checked(&cur, None).unwrap_err();
        assert_eq!(err.message(), "'str' object has no attribute 'get'");
        let cur = py_json::parse(r#"{"total":"5.5","passed":1}"#).unwrap();
        let err = evaluate_regression_checked(&cur, None).unwrap_err();
        assert_eq!(err.class(), "ValueError");
        assert_eq!(err.message(), "invalid literal for int() with base 10: '5.5'");
        // Baseline `scenario_map` validation runs before pass-rate calculation.
        let cur = py_json::parse(r#"{"total":2,"passed":1}"#).unwrap();
        for (js, class, msg) in [
            ("5", "AttributeError", "'int' object has no attribute 'get'"),
            ("NaN", "AttributeError", "'float' object has no attribute 'get'"),
            (r#"{"per_scenario":5}"#, "TypeError", "'int' object is not iterable"),
            (r#"{"suites":{"s1":5}}"#, "AttributeError", "'int' object has no attribute 'get'"),
            (r#"{"total":"x"}"#, "ValueError", "invalid literal for int() with base 10: 'x'"),
            (r#"{"total":5,"passed":"x"}"#, "ValueError", "invalid literal for int() with base 10: 'x'"),
            (r#"{"total":"5.5"}"#, "ValueError", "invalid literal for int() with base 10: '5.5'"),
        ] {
            let base = py_json::parse(js).unwrap();
            let err = evaluate_regression_checked(&cur, Some(&base)).unwrap_err();
            assert_eq!(err.class(), class, "{js}");
            assert_eq!(err.message(), msg, "{js}");
        }
        // Falsy current/baseline shapes stay silent (Python `if not x`).
        let cur = py_json::parse("null").unwrap();
        let out = evaluate_regression_checked(&cur, None).unwrap();
        assert_eq!(out.get("pass_rate_current").and_then(|v| v.as_f64()), Some(0.0));
        assert!(out.get("pass_rate_baseline").unwrap().is_null());
        let out = evaluate_regression_checked(&json!({}), Some(&json!(false))).unwrap();
        assert_eq!(out.get("regressed").and_then(|v| v.as_bool()), Some(false));
        assert!(out.get("pass_rate_baseline").unwrap().is_null());
    }

    #[test]
    fn pass_rate_exact_true_division() {
        let total_e158 = format!(r#"{{"total":1{},"passed":1}}"#, "0".repeat(158));
        assert_eq!(rate_of(&total_e158).unwrap(), "1e-158");
        assert_eq!(
            rate_of(r#"{"total":1000000000000000000000000000000,"passed":1}"#).unwrap(),
            "1e-30"
        );
        assert_eq!(rate_of(r#"{"total":3,"passed":1}"#).unwrap(), "0.3333333333333333");
        assert_eq!(rate_of(r#"{"total":3,"passed":2}"#).unwrap(), "0.6666666666666666");
        assert_eq!(
            rate_of(r#"{"total":1000000000000000000001,"passed":100000000000000000000}"#).unwrap(),
            "0.1"
        );
        assert_eq!(
            rate_of(r#"{"total":100000000000000000000,"passed":1000000000000000000001}"#).unwrap(),
            "10.0"
        );
        assert_eq!(rate_of(r#"{"total":1e30,"passed":1}"#).unwrap(), "9.999999999999999e-31");
        assert_eq!(rate_of(r#"{"total":1e158,"passed":1}"#).unwrap(), "1e-158");
        assert_eq!(rate_of(r#"{"total":2,"passed":1e30}"#).unwrap(), "5e+29");
        assert_eq!(rate_of(r#"{"total":1e30,"passed":1e30}"#).unwrap(), "1.0");
        assert_eq!(
            rate_of(r#"{"total":9007199254740993,"passed":1}"#).unwrap(),
            "1.1102230246251564e-16"
        );
        assert_eq!(
            rate_of(r#"{"total":9007199254740993,"passed":9007199254740992}"#).unwrap(),
            "0.9999999999999999"
        );
        assert_eq!(rate_of(r#"{"total":0.5,"passed":1}"#).unwrap(), "0.0");
        assert_eq!(rate_of(r#"{"total":2.9,"passed":1}"#).unwrap(), "0.5");
        assert_eq!(rate_of(r#"{"total":true,"passed":true}"#).unwrap(), "1.0");
        assert_eq!(rate_of(r#"{"total":2,"passed":-1}"#).unwrap(), "-0.5");
    }

    #[test]
    fn pass_rate_overflow_and_special_errors() {
        let err = rate_of(r#"{"total":1,"passed":1000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000}"#).unwrap_err();
        assert_eq!(err.class(), "OverflowError");
        assert_eq!(err.message(), "integer division result too large for a float");
        let err = rate_of(r#"{"total":1,"passed":179769313486231580793728971405303415079934132710037826936173778980444968292764750946649017977587207096330286416692887910946555547851940402630657488671505820681908902000708383676273854845817711531764475730270069855571366959622842914819860834936475292719074168444365510704342711559699508093042880177904174497792}"#).unwrap_err();
        assert_eq!(err.class(), "OverflowError");
        assert_eq!(err.message(), "integer division result too large for a float");
        let err = rate_of(r#"{"total":1e400,"passed":1}"#).unwrap_err();
        assert_eq!(err.class(), "OverflowError");
        assert_eq!(err.message(), "cannot convert float infinity to integer");
        let err = rate_of(r#"{"total":NaN,"passed":1}"#).unwrap_err();
        assert_eq!(err.class(), "ValueError");
        assert_eq!(err.message(), "cannot convert float NaN to integer");
        // Truthy non-dict summary (existing AttributeError semantics).
        let err = rate_of("5").unwrap_err();
        assert_eq!(err.class(), "AttributeError");
        assert_eq!(err.message(), "'int' object has no attribute 'get'");
    }

    #[test]
    fn python_int_from_str_bigint_semantics() {
        let big = python_int_from_str("100000000000000000000").unwrap();
        assert_eq!(big.to_decimal_string(), "100000000000000000000");
        assert_eq!(python_int_from_str("1_0").unwrap().to_decimal_string(), "10");
        assert_eq!(python_int_from_str("-100000000000000000000").unwrap().to_decimal_string(), "-100000000000000000000");
        assert_eq!(python_int_from_str("+7").unwrap().to_decimal_string(), "7");
        assert_eq!(python_int_from_str("  5  ").unwrap().to_decimal_string(), "5");
        assert_eq!(python_int_from_str("1_000_000").unwrap().to_decimal_string(), "1000000");
        // Non-numeric literals stay None in the legacy silent helper (the
        // `ValueError` path surfaces via python_int_from_str_checked on the
        // CLI surfaces; the silent consumers are retention_hours/int_or_zero).
        for s in ["5.5", "0x10", "x", "", "1_", "_1", "1__0"] {
            assert!(python_int_from_str(s).is_none(), "{s}");
        }
    }

    #[test]
    fn scenario_map_flattens_suite_qualified_then_top_level() {
        let summary = json!({
            "suites": {"s1": suite_aggregate("s1", &[("A", true), ("B", false)])},
            "per_scenario": [{"scenario": "A", "ok": true}],
        });
        let map = scenario_map_checked(Some(&summary)).unwrap();
        let obj = map.as_object().unwrap();
        assert_eq!(obj.get("s1::A").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(obj.get("s1::B").and_then(|v| v.as_bool()), Some(false));
        assert_eq!(obj.get("A").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(scenario_map_checked(None).unwrap().as_object().unwrap().len(), 0);
    }

    #[test]
    fn evaluate_regression_detects_new_failures_and_fixes() {
        let baseline = suite_aggregate("s", &[("A", true), ("B", false), ("C", true)]);
        let current = suite_aggregate("s", &[("A", false), ("B", true), ("C", true), ("D", false)]);
        let result = evaluate_regression_checked(&current, Some(&baseline)).unwrap();
        assert_eq!(result.get("regressed").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(
            result.get("new_failures").and_then(|v| v.as_array()).map(|a| a.as_slice()),
            Some([json!("A")].as_slice())
        );
        assert_eq!(
            result.get("fixed").and_then(|v| v.as_array()).map(|a| a.as_slice()),
            Some([json!("B")].as_slice())
        );
        let prc = result.get("pass_rate_current").and_then(|v| v.as_f64()).unwrap();
        let prb = result.get("pass_rate_baseline").and_then(|v| v.as_f64()).unwrap();
        assert!((prc - 0.5).abs() < 1e-12);
        assert!((prb - (2.0 / 3.0)).abs() < 1e-12);
    }

    #[test]
    fn evaluate_regression_no_baseline_first_run() {
        let current = suite_aggregate("s", &[("A", false)]);
        let result = evaluate_regression_checked(&current, None).unwrap();
        assert_eq!(result, json!({
            "regressed": false,
            "new_failures": [],
            "fixed": [],
            "pass_rate_current": 0.0,
            "pass_rate_baseline": Value::Null,
        }));
    }

    #[test]
    fn evaluate_regression_suite_qualified_keys() {
        let baseline = json!({"suites": {"s1": suite_aggregate("s1", &[("A", true)])}, "total": 1, "passed": 1});
        let current = json!({"suites": {"s1": suite_aggregate("s1", &[("A", false)])}, "total": 1, "passed": 0});
        let result = evaluate_regression_checked(&current, Some(&baseline)).unwrap();
        assert_eq!(
            result.get("new_failures").and_then(|v| v.as_array()).map(|a| a.as_slice()),
            Some([json!("s1::A")].as_slice())
        );
        assert_eq!(result.get("regressed").and_then(|v| v.as_bool()), Some(true));
    }

    #[test]
    fn load_monitor_config_fills_defaults_and_rejects_invalid() {
        let dir = std::env::temp_dir().join(format!("herc_sched_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("monitor.yaml");
        std::fs::write(&path, "suites: [smoke, regression]\n").unwrap();

        let cfg = load_monitor_config(path.to_str().unwrap()).unwrap();
        assert_eq!(
            cfg.get("suites").and_then(|v| v.as_array()).map(|a| a.as_slice()),
            Some([json!("smoke"), json!("regression")].as_slice())
        );
        assert_eq!(cfg.get("interval_hours").and_then(|v| v.as_f64()), Some(24.0));
        assert_eq!(cfg.get("notify_on").and_then(|v| v.as_str()), Some("regression"));
        assert_eq!(cfg.get("baseline").and_then(|v| v.as_str()), Some("last_run"));
        assert!(cfg.get("webhook_url").unwrap().is_null());
        assert_eq!(cfg.get("config").and_then(|v| v.as_str()), Some(".hercules/suites.yaml"));
        assert_eq!(cfg.get("state_file").and_then(|v| v.as_str()), Some(".hercules/monitor_state.json"));

        // Missing file.
        let err = load_monitor_config(&dir.join("missing.yaml").to_string_lossy()).unwrap_err();
        assert_eq!(err.class(), "FileNotFoundError");

        // Missing suites.
        let path2 = dir.join("nosuites.yaml");
        std::fs::write(&path2, "notify_on: always\n").unwrap();
        let err = load_monitor_config(path2.to_str().unwrap()).unwrap_err();
        assert_eq!(err.class(), "ValueError");
        assert!(err.message().contains("suites"));

        // Invalid notify_on.
        let path3 = dir.join("badnotify.yaml");
        std::fs::write(&path3, "suites: [a]\nnotify_on: sometimes\n").unwrap();
        let err = load_monitor_config(path3.to_str().unwrap()).unwrap_err();
        assert!(err.message().contains("notify_on"));

        // Zero interval.
        let path4 = dir.join("zeroint.yaml");
        std::fs::write(&path4, "suites: [a]\ninterval_hours: 0\n").unwrap();
        let err = load_monitor_config(path4.to_str().unwrap()).unwrap_err();
        assert!(err.message().contains("interval_hours"));

        // Non-numeric interval.
        let path5 = dir.join("laterint.yaml");
        std::fs::write(&path5, "suites: [a]\ninterval_hours: later\n").unwrap();
        let err = load_monitor_config(path5.to_str().unwrap()).unwrap_err();
        assert!(err.message().contains("interval_hours"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn relative_state_file_is_anchored_to_config_dir() {
        let dir = std::env::temp_dir().join(format!("herc_sched2_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let conf_dir = dir.join("conf");
        std::fs::create_dir_all(&conf_dir).unwrap();
        let path = conf_dir.join("monitor.yaml");
        std::fs::write(&path, "suites: [a]\nstate_file: state/monitor_state.json\n").unwrap();

        let cfg = load_monitor_config(path.to_str().unwrap()).unwrap();
        let expected = format!("{}/state/monitor_state.json", conf_dir.to_string_lossy());
        assert_eq!(cfg.get("state_file").and_then(|v| v.as_str()), Some(expected.as_str()));

        // Absolute state file unchanged.
        let abs = dir.join("abs").join("state.json");
        let abs_str = abs.to_string_lossy().to_string();
        let path2 = conf_dir.join("abs.yaml");
        std::fs::write(&path2, format!("suites: [a]\nstate_file: {}\n", abs_str)).unwrap();
        let cfg2 = load_monitor_config(path2.to_str().unwrap()).unwrap();
        assert_eq!(cfg2.get("state_file").and_then(|v| v.as_str()), Some(abs_str.as_str()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_state_save_state_roundtrip_and_corrupt() {
        let dir = std::env::temp_dir().join(format!("herc_sched3_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");

        assert_eq!(load_state(path.to_str().unwrap()), json!({}));

        let state = json!({"b": 1, "a": {"d": [1, 2], "c": 2}, "last_results": {"total": 4}});
        save_state(path.to_str().unwrap(), &state).unwrap();
        let loaded = load_state(path.to_str().unwrap());
        assert_eq!(loaded, state);

        // Written bytes are json.dump(indent=2, sort_keys=True) shaped.
        let raw = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            raw,
            "{\n  \"a\": {\n    \"c\": 2,\n    \"d\": [\n      1,\n      2\n    ]\n  },\n  \"b\": 1,\n  \"last_results\": {\n    \"total\": 4\n  }\n}"
        );

        // Corrupt file starts fresh.
        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(load_state(path.to_str().unwrap()), json!({}));
        // Non-dict state starts fresh.
        std::fs::write(&path, "[1, 2]").unwrap();
        assert_eq!(load_state(path.to_str().unwrap()), json!({}));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn retention_hours_defaults_and_clamps() {
        // Env untouched: default 72.
        if std::env::var(RETENTION_HOURS_ENV).is_err() {
            assert_eq!(retention_hours(), DEFAULT_RETENTION_HOURS);
        }
        std::env::set_var(RETENTION_HOURS_ENV, "");
        assert_eq!(retention_hours(), DEFAULT_RETENTION_HOURS);
        std::env::set_var(RETENTION_HOURS_ENV, "  5  ");
        assert_eq!(retention_hours(), 5);
        std::env::set_var(RETENTION_HOURS_ENV, "-9");
        assert_eq!(retention_hours(), 0);
        std::env::set_var(RETENTION_HOURS_ENV, "not-a-number");
        assert_eq!(retention_hours(), DEFAULT_RETENTION_HOURS);
        std::env::remove_var(RETENTION_HOURS_ENV);
        assert_eq!(_effective_retention_hours(None), MIN_RETENTION_HOURS.max(retention_hours()));
        assert_eq!(_effective_retention_hours(Some(0)), 1);
        assert_eq!(_effective_retention_hours(Some(5)), 5);
    }

    #[test]
    fn sweep_old_trees_respects_prefix_and_age() {
        let dir = std::env::temp_dir().join(format!("herc_sched4_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let old_tree = dir.join("parallel_old");
        let new_tree = dir.join("parallel_new");
        let other_tree = dir.join("unrelated");
        std::fs::create_dir_all(&old_tree).unwrap();
        std::fs::create_dir_all(&new_tree).unwrap();
        std::fs::create_dir_all(&other_tree).unwrap();
        // Backdate the old tree's own directory mtime (sweep stats the dir).
        let old_time = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        let dir_handle = std::fs::File::open(&old_tree).unwrap();
        dir_handle
            .set_times(std::fs::FileTimes::new().set_modified(old_time))
            .unwrap();

        let removed = _sweep_old_trees(dir.to_str().unwrap(), 1, "parallel_");
        assert_eq!(removed, vec![old_tree.to_string_lossy().to_string()]);
        assert!(!old_tree.exists());
        assert!(new_tree.exists());
        assert!(other_tree.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_summary_and_should_notify() {
        let summary = json!({
            "run_id": "r1",
            "passed": 3,
            "total": 4,
            "failed": 1,
            "errors": 0,
            "regression": {"regressed": true, "new_failures": ["A", "s1::B"], "fixed": []},
        });
        let text = _format_summary(&summary);
        assert_eq!(
            text,
            "Hercules monitor run r1: 3/4 passed, 1 failed, 0 errors; regressed=true; new failures: A, s1::B"
        );
        let cfg = json!({"notify_on": "regression"});
        assert!(_should_notify(&cfg, &summary));
        let cfg_failure = json!({"notify_on": "failure"});
        assert!(_should_notify(&cfg_failure, &summary));
        let cfg_always = json!({"notify_on": "always"});
        assert!(_should_notify(&cfg_always, &json!({})));
        let clean = json!({"run_id": "r2", "passed": 2, "total": 2, "failed": 0, "errors": 0, "regression": {"regressed": false}});
        assert!(!_should_notify(&cfg_failure, &clean));
    }
}
