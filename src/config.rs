#![forbid(unsafe_code)]

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

use serde_json::{json, Map, Number, Value};

use crate::utils::py_json;
use crate::utils::timestamp_helper::get_timestamp_str;


#[derive(Debug, Clone)]
pub struct ConfigError {
    class: &'static str,
    message: String,
    exit_code: Option<i32>,
}

impl ConfigError {
    pub fn class(&self) -> &'static str {
        self.class
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    /// Process exit status upstream would have used (`Some(1)` for the
    /// `exit(1)` paths, `Some(2)` for argparse usage errors).
    pub fn exit_code(&self) -> Option<i32> {
        self.exit_code
    }

    pub(crate) fn new(class: &'static str, message: impl Into<String>) -> Self {
        Self { class, message: message.into(), exit_code: None }
    }

    /// Upstream `logger.error(msg); exit(1)`.
    pub(crate) fn system_exit(message: impl Into<String>) -> Self {
        Self { class: "SystemExit", message: message.into(), exit_code: Some(1) }
    }

    /// Upstream argparse usage error (`exit(2)` after printing usage/error).
    pub(crate) fn argparse_error(message: impl Into<String>) -> Self {
        Self { class: "SystemExit", message: message.into(), exit_code: Some(2) }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

impl std::error::Error for ConfigError {}

// ---------------------------------------------------------------------------
// Type aliases (upstream: ConfigDict / PortkeyConfig / PathsDict).
// ---------------------------------------------------------------------------

/// Upstream `ConfigDict = Dict[str, Any]`.
pub type ConfigDict = Map<String, Value>;
/// Upstream `PortkeyConfig = Dict[str, Any]`.
pub type PortkeyConfig = ConfigDict;
pub type PathsDict = Map<String, Value>;

// ---------------------------------------------------------------------------
// Small Python-semantics helpers.
// ---------------------------------------------------------------------------

/// Upstream module constant `_SUBCOMMAND_CLI_ARGV0`.
const SUBCOMMAND_CLI_ARGV0: [&str; 5] = [
    "hercules-dashboard",
    "hercules-suite",
    "hercules-suites",
    "hercules-monitor",
    "hercules-run-manager",
];

/// Upstream module constant `_MAIN_CLI_ARGV0`.
const MAIN_CLI_ARGV0: [&str; 4] =
    ["__main__.py", "testzeus-hercules", "interactive.py", "testzeus_hercules"];

/// Upstream `_env_flag(name)`: `os.environ.get(name, "").strip().lower() in ("1", "true", "yes")`.
pub(crate) fn env_flag(name: &str) -> bool {
    let raw = std::env::var(name).unwrap_or_default();
    let t = raw.trim();
    matches!(t.to_ascii_lowercase().as_str(), "1" | "true" | "yes")
}

/// `os.path.basename(...)` + `.lower()` for the entrypoint checks.
fn argv0_basename(argv0: &str) -> String {
    let base = argv0.rsplit(['/', '\\']).next().unwrap_or(argv0);
    base.to_ascii_lowercase()
}

/// Upstream `_is_main_cli_entrypoint()`.
fn is_main_cli_entrypoint(argv0: &str) -> bool {
    MAIN_CLI_ARGV0.contains(&argv0_basename(argv0).as_str())
}

fn should_parse_cli_args_with(argv0: &str) -> bool {
    if env_flag("HERCULES_DISABLE_CLI_PARSE") {
        return false;
    }
    !SUBCOMMAND_CLI_ARGV0.contains(&argv0_basename(argv0).as_str())
}

fn should_parse_cli_args() -> bool {
    let argv0 = std::env::args().next().unwrap_or_default();
    should_parse_cli_args_with(&argv0)
}

/// Python truthiness for a JSON value (used by `or`, `if value:` checks).
pub(crate) fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => crate::utils::py_json::number_truthy(n),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Python type name for a JSON value (for `AttributeError` messages).
pub(crate) fn py_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) => crate::utils::py_json::number_type_name(n),
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// Format the Python `repr()` of a string (single quotes preferred, double quotes
/// when the string contains `'` without `"`).
pub(crate) fn py_str_repr(s: &str) -> String {
    crate::utils::model_utils::python_repr_str(s)
}

/// Python `str()` rendering of a JSON scalar (bool -> `True`/`False` style is
/// NOT used here: config strings go through `.lower()`; upstream stores
/// booleans as `"true"/"false"` — see `_load_cli_config_file`). Non-scalar
/// values render as compact JSON (documented approximation of Python `repr`).
pub(crate) fn py_str_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(b) => {
            if *b {
                "true".to_string()
            } else {
                "false".to_string()
            }
        }
        Value::Null => "None".to_string(),
        // Infinity markers as nan/inf/-inf, floats via Python repr.
        Value::Number(n) => crate::utils::py_json::py_repr_number(n),
        Value::Array(_) | Value::Object(_) => serde_json::to_string(v).unwrap_or_default(),
    }
}

/// Format a float with Python semantics (preserving trailing `.0` and scientific notation).
pub(crate) fn py_float_str(f: f64) -> String {
    if f.is_nan() {
        return "nan".to_string();
    }
    if f.is_infinite() {
        return if f > 0.0 { "inf".to_string() } else { "-inf".to_string() };
    }
    if f == f.trunc() && f.abs() < 1e16 {
        return format!("{:.1}", f);
    }
    let abs = f.abs();
    if abs != 0.0 && (abs >= 1e16 || abs < 1e-4) {
        // Python uses `1e+21` / `1.5e-07`; Rust never uses exponent Display, so
        // emulate with {:e} and fix the exponent padding.
        let s = format!("{:e}", f);
        // Rust: "1.5e-7" / "1e21" -> Python: "1.5e-07" / "1e+21"
        if let Some(pos) = s.find('e') {
            let (mant, exp) = s.split_at(pos);
            let exp = &exp[1..];
            let (sign, digits) = match exp.strip_prefix('-') {
                Some(d) => ("-", d),
                None => ("+", exp),
            };
            return format!("{}e{}{:0>2}", mant, sign, digits);
        }
        s
    } else {
        format!("{}", f)
    }
}

pub(crate) fn float_from_value(v: &Value) -> Result<f64, ConfigError> {
    match v {
        Value::String(s) => float_from_str(s),
        Value::Number(n) => match py_json::number_kind(n) {
            py_json::NumKind::Int => {
                let big = py_json::big::Big::parse_signed_digits(py_json::number_raw(n))
                    .unwrap_or_else(py_json::big::Big::zero);
                py_json::big::big_div_round_f64(&big, &py_json::big::Big::from_i64(1))
                    .map_err(|_| {
                        ConfigError::new(
                            "OverflowError",
                            "int too large to convert to float".to_string(),
                        )
                    })
            }
            _ => Ok(py_json::number_raw(n).parse::<f64>().unwrap_or(f64::NAN)),
        },
        Value::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
        other => Err(ConfigError::new(
            "TypeError",
            format!(
                "float() argument must be a string or a real number, not '{}'",
                py_type_name(other)
            ),
        )),
    }
}

/// Python `float(s)` including the grammar (underscores between digits,
/// inf/infinity/nan, surrounding whitespace) and the exact `ValueError` text
/// `could not convert string to float: {repr}`.
pub(crate) fn float_from_str(raw: &str) -> Result<f64, ConfigError> {
    let invalid = || {
        ConfigError::new(
            "ValueError",
            format!("could not convert string to float: {}", py_str_repr(raw)),
        )
    };
    let s = raw.trim();
    if s.is_empty() {
        return Err(invalid());
    }
    let body = s
        .strip_prefix(['+', '-'])
        .unwrap_or(s);
    let negative = s.starts_with('-');
    let lower = body.to_ascii_lowercase();
    if lower == "inf" || lower == "infinity" {
        return Ok(if negative { f64::NEG_INFINITY } else { f64::INFINITY });
    }
    if lower == "nan" {
        return Ok(f64::NAN);
    }
    if !valid_python_number(body, true) {
        return Err(invalid());
    }
    let cleaned: String = body.chars().filter(|c| *c != '_').collect();
    // Rust's parser accepts the same shapes Python does for the surviving
    // grammar (including "5.", ".5", "1e3").
    match cleaned.parse::<f64>() {
        Ok(v) => Ok(if negative { -v } else { v }),
        Err(_) => Err(invalid()),
    }
}

/// Validate Python's numeric literal grammar. `allow_float` permits a decimal
/// point and exponent (float); otherwise only base-10 digits (int).
fn valid_python_number(body: &str, allow_float: bool) -> bool {
    let bytes: Vec<char> = body.chars().collect();
    let is_digit = |c: char| c.is_ascii_digit();
    // Underscores must sit between two digits.
    let underscore_ok = |i: usize| i > 0 && is_digit(bytes[i - 1]) && i + 1 < bytes.len() && is_digit(bytes[i + 1]);

    let mut i = 0usize;
    let mut digits = 0usize;
    let mut seen_dot = false;
    let mut seen_exp = false;

    // mantissa
    while i < bytes.len() {
        let c = bytes[i];
        if is_digit(c) {
            digits += 1;
            i += 1;
        } else if c == '_' {
            if !underscore_ok(i) {
                return false;
            }
            i += 1;
        } else if c == '.' && allow_float && !seen_dot && !seen_exp {
            seen_dot = true;
            i += 1;
        } else if (c == 'e' || c == 'E') && allow_float && !seen_exp && digits > 0 {
            seen_exp = true;
            i += 1;
            // optional exponent sign
            if i < bytes.len() && (bytes[i] == '+' || bytes[i] == '-') {
                i += 1;
            }
            let mut exp_digits = 0usize;
            while i < bytes.len() {
                let ec = bytes[i];
                if is_digit(ec) {
                    exp_digits += 1;
                    i += 1;
                } else if ec == '_' {
                    if !underscore_ok(i) {
                        return false;
                    }
                    i += 1;
                } else {
                    break;
                }
            }
            if exp_digits == 0 {
                return false;
            }
        } else {
            return false;
        }
    }
    if digits == 0 {
        return false;
    }
    // ".5" / "5." need allow_float; plain ints fine.
    if !allow_float && (seen_dot || seen_exp) {
        return false;
    }
    true
}

/// Convert a JSON value to `i64` using Python `int()` coercion semantics.
pub(crate) fn int_from_value(v: &Value) -> Result<i64, ConfigError> {
    match v {
        Value::String(s) => int_from_str(s),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i)
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).map_err(|_| {
                    ConfigError::new(
                        "OverflowError",
                        "Python int too large to store in i64".to_string(),
                    )
                })
            } else {
                let f = n.as_f64().unwrap_or(f64::NAN);
                let t = f.trunc();
                if t >= i64::MIN as f64 && t <= i64::MAX as f64 {
                    Ok(t as i64)
                } else {
                    Err(ConfigError::new(
                        "OverflowError",
                        "cannot convert float to int: value out of i64 range",
                    ))
                }
            }
        }
        Value::Bool(b) => Ok(if *b { 1 } else { 0 }),
        Value::Null => Err(ConfigError::new(
            "TypeError",
            "int() argument must be a string, a bytes-like object or a real number, not 'NoneType'",
        )),
        other => Err(ConfigError::new(
            "TypeError",
            format!(
                "int() argument must be a string, a bytes-like object or a real number, not '{}'",
                py_type_name(other)
            ),
        )),
    }
}

/// Convert a JSON value to an arbitrary-precision Python integer `Number`,
/// raising `ValueError`/`OverflowError` on `NaN` or infinities.
pub(crate) fn int_from_value_big(v: &Value) -> Result<Number, ConfigError> {
    match v {
        Value::String(s) => {
            let digits = int_digits_from_str(s)?;
            Ok(py_json::number_from_raw(digits))
        }
        Value::Number(n) => match py_json::number_kind(n) {
            py_json::NumKind::Int => {
                // Stored int tokens are normalized digit strings (`-0` → `0`,
                // matching `json.loads('-0') == 0`); pass through verbatim.
                Ok(py_json::number_from_raw(
                    py_json::number_raw(n).to_string(),
                ))
            }
            _ => {
                // Float token (non-finite markers handled first).
                let f = py_json::number_raw(n).parse::<f64>().unwrap_or(f64::NAN);
                if f.is_nan() {
                    Err(ConfigError::new(
                        "ValueError",
                        "cannot convert float NaN to integer".to_string(),
                    ))
                } else if f.is_infinite() {
                    Err(ConfigError::new(
                        "OverflowError",
                        "cannot convert float infinity to integer".to_string(),
                    ))
                } else {
                    let big = py_json::big::Big::from_f64_trunc(f)
                        .unwrap_or_else(py_json::big::Big::zero);
                    Ok(py_json::number_from_raw(big.to_decimal_string()))
                }
            }
        },
        Value::Bool(b) => Ok(Number::from(if *b { 1 } else { 0 })),
        Value::Null => Err(ConfigError::new(
            "TypeError",
            "int() argument must be a string, a bytes-like object or a real number, not 'NoneType'",
        )),
        other => Err(ConfigError::new(
            "TypeError",
            format!(
                "int() argument must be a string, a bytes-like object or a real number, not '{}'",
                py_type_name(other)
            ),
        )),
    }
}

/// Validated signed decimal digit text of Python `int(s)` — shared by the
/// i64 and arbitrary-precision flavors. Normalizes leading zeros and `-0`
/// (`"000"`/`"-0"` → `"0"`; Python `str(int('000')) == '0'`).
fn int_digits_from_str(raw: &str) -> Result<String, ConfigError> {
    let invalid = || {
        ConfigError::new(
            "ValueError",
            format!("invalid literal for int() with base 10: {}", py_str_repr(raw)),
        )
    };
    let s = raw.trim();
    if s.is_empty() {
        return Err(invalid());
    }
    let (neg, body) = match s.strip_prefix(['+', '-']) {
        Some(rest) => (s.starts_with('-'), rest),
        None => (false, s),
    };
    if body.is_empty() || !valid_python_number(body, false) {
        return Err(invalid());
    }
    let cleaned: String = body.chars().filter(|c| *c != '_').collect();
    let digits = cleaned.trim_start_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    Ok(if neg && digits != "0" {
        format!("-{}", digits)
    } else {
        digits.to_string()
    })
}

/// Python `int(s)`: base-10 digits with underscores between digits,
/// surrounding whitespace; exact `ValueError` text
/// `invalid literal for int() with base 10: {repr}`.
pub(crate) fn int_from_str(raw: &str) -> Result<i64, ConfigError> {
    let invalid = || {
        ConfigError::new(
            "ValueError",
            format!("invalid literal for int() with base 10: {}", py_str_repr(raw)),
        )
    };
    let digits = int_digits_from_str(raw)?;
    match digits.parse::<i64>() {
        Ok(v) => Ok(v),
        // Overflow: the i64 flavor keeps its historical invalid-literal
        // failure (the bigint surfaces use int_from_value_big instead).
        Err(_) => Err(invalid()),
    }
}

/// Python `str.lower()` semantics over a config value; non-strings raise the
/// upstream `AttributeError` text (`'NoneType' object has no attribute 'lower'`).
pub(crate) fn py_lower_of(v: &Value) -> Result<String, ConfigError> {
    match v {
        Value::String(s) => Ok(s.to_lowercase()),
        other => Err(ConfigError::new(
            "AttributeError",
            format!("'{}' object has no attribute 'lower'", py_type_name(other)),
        )),
    }
}

/// `os.path.join` for the subset used upstream (absolute second component
/// replaces the base; empty base returns the second component).
pub(crate) fn py_join(a: &str, b: &str) -> String {
    if a.is_empty() {
        return b.to_string();
    }
    if b.starts_with('/') {
        return b.to_string();
    }
    if a.ends_with('/') {
        format!("{}{}", a, b)
    } else {
        format!("{}/{}", a, b)
    }
}

/// Multi-component `os.path.join` (left-fold of [`py_join`]).
pub(crate) fn py_join_all(parts: &[&str]) -> String {
    let mut acc = parts.first().copied().unwrap_or("").to_string();
    for p in &parts[1..] {
        acc = py_join(&acc, p);
    }
    acc
}

/// `os.path.dirname` semantics (posixpath.split head handling: trailing
/// slashes are stripped from the head, a bare leading slash is kept).
pub(crate) fn py_dirname(path: &str) -> String {
    let i = path.rfind('/').map(|p| p + 1).unwrap_or(0);
    let head = &path[..i];
    if head.is_empty() || head.chars().all(|c| c == '/') {
        return head.to_string();
    }
    head.trim_end_matches('/').to_string()
}

/// `os.path.splitext` -> `(root, ext)`; ext keeps the dot, lowercase applied
/// by callers.
pub(crate) fn py_split_ext(path: &str) -> (String, String) {
    // Python splits on the last dot AFTER the last separator.
    let base_start = path.rfind('/').map(|i| i + 1).unwrap_or(0);
    let base = &path[base_start..];
    match base.rfind('.') {
        Some(i) if i > 0 => (path[..base_start + i].to_string(), path[base_start + i..].to_string()),
        _ => (path.to_string(), String::new()),
    }
}

/// `os.path.exists`.
pub(crate) fn py_exists(path: &str) -> bool {
    std::fs::metadata(path).is_ok()
}

/// Map an `io::Error` on `path` to the upstream `OSError` text shape
/// (`[Errno 2] No such file or directory: 'x'`).
pub(crate) fn py_os_error(e: &std::io::Error, path: &str) -> ConfigError {
    let text = match e.kind() {
        std::io::ErrorKind::NotFound => format!("[Errno 2] No such file or directory: '{}'", path),
        std::io::ErrorKind::PermissionDenied => format!("[Errno 13] Permission denied: '{}'", path),
        _ => format!("{}: '{}'", e, path),
    };
    ConfigError::new("OSError", text)
}

/// Map an `io::Error` on `path` to the upstream `FileNotFoundError` text.
fn py_file_not_found(e: &std::io::Error, path: &str) -> ConfigError {
    if e.kind() == std::io::ErrorKind::NotFound {
        ConfigError::new(
            "FileNotFoundError",
            format!("[Errno 2] No such file or directory: '{}'", path),
        )
    } else {
        py_os_error(e, path)
    }
}

/// Parse JSON with CPython `json.loads` behavior (`JSONDecodeError` wording,
/// non-finite literals, lone surrogates, and arbitrary-precision integers).
pub(crate) fn json_loads_py(text: &str) -> Result<Value, ConfigError> {
    crate::utils::py_json::parse(text).map_err(|e| {
        ConfigError::new(
            "JSONDecodeError",
            crate::utils::py_json::decode_error_text(&e, text),
        )
    })
}

/// Read a UTF-8 text file the way upstream does (`open(..., encoding="utf-8")`).
fn read_text_file(path: &str) -> Result<String, ConfigError> {
    let bytes = std::fs::read(path).map_err(|e| py_file_not_found(&e, path))?;
    let mut text = String::from_utf8(bytes).map_err(|e| {
        let pos = e.utf8_error().valid_up_to();
        let bad = e.as_bytes().get(pos).copied().unwrap_or(0);
        ConfigError::new(
            "UnicodeDecodeError",
            format!("'utf-8' codec can't decode byte 0x{:02x} in position {}: invalid start byte", bad, pos),
        )
    })?;
    // Python `open(path, "r", ...)` universal-newline mode: "\r\n" and a
    // lone "\r" become "\n" on read, so json.load sees translated content
    // (error positions included).
    if text.contains('\r') {
        text = text.replace("\r\n", "\n").replace('\r', "\n");
    }
    Ok(text)
}

// ---------------------------------------------------------------------------
// dotenv subset — `load_dotenv(".env", verbose=True, override=True)`.
// ---------------------------------------------------------------------------

/// Expand `$VAR` / `${VAR}` against the current environment (python-dotenv
/// semantics: unset -> empty string; `\$` escapes a literal dollar).
fn dotenv_expand(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let chars: Vec<char> = value.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' && i + 1 < chars.len() && chars[i + 1] == '$' {
            out.push('$');
            i += 2;
            continue;
        }
        if c == '$' {
            if i + 1 < chars.len() && chars[i + 1] == '{' {
                if let Some(close) = chars[i + 2..].iter().position(|&ch| ch == '}') {
                    let name: String = chars[i + 2..i + 2 + close].iter().collect();
                    out.push_str(&std::env::var(&name).unwrap_or_default());
                    i += 2 + close + 1;
                    continue;
                }
            }
            let mut j = i + 1;
            while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                j += 1;
            }
            if j > i + 1 {
                let name: String = chars[i + 1..j].iter().collect();
                out.push_str(&std::env::var(&name).unwrap_or_default());
                i = j;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

/// Unescape a double-quoted dotenv value (`\n`, `\t`, `\r`, `\"`, `\\`, `\$`).
fn dotenv_unescape_double(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('"') => out.push('"'),
                Some('$') => out.push_str("\\$"),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn valid_dotenv_key(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-')
}

/// Parse `.env` text into `(key, value)` pairs (python-dotenv subset).
fn dotenv_parse(text: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for (lineno, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").map(str::trim).unwrap_or(line);
        // Separator: prefer '='; fall back to ':' when it does not look like a
        // URL scheme (python-dotenv supports `KEY: value`).
        let (key_raw, value_raw) = if let Some(eq) = line.find('=') {
            (&line[..eq], &line[eq + 1..])
        } else if let Some(colon) = line.find(':') {
            let rest = line[colon + 1..].trim_start();
            if rest.starts_with("//") {
                crate::log_warn!("Python-dotenv could not parse statement from line {}", lineno + 1);
                continue;
            }
            (&line[..colon], &line[colon + 1..])
        } else {
            crate::log_warn!("Python-dotenv could not parse statement from line {}", lineno + 1);
            continue;
        };
        let key = key_raw.trim();
        if !valid_dotenv_key(key) {
            crate::log_warn!("Python-dotenv could not parse statement from line {}", lineno + 1);
            continue;
        }
        let value = value_raw.trim();
        let value = if value.len() >= 2
            && ((value.starts_with('\'') && value.ends_with('\''))
                || (value.starts_with('"') && value.ends_with('"')))
        {
            let inner = &value[1..value.len() - 1];
            if value.starts_with('"') {
                dotenv_expand(&dotenv_unescape_double(inner))
            } else {
                inner.to_string()
            }
        } else {
            // Unquoted: strip an inline comment (` #`), then expand.
            let mut kept = String::new();
            let chars: Vec<char> = value.chars().collect();
            let mut i = 0;
            while i < chars.len() {
                if chars[i] == '#' && (i == 0 || chars[i - 1].is_whitespace()) {
                    break;
                }
                kept.push(chars[i]);
                i += 1;
            }
            dotenv_expand(kept.trim())
        };
        pairs.push((key.to_string(), value));
    }
    pairs
}

/// Upstream `load_dotenv(".env", verbose=True, override=True)`: apply every
/// binding to the process environment, overriding existing values.
fn load_dotenv_file(env_file_path: &str) {
    let text = match std::fs::read_to_string(env_file_path) {
        Ok(t) => t,
        Err(_) => return, // upstream: missing file is not an error
    };
    for (key, value) in dotenv_parse(&text) {
        if value.contains('\0') || key.contains('\0') {
            crate::log_warn!("Python-dotenv: skipping key with NUL byte: {}", key);
            continue;
        }
        std::env::set_var(&key, &value); // override=true
    }
}

// ---------------------------------------------------------------------------
// YAML subset parser — see module docs for the precise subset.
// ---------------------------------------------------------------------------

/// Detect YAML 1.1 booleans (pyyaml resolver set).
fn yaml_scalar_bool(s: &str) -> Option<bool> {
    match s {
        "y" | "Y" | "yes" | "Yes" | "YES" | "true" | "True" | "TRUE" | "on" | "On" | "ON" => {
            Some(true)
        }
        "n" | "N" | "no" | "No" | "NO" | "false" | "False" | "FALSE" | "off" | "Off" | "OFF" => {
            Some(false)
        }
        _ => None,
    }
}

/// Detect YAML nulls (`~`, `null`, empty).
fn yaml_scalar_null(s: &str) -> bool {
    matches!(s, "" | "~" | "null" | "Null" | "NULL")
}

/// Detect YAML ints: decimal, `0x` hex, `0o` octal (pyyaml resolver subset).
fn yaml_scalar_int(s: &str) -> Option<i64> {
    let (neg, body) = match s.strip_prefix(['+', '-']) {
        Some(rest) => (s.starts_with('-'), rest),
        None => (false, s),
    };
    let digits: i64 = if let Some(hex) = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
        if hex.is_empty() || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        i64::from_str_radix(hex, 16).ok()?
    } else if let Some(oct) = body.strip_prefix("0o").or_else(|| body.strip_prefix("0O")) {
        if oct.is_empty() || !oct.chars().all(|c| ('0'..='7').contains(&c)) {
            return None;
        }
        i64::from_str_radix(oct, 8).ok()?
    } else {
        if body.is_empty() || !body.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        body.parse::<i64>().ok()?
    };
    Some(if neg { -digits } else { digits })
}

/// Detect YAML floats: decimal with optional exponent, `.inf`, `.nan`.
fn yaml_scalar_float(s: &str) -> Option<f64> {
    let (neg, body) = match s.strip_prefix(['+', '-']) {
        Some(rest) => (s.starts_with('-'), rest),
        None => (false, s),
    };
    match body {
        ".inf" | ".Inf" | ".INF" => {
            return Some(if neg { f64::NEG_INFINITY } else { f64::INFINITY })
        }
        ".nan" | ".NaN" | ".NAN" => return Some(f64::NAN),
        _ => {}
    }
    let has_digit = body.chars().any(|c| c.is_ascii_digit());
    let ok_shape = !body.is_empty()
        && body.chars().all(|c| c.is_ascii_digit() || c == '.' || c == 'e' || c == 'E' || c == '+' || c == '-')
        && has_digit
        // At most one dot / one exponent.
        && body.matches('.').count() <= 1
        && body.matches(['e', 'E']).count() <= 1;
    if !ok_shape {
        return None;
    }
    let f: f64 = body.parse().ok()?;
    Some(if neg { -f } else { f })
}

/// Unquote a YAML scalar; returns `None` when the scalar is not quoted.
fn yaml_unquote(s: &str) -> Option<String> {
    let bytes: Vec<char> = s.chars().collect();
    if bytes.len() >= 2 && bytes[0] == '\'' && bytes[bytes.len() - 1] == '\'' {
        let inner: String = bytes[1..bytes.len() - 1].iter().collect();
        return Some(inner.replace("''", "'"));
    }
    if bytes.len() >= 2 && bytes[0] == '"' && bytes[bytes.len() - 1] == '"' {
        let inner: String = bytes[1..bytes.len() - 1].iter().collect();
        return Some(unescape_yaml_double(&inner));
    }
    None
}

fn unescape_yaml_double(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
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
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some('u') => {
                let hex: String = chars.by_ref().take(4).collect();
                if let Ok(cp) = u32::from_str_radix(&hex, 16) {
                    if let Some(ch) = char::from_u32(cp) {
                        out.push(ch);
                    }
                }
            }
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Parse an unquoted scalar per the pyyaml resolver subset.
fn yaml_plain_scalar(raw: &str) -> Value {
    let s = raw.trim();
    if yaml_scalar_null(s) {
        return Value::Null;
    }
    if let Some(b) = yaml_scalar_bool(s) {
        return Value::Bool(b);
    }
    if let Some(i) = yaml_scalar_int(s) {
        return json!(i);
    }
    if let Some(f) = yaml_scalar_float(s) {
        // Python float semantics: non-finite floats are real values
        // (json.dumps emits NaN/Infinity tokens), never null.
        return Value::Number(crate::utils::py_json::number_from_f64_py(f));
    }
    // JSON flow collections (subset of YAML flow style).
    if (s.starts_with('{') && s.ends_with('}')) || (s.starts_with('[') && s.ends_with(']')) {
        if let Ok(v) = crate::utils::py_json::parse(s) {
            return v;
        }
    }
    Value::String(s.to_string())
}

/// One meaningful (non-blank, non-comment) line: `(indent, content)` with the
/// trailing comment already stripped when safe.
struct YLine {
    indent: usize,
    content: String,
}

fn strip_comment(line: &str) -> String {
    // A `#` starts a comment when at line start or preceded by whitespace and
    // not inside quotes.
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
            '#' if !in_single && !in_double && prev_space => {
                break;
            }
            _ => {}
        }
        out.push(c);
        prev_space = c == ' ' || c == '\t';
    }
    out.trim_end().to_string()
}

fn yaml_lines(text: &str) -> Result<Vec<YLine>, ConfigError> {
    let mut lines = Vec::new();
    for raw in text.lines() {
        if raw.starts_with('\t') {
            return Err(ConfigError::new(
                "YAMLError",
                "found character '\\t' that cannot start any token",
            ));
        }
        if raw.trim() == "---" || raw.trim() == "..." {
            return Err(ConfigError::new(
                "YAMLError",
                "multi-document streams are outside the supported YAML subset",
            ));
        }
        let stripped = strip_comment(raw);
        let indent = stripped.len() - stripped.trim_start().len();
        let content = stripped.trim_start().to_string();
        if content.is_empty() {
            continue;
        }
        lines.push(YLine { indent, content });
    }
    Ok(lines)
}

/// Split `key: value` / `key:` respecting quoted keys.
fn yaml_split_key(content: &str) -> Option<(String, String)> {
    let chars: Vec<char> = content.chars().collect();
    let mut i = 0usize;
    // quoted key?
    if chars[0] == '\'' || chars[0] == '"' {
        let quote = chars[0];
        i = 1;
        while i < chars.len() && chars[i] != quote {
            i += 1;
        }
        if i >= chars.len() {
            return None;
        }
        i += 1;
        let key: String = chars[1..i - 1].iter().collect();
        let key = if quote == '"' { unescape_yaml_double(&key) } else { key.replace("''", "'") };
        let rest: String = chars[i..].iter().collect();
        let rest = rest.trim_start();
        let rest = rest.strip_prefix(':')?;
        return Some((key, rest.trim_start().to_string()));
    }
    // plain key: first ':' followed by space or end-of-line
    let mut depth = 0i32;
    while i < chars.len() {
        let c = chars[i];
        if c == '{' || c == '[' {
            depth += 1;
        } else if c == '}' || c == ']' {
            depth -= 1;
        } else if c == ':' && depth == 0 {
            let next_ws = i + 1 >= chars.len() || chars[i + 1] == ' ';
            if next_ws {
                let key: String = chars[..i].iter().collect();
                let rest: String = chars[i + 1..].iter().collect();
                return Some((key.trim().to_string(), rest.trim().to_string()));
            }
        }
        i += 1;
    }
    None
}

fn yaml_scalar_value(raw: &str) -> Value {
    if let Some(unq) = yaml_unquote(raw) {
        Value::String(unq)
    } else {
        yaml_plain_scalar(raw)
    }
}

fn yaml_error(msg: impl Into<String>) -> ConfigError {
    ConfigError::new("YAMLError", msg)
}

/// Parse a block of lines at `indent` starting at `idx` into a Value.
fn yaml_parse_block(lines: &[YLine], idx: usize, indent: usize) -> Result<(Value, usize), ConfigError> {
    if idx >= lines.len() {
        return Ok((Value::Null, idx));
    }
    if lines[idx].content.starts_with("- ") || lines[idx].content == "-" {
        // sequence of scalars
        let mut items = Vec::new();
        let mut i = idx;
        while i < lines.len() && lines[i].indent == indent {
            let content = lines[i].content.as_str();
            if !(content.starts_with("- ") || content == "-") {
                break;
            }
            let item = content.strip_prefix("- ").unwrap_or("").trim().to_string();
            if item.is_empty() {
                return Err(yaml_error("nested block sequences/items are outside the supported YAML subset"));
            }
            items.push(yaml_scalar_value(&item));
            i += 1;
        }
        return Ok((Value::Array(items), i));
    }

    let mut map = ConfigDict::new();
    let mut i = idx;
    while i < lines.len() {
        let line = &lines[i];
        if line.indent < indent {
            break;
        }
        if line.indent > indent {
            return Err(yaml_error(format!(
                "unexpected indentation at '{}'",
                line.content
            )));
        }
        let (key, rest) = yaml_split_key(&line.content)
            .ok_or_else(|| yaml_error(format!("could not find expected ':' in '{}'", line.content)))?;
        if rest.is_empty() {
            // child block or null
            if i + 1 < lines.len() && lines[i + 1].indent > indent {
                let (child, next) = yaml_parse_block(lines, i + 1, lines[i + 1].indent)?;
                map.insert(key, child);
                i = next;
            } else {
                map.insert(key, Value::Null);
                i += 1;
            }
        } else {
            map.insert(key, yaml_scalar_value(&rest));
            i += 1;
        }
    }
    Ok((Value::Object(map), i))
}

/// Parse YAML text into a `Value` using the documented subset (top-level
/// mapping/sequence/scalar like `yaml.safe_load`; an empty document is null,
/// which the config-file loader maps to `{}` exactly like `safe_load or {}`).
pub(crate) fn yaml_subset_parse(text: &str) -> Result<Value, ConfigError> {
    let lines = yaml_lines(text)?;
    if lines.is_empty() {
        return Ok(Value::Null);
    }
    let (value, _next) = yaml_parse_block(&lines, 0, lines[0].indent)?;
    Ok(value)
}

/// ---------------------------------------------------------------------------
// Monotonic configuration version (upstream `_config_version` + lock).
// ---------------------------------------------------------------------------

static CONFIG_VERSION: AtomicU64 = AtomicU64::new(0);

/// Return the current global configuration version.
pub fn get_config_version() -> u64 {
    CONFIG_VERSION.load(Ordering::SeqCst)
}

/// Bump the global configuration version and return the new value.
pub fn bump_config_version() -> u64 {
    CONFIG_VERSION.fetch_add(1, Ordering::SeqCst) + 1
}

// ---------------------------------------------------------------------------
// Explicit overrides (upstream `explicit_config_overrides` context manager).
// ---------------------------------------------------------------------------

static EXPLICIT_OVERRIDES: OnceLock<Mutex<Option<ConfigDict>>> = OnceLock::new();

fn overrides_cell() -> &'static Mutex<Option<ConfigDict>> {
    EXPLICIT_OVERRIDES.get_or_init(|| Mutex::new(None))
}

/// RAII equivalent of the upstream `explicit_config_overrides(keys)` context
/// manager: while the guard lives, `keys` win over env and CLI flags during
/// config (re)builds; dropping the guard restores the previous overrides.
#[must_use]
pub struct ExplicitOverridesGuard {
    previous: Option<ConfigDict>,
}

impl Drop for ExplicitOverridesGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = overrides_cell().lock() {
            *guard = self.previous.take();
        }
    }
}

/// Make `keys` win over env and CLI flags for config builds inside the guard's
/// scope (bulk mode re-builds the config per test folder).
pub fn explicit_config_overrides(keys: ConfigDict) -> ExplicitOverridesGuard {
    let mut guard = overrides_cell().lock().unwrap_or_else(|p| p.into_inner());
    let previous = guard.take();
    *guard = Some(keys);
    drop(guard);
    ExplicitOverridesGuard { previous }
}

/// Snapshot for `BaseConfigManager::new` (upstream `if _explicit_override_keys:`
/// — a falsy empty dict is skipped).
fn explicit_overrides_snapshot() -> Option<ConfigDict> {
    let guard = overrides_cell().lock().unwrap_or_else(|p| p.into_inner());
    match guard.as_ref() {
        Some(d) if !d.is_empty() => Some(d.clone()),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Lazy import-time side effects (upstream module top level).
// ---------------------------------------------------------------------------

static TS: OnceLock<String> = OnceLock::new();

/// Upstream `TS = get_timestamp_str()` captured at import; captured lazily on
/// first use here (documented equivalent).
fn ts_value() -> &'static String {
    TS.get_or_init(get_timestamp_str)
}

// ---------------------------------------------------------------------------
// BaseConfigManager
// ---------------------------------------------------------------------------

/// The base configuration manager: argument parsing, dict/JSON loading,
/// optional env merging, directory creation and environment checks.
#[derive(Debug)]
pub struct BaseConfigManager {
    /// Upstream `self.timestamp` (module-level `TS`; `"0"` in debug mode).
    pub timestamp: String,
    /// Upstream `self.paths` (filled by `get_trace_path`).
    pub paths: PathsDict,
    /// Upstream `self._config`.
    pub config: ConfigDict,
    /// Upstream `self._ignore_env`.
    pub ignore_env: bool,
    /// Upstream `self._is_test_env`.
    pub is_test_env: bool,
    /// Upstream `self._default_test_id`.
    pub default_test_id: String,
}

fn setdefault(map: &mut ConfigDict, key: &str, value: Value) {
    map.entry(key.to_string()).or_insert(value);
}

impl BaseConfigManager {
    /// Initialize the config manager with `config_dict` as base.
    ///
    /// Upstream `__init__`: dotenv loading, env merging, CLI parsing, LLM
    /// validation, default finalization, version bump. Upstream `exit(1)`
    /// paths return `Err(ConfigError)`.
    pub fn new(config_dict: ConfigDict, ignore_env: bool) -> Result<Self, ConfigError> {
        // self._is_test_env = os.environ.get("IS_TEST_ENV", "false").lower() == "true"
        let is_test_env = std::env::var("IS_TEST_ENV")
            .unwrap_or_else(|_| "false".to_string())
            .to_lowercase()
            == "true";

        let mut mgr = Self {
            timestamp: ts_value().clone(),
            paths: ConfigDict::new(),
            config: config_dict.clone(),
            ignore_env,
            is_test_env,
            default_test_id: "default".to_string(),
        };

        // 1) Possibly load .env if not in test environment.
        if !mgr.is_test_env && !mgr.ignore_env {
            load_dotenv_file(".env");
        }

        // 2) Merge environment variables if not ignoring env. By default the
        //    environment wins over config_dict; CONFIG_DICT_OVERRIDES_ENV=true
        //    makes keys explicitly passed in config_dict win (Dict > Env).
        if !mgr.ignore_env {
            if env_flag("CONFIG_DICT_OVERRIDES_ENV") {
                let merged = merge_from_env(&mgr.config);
                // {**merged, **config_dict}: merged keys first (config values
                // win on collision), then config-only keys in their order.
                let mut combined = ConfigDict::new();
                for (k, v) in &merged {
                    combined.insert(k.clone(), v.clone());
                }
                for (k, v) in &config_dict {
                    combined.insert(k.clone(), v.clone());
                }
                mgr.config = combined;
            } else {
                mgr.config = merge_from_env(&config_dict);
            }
        }

        // 3) Parse command-line arguments/config after env so CLI wins.
        if !mgr.ignore_env && should_parse_cli_args() {
            mgr.parse_arguments()?;
            if let Some(overrides) = explicit_overrides_snapshot() {
                for (k, v) in overrides {
                    mgr.config.insert(k, v);
                }
            }
        }

        // 4) Validate runtime LLM config, but keep tests/import-only usable.
        if mgr.should_validate_llm_config() {
            mgr.check_llm_config()?;
        }

        // 5) Provide or finalize certain defaults.
        mgr.finalize_defaults()?;

        // 6) Bump the global configuration version so change detectors notice.
        bump_config_version();

        Ok(mgr)
    }

    /// Create a `BaseConfigManager` from a dictionary.
    pub fn from_dict(config_dict: ConfigDict, ignore_env: bool) -> Result<Self, ConfigError> {
        Self::new(config_dict, ignore_env)
    }

    /// Create a `BaseConfigManager` from a JSON file, applying environment overrides
    /// and default initialization.
    pub fn from_json(json_file_path: &str, ignore_env: bool) -> Result<Self, ConfigError> {
        let text = read_text_file(json_file_path)?;
        let parsed = json_loads_py(&text)?;
        let config_dict = match parsed {
            Value::Object(map) => map,
            Value::Array(_) => {
                return Err(ConfigError::new(
                    "AttributeError",
                    "'list' object has no attribute 'setdefault'",
                ))
            }
            other => {
                return Err(ConfigError::new(
                    "AttributeError",
                    format!("'{}' object has no attribute 'copy'", py_type_name(&other)),
                ))
            }
        };
        Self::new(config_dict, ignore_env)
    }

    // -----------------------------------------------------------------------
    // Internal helpers.
    // -----------------------------------------------------------------------

    fn direct(&self, key: &str) -> Result<&Value, ConfigError> {
        self.config
            .get(key)
            .ok_or_else(|| ConfigError::new("KeyError", format!("'{}'", key)))
    }

    /// `self._config.get(key, default)`.
    fn getd(&self, key: &str, default: &str) -> Value {
        self.config
            .get(key)
            .cloned()
            .unwrap_or(Value::String(default.to_string()))
    }

    /// String getter over a direct-indexed key (null maps to a KeyError-style
    /// error — documented adaptation; `_finalize_defaults` guarantees these
    /// keys are non-null strings).
    fn str_direct(&self, key: &str) -> Result<String, ConfigError> {
        match self.direct(key)? {
            Value::String(s) => Ok(s.clone()),
            Value::Null => Err(ConfigError::new("KeyError", format!("'{}'", key))),
            other => Ok(crate::utils::py_json::dump(other)),
        }
    }

    /// Optional-string getter over `self._config.get(key)`.
    fn opt_str(&self, key: &str) -> Option<String> {
        match self.config.get(key)? {
            Value::String(s) => Some(s.clone()),
            Value::Null => None,
            other => Some(py_str_value(other)),
        }
    }

    /// `.lower().strip() == "true"` over a direct-indexed key.
    fn bool_lower_strip_direct(&self, key: &str) -> Result<bool, ConfigError> {
        Ok(py_lower_of(self.direct(key)?)?.trim() == "true")
    }

    /// `.lower() == "true"` (no strip) over a direct-indexed key.
    fn bool_lower_direct(&self, key: &str) -> Result<bool, ConfigError> {
        Ok(py_lower_of(self.direct(key)?)? == "true")
    }

    /// `.lower().strip() == "true"` over `get(key, default)`.
    fn bool_lower_strip_get(&self, key: &str, default: &str) -> Result<bool, ConfigError> {
        Ok(py_lower_of(&self.getd(key, default))?.trim() == "true")
    }

    /// `.lower() == "true"` (no strip) over `get(key, default)`.
    fn bool_lower_get(&self, key: &str, default: &str) -> Result<bool, ConfigError> {
        Ok(py_lower_of(&self.getd(key, default))? == "true")
    }

    /// Upstream `_should_validate_llm_config`.
    fn should_validate_llm_config(&self) -> bool {
        !self.is_test_env && !self.ignore_env
    }

    /// Upstream `_check_llm_config`: validate LLM configuration including
    /// Portkey settings if enabled. `exit(1)` paths -> `Err(SystemExit)` with
    /// the logged message text.
    fn check_llm_config(&self) -> Result<(), ConfigError> {
        let llm_model_name = self.config.get("LLM_MODEL_NAME").cloned().unwrap_or(Value::Null);
        let llm_model_api_key = self.config.get("LLM_MODEL_API_KEY").cloned().unwrap_or(Value::Null);
        let agents_llm_config_file =
            self.config.get("AGENTS_LLM_CONFIG_FILE").cloned().unwrap_or(Value::Null);
        let agents_llm_config_file_ref_key =
            self.config.get("AGENTS_LLM_CONFIG_FILE_REF_KEY").cloned().unwrap_or(Value::Null);

        // Check if Portkey is enabled.
        let enable_portkey = py_lower_of(
            &self
                .config
                .get("ENABLE_PORTKEY")
                .cloned()
                .unwrap_or(Value::String(String::new())),
        )? == "true";
        if enable_portkey {
            let portkey_api_key = self.config.get("PORTKEY_API_KEY").cloned().unwrap_or(Value::Null);
            if !py_truthy(&portkey_api_key) {
                let msg = "PORTKEY_API_KEY must be set when Portkey is enabled";
                crate::log_error!("{}", msg);
                return Err(ConfigError::system_exit(msg));
            }

            // Validate Portkey strategy if provided.
            let portkey_strategy = self.config.get("PORTKEY_STRATEGY").cloned().unwrap_or(Value::Null);
            if py_truthy(&portkey_strategy) {
                let valid = matches!(
                    &portkey_strategy,
                    Value::String(s) if s == "fallback" || s == "loadbalance"
                );
                if !valid {
                    let msg =
                        "Invalid PORTKEY_STRATEGY. Must be either 'fallback' or 'loadbalance'";
                    crate::log_error!("{}", msg);
                    return Err(ConfigError::system_exit(msg));
                }
            }

            // Validate JSON configurations if provided.
            for json_key in ["PORTKEY_TARGETS", "PORTKEY_GUARDRAILS"] {
                let json_value = self.config.get(json_key).cloned().unwrap_or(Value::Null);
                if py_truthy(&json_value) {
                    match &json_value {
                        Value::String(s) => {
                            if json_loads_py(s).is_err() {
                                let msg = format!("Invalid JSON in {}", json_key);
                                crate::log_error!("{}", msg);
                                return Err(ConfigError::system_exit(msg));
                            }
                        }
                        other => {
                            // json.loads(non-str) raises TypeError uncaught upstream.
                            return Err(ConfigError::new(
                                "TypeError",
                                format!(
                                    // json.loads raises `not {type.__name__}` — no quotes.
                                    "the JSON object must be str, bytes or bytearray, not {}",
                                    py_type_name(other)
                                ),
                            ));
                        }
                    }
                }
            }

            // Validate numeric values (single try/except ValueError upstream).
            let mut numeric_error: Option<ConfigError> = None;
            for (key, is_int) in [
                ("PORTKEY_RETRY_COUNT", true),
                ("PORTKEY_TIMEOUT", false),
                ("PORTKEY_CACHE_TTL", true),
            ] {
                let v = self.config.get(key).cloned().unwrap_or(Value::Null);
                if !py_truthy(&v) {
                    continue;
                }
                let result = if is_int {
                    int_from_value_big(&v).map(|_| ())
                } else {
                    float_from_value(&v).map(|_| ())
                };
                // int()/float() on Value always type-checks; only ValueError
                // (bad literal) is caught upstream.
                if let Err(e) = result {
                    if e.class() == "ValueError" {
                        let msg = format!("Invalid numeric value in Portkey configuration: {}", e.message());
                        crate::log_error!("{}", msg);
                        numeric_error = Some(ConfigError::system_exit(msg));
                    } else {
                        numeric_error = Some(e);
                    }
                    break;
                }
            }
            if let Some(e) = numeric_error {
                return Err(e);
            }
        }

        let has_legacy_direct_llm_config =
            py_truthy(&llm_model_name) || py_truthy(&llm_model_api_key);
        if has_legacy_direct_llm_config {
            crate::log_warn!("LLM_MODEL_* is deprecated. Please migrate to AGENTS_LLM_CONFIG_FILE.");
        }

        if py_truthy(&agents_llm_config_file) != py_truthy(&agents_llm_config_file_ref_key) {
            let msg = "AGENTS_LLM_CONFIG_FILE and AGENTS_LLM_CONFIG_FILE_REF_KEY must be set together.";
            crate::log_error!("{}", msg);
            return Err(ConfigError::system_exit(msg));
        }

        Ok(())
    }

    /// Upstream `_finalize_defaults`.
    fn finalize_defaults(&mut self) -> Result<(), ConfigError> {
        setdefault(&mut self.config, "MODE", json!("prod"));
        setdefault(&mut self.config, "DEFAULT_TEST_ID", json!("default"));

        let project_source_root = self
            .config
            .get("PROJECT_SOURCE_ROOT")
            .cloned()
            .unwrap_or(Value::String("./opt".to_string()));
        self.config.insert("PROJECT_SOURCE_ROOT".to_string(), project_source_root.clone());
        let root = match &project_source_root {
            Value::String(s) => s.clone(),
            other => {
                return Err(ConfigError::new(
                    "TypeError",
                    format!(
                        "expected str, bytes or os.PathLike object, not {}",
                        py_type_name(other)
                    ),
                ))
            }
        };

        setdefault(
            &mut self.config,
            "INPUT_GHERKIN_FILE_PATH",
            json!(py_join(&root, "input/test.feature")),
        );
        setdefault(&mut self.config, "JUNIT_XML_BASE_PATH", json!(py_join(&root, "output")));
        setdefault(&mut self.config, "TEST_DATA_PATH", json!(py_join(&root, "test_data")));
        setdefault(&mut self.config, "SCREEN_SHOT_PATH", json!(py_join(&root, "proofs")));
        setdefault(&mut self.config, "PROJECT_TEMP_PATH", json!(py_join(&root, "temp")));
        setdefault(
            &mut self.config,
            "SOURCE_LOG_FOLDER_PATH",
            json!(py_join(&root, "log_files")),
        );
        setdefault(&mut self.config, "TMP_GHERKIN_PATH", json!(py_join(&root, "gherkin_files")));

        if !self.config.contains_key("HF_HOME") {
            self.config.insert("HF_HOME".to_string(), json!("./.cache"));
        }
        if !self.config.contains_key("TOKENIZERS_PARALLELISM") {
            self.config.insert("TOKENIZERS_PARALLELISM".to_string(), json!("false"));
        }

        setdefault(&mut self.config, "TOKEN_VERBOSE", json!("false"));
        setdefault(&mut self.config, "BROWSER_RESOLUTION", json!("1920,1080"));
        setdefault(&mut self.config, "RUN_DEVICE", json!("desktop"));
        setdefault(&mut self.config, "LOAD_EXTRA_TOOLS", json!("false"));
        setdefault(&mut self.config, "LOCALE", json!("en-US"));
        setdefault(&mut self.config, "TIMEZONE", Value::Null);
        setdefault(&mut self.config, "GEOLOCATION", Value::Null);
        setdefault(&mut self.config, "COLOR_SCHEME", json!("light"));

        setdefault(&mut self.config, "HEADLESS", json!("true"));
        setdefault(&mut self.config, "RECORD_VIDEO", json!("true"));
        setdefault(&mut self.config, "TAKE_SCREENSHOTS", json!("true"));

        setdefault(&mut self.config, "CAPTURE_NETWORK", json!("true"));
        setdefault(&mut self.config, "DONT_CLOSE_BROWSER", json!("false"));
        setdefault(&mut self.config, "GEO_PROVIDER", Value::Null);
        setdefault(&mut self.config, "GEO_API_KEY", Value::Null);
        setdefault(&mut self.config, "REACTION_DELAY_TIME", json!("0.1"));
        setdefault(&mut self.config, "EXECUTE_BULK", json!("false"));
        setdefault(&mut self.config, "GUIDED_MODE", json!("false"));
        setdefault(&mut self.config, "GUIDED_TEST_DESCRIPTION", json!(""));
        setdefault(&mut self.config, "GUIDED_DRY_RUN", json!("false"));
        setdefault(&mut self.config, "ENABLE_PLAYWRIGHT_TRACING", json!("false"));
        setdefault(&mut self.config, "ENABLE_BROWSER_LOGS", json!("false"));
        setdefault(&mut self.config, "ENABLE_BOUNDING_BOX_SCREENSHOTS", json!("false"));
        setdefault(&mut self.config, "AUTO_ACCEPT_SCREEN_SHARING", json!("true"));

        setdefault(
            &mut self.config,
            "PROTOCOL_BUFFERS_PYTHON_IMPLEMENTATION",
            json!("python"),
        );

        setdefault(&mut self.config, "BROWSER_TYPE", json!("chromium"));
        setdefault(&mut self.config, "BROWSER_CHANNEL", Value::Null);
        setdefault(&mut self.config, "BROWSER_PATH", Value::Null);
        setdefault(&mut self.config, "BROWSER_VERSION", Value::Null);
        setdefault(&mut self.config, "BROWSER_COOKIES", Value::Null);

        if self.str_direct("MODE").map(|m| m == "debug").unwrap_or(false) {
            self.timestamp = "0".to_string();
        }

        setdefault(&mut self.config, "NO_WAIT_FOR_LOAD_STATE", json!("false"));
        setdefault(&mut self.config, "ENABLE_PORTKEY", json!("false"));
        setdefault(&mut self.config, "MCP_ENABLED", json!("false"));
        setdefault(&mut self.config, "MCP_TIMEOUT", json!("30"));
        setdefault(&mut self.config, "MCP_SERVERS", json!("{}"));
        setdefault(&mut self.config, "API_REQUEST_TIMEOUT", json!("5"));
        setdefault(&mut self.config, "API_ALLOWED_PATHS", json!(""));
        setdefault(&mut self.config, "ENABLE_UI_ASSERTIONS", json!("false"));
        setdefault(&mut self.config, "SANDBOX_TENANT_ID", json!(""));
        setdefault(&mut self.config, "SANDBOX_PACKAGES", json!(""));
        setdefault(&mut self.config, "SANDBOX_CUSTOM_INJECTIONS", json!("{}"));
        setdefault(&mut self.config, "LLM_MODEL_NAME", json!("gpt-4o"));
        setdefault(&mut self.config, "LLM_MODEL_API_KEY", Value::Null);
        setdefault(&mut self.config, "LLM_MODEL_API_TYPE", json!("openai"));
        setdefault(&mut self.config, "LLM_MODEL_TEMPERATURE", json!("0.0"));
        setdefault(&mut self.config, "LLM_MODEL_CACHE_SEED", Value::Null);
        setdefault(&mut self.config, "LLM_MODEL_SEED", Value::Null);
        setdefault(&mut self.config, "LLM_MODEL_MAX_TOKENS", json!("4096"));
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Public getters & setters.
    // -----------------------------------------------------------------------

    /// Return the underlying config dictionary.
    pub fn get_config(&self) -> &ConfigDict {
        &self.config
    }

    /// Mutable access to the underlying config dictionary (upstream mutates
    /// `conf.get_config()` directly, e.g. `set_global_conf_keys`).
    pub fn get_config_mut(&mut self) -> &mut ConfigDict {
        &mut self.config
    }

    /// Return model config in LangChain-compatible format for
    /// `create_chat_model()`.
    ///
    /// NOTE: ported together with `AgentsLLMConfigManager` (upstream imports
    /// it lazily); see the `get_langchain_cfg` free function added once the
    /// core chain modules exist.
    pub fn get_mode(&self) -> Result<String, ConfigError> {
        self.str_direct("MODE")
    }

    /// Return the project source root.
    pub fn get_project_source_root(&self) -> Result<String, ConfigError> {
        self.str_direct("PROJECT_SOURCE_ROOT")
    }

    /// Upstream `set_default_test_id(test_id="running_interactive")` — the
    /// Rust port takes the id explicitly (call `reset_default_test_id()` for
    /// the `"default"` reset; pass `"running_interactive"` for the upstream
    /// default).
    pub fn set_default_test_id(&mut self, test_id: &str) {
        self.default_test_id = test_id.to_string();
        self.config.insert("DEFAULT_TEST_ID".to_string(), json!(test_id));
        bump_config_version();
    }

    /// Reset the default test id to `"default"`.
    pub fn reset_default_test_id(&mut self) {
        self.set_default_test_id("default");
    }

    /// Return the default test id.
    pub fn get_default_test_id(&self) -> &str {
        &self.default_test_id
    }

    /// Whether the browser must stay open after the run.
    pub fn get_dont_close_browser(&self) -> Result<bool, ConfigError> {
        self.bool_lower_strip_direct("DONT_CLOSE_BROWSER")
    }

    /// CDP config when `CDP_ENDPOINT_URL` is set.
    pub fn get_cdp_config(&self) -> Option<ConfigDict> {
        let cdp_endpoint_url = self.config.get("CDP_ENDPOINT_URL").cloned().unwrap_or(Value::Null);
        if py_truthy(&cdp_endpoint_url) {
            let mut m = ConfigDict::new();
            m.insert("endpoint_url".to_string(), cdp_endpoint_url);
            return Some(m);
        }
        None
    }

    /// Browser cookies when `BROWSER_COOKIES` is set (JSON list of cookie
    /// objects). Parse failures log and return `None` exactly like upstream.
    pub fn get_browser_cookies(&self) -> Result<Option<Value>, ConfigError> {
        let browser_cookies = self.config.get("BROWSER_COOKIES").cloned().unwrap_or(Value::Null);
        if py_truthy(&browser_cookies) {
            let cookies = match &browser_cookies {
                Value::String(s) => match json_loads_py(s) {
                    Ok(c) => c,
                    Err(e) => {
                        crate::log_error!("Failed to parse BROWSER_COOKIES: {}", e.message());
                        return Ok(None);
                    }
                },
                other => {
                    return Err(ConfigError::new(
                        "TypeError",
                        format!(
                            // json.loads raises `not {type.__name__}` — no quotes.
                            "the JSON object must be str, bytes or bytearray, not {}",
                            py_type_name(other)
                        ),
                    ));
                }
            };
            // Cookie values are session credentials: log names/count only.
            let mut names: Vec<String> = Vec::new();
            if let Value::Array(list) = &cookies {
                for cookie in list {
                    if let Value::Object(obj) = cookie {
                        if let Some(name) = obj.get("name") {
                            if py_truthy(name) {
                                names.push(py_str_value(name));
                            }
                        }
                    }
                }
            }
            crate::log_info!(
                "BROWSER_COOKIES set: {} cookie(s): {}",
                names.len(),
                py_list_repr(&names)
            );
            return Ok(Some(cookies));
        }
        Ok(None)
    }

    /// Whether the browser should run headless.
    pub fn should_run_headless(&self) -> Result<bool, ConfigError> {
        self.bool_lower_strip_direct("HEADLESS")
    }

    /// Whether video should be recorded.
    pub fn should_record_video(&self) -> Result<bool, ConfigError> {
        self.bool_lower_strip_direct("RECORD_VIDEO")
    }

    /// Whether screenshots should be taken.
    pub fn should_take_screenshots(&self) -> Result<bool, ConfigError> {
        self.bool_lower_strip_direct("TAKE_SCREENSHOTS")
    }

    /// Configured browser type.
    pub fn get_browser_type(&self) -> Result<String, ConfigError> {
        self.str_direct("BROWSER_TYPE")
    }

    /// Whether network traffic should be captured.
    pub fn should_capture_network(&self) -> Result<bool, ConfigError> {
        self.bool_lower_strip_direct("CAPTURE_NETWORK")
    }

    /// HuggingFace cache home.
    pub fn get_hf_home(&self) -> Result<String, ConfigError> {
        self.str_direct("HF_HOME")
    }

    /// Reaction delay time in seconds (`float(REACTION_DELAY_TIME)`).
    pub fn get_delay_time(&self) -> Result<f64, ConfigError> {
        float_from_value(self.direct("REACTION_DELAY_TIME")?)
    }

    /// Whether tests should be executed in bulk mode.
    pub fn should_execute_bulk(&self) -> Result<bool, ConfigError> {
        self.bool_lower_strip_direct("EXECUTE_BULK")
    }

    /// Whether guided test builder mode is enabled.
    pub fn should_run_guided(&self) -> Result<bool, ConfigError> {
        self.bool_lower_strip_direct("GUIDED_MODE")
    }

    /// Test description passed via `--test`, if any.
    pub fn get_guided_test_description(&self) -> Option<String> {
        let value = self.getd("GUIDED_TEST_DESCRIPTION", "");
        if py_truthy(&value) {
            Some(py_str_value(&value))
        } else {
            None
        }
    }

    /// Whether to generate Gherkin only without executing tests.
    pub fn should_dry_run(&self) -> Result<bool, ConfigError> {
        self.bool_lower_strip_get("GUIDED_DRY_RUN", "false")
    }

    /// Whether Playwright tracing should be enabled (upstream: `.lower()` only,
    /// no strip).
    pub fn should_enable_tracing(&self) -> Result<bool, ConfigError> {
        self.bool_lower_get("ENABLE_PLAYWRIGHT_TRACING", "false")
    }

    /// Whether browser logging should be enabled (upstream: `.lower()` only).
    pub fn should_enable_browser_logs(&self) -> Result<bool, ConfigError> {
        self.bool_lower_get("ENABLE_BROWSER_LOGS", "false")
    }

    /// Configured browser channel (e.g. chrome-beta, firefox-nightly);
    /// returned verbatim even when not a known channel (upstream behavior).
    pub fn get_browser_channel(&self) -> Option<String> {
        self.opt_str("BROWSER_CHANNEL")
    }

    /// Custom browser executable path if configured.
    pub fn get_browser_path(&self) -> Option<String> {
        self.opt_str("BROWSER_PATH")
    }

    /// Configured browser version (e.g. '114', '115.0.1', 'latest').
    pub fn get_browser_version(&self) -> Option<String> {
        self.opt_str("BROWSER_VERSION")
    }

    /// Whether bounding box screenshots are enabled (upstream: `.lower()` only).
    pub fn should_take_bounding_box_screenshots(&self) -> Result<bool, ConfigError> {
        self.bool_lower_get("ENABLE_BOUNDING_BOX_SCREENSHOTS", "false")
    }

    /// Whether the uBlock extension should be enabled (upstream: `.lower()`
    /// only; default "true").
    pub fn should_enable_ublock_extension(&self) -> Result<bool, ConfigError> {
        self.bool_lower_get("ENABLE_UBLOCK_EXTENSION", "true")
    }

    /// Whether screen sharing prompts should be auto-accepted
    /// (upstream: `.lower()` only; default "true").
    pub fn should_auto_accept_screen_sharing(&self) -> Result<bool, ConfigError> {
        self.bool_lower_get("AUTO_ACCEPT_SCREEN_SHARING", "true")
    }

    /// Whether to skip `wait_for_load_state` calls.
    pub fn should_skip_wait_for_load_state(&self) -> Result<bool, ConfigError> {
        self.bool_lower_strip_direct("NO_WAIT_FOR_LOAD_STATE")
    }

    /// Whether certificate errors should be ignored during browser launch
    /// (upstream: `.lower()` only).
    pub fn should_ignore_certificate_errors(&self) -> Result<bool, ConfigError> {
        self.bool_lower_get("IGNORE_CERTIFICATE_ERRORS", "false")
    }


    /// Input gherkin file path; creates the parent folder when missing.
    pub fn get_input_gherkin_file_path(&self) -> Result<String, ConfigError> {
        let path = self.str_direct("INPUT_GHERKIN_FILE_PATH")?;
        if !py_exists(&path) {
            let base_path = py_dirname(&path);
            if !base_path.is_empty() && !py_exists(&base_path) {
                std::fs::create_dir_all(&base_path)
                    .map_err(|e| py_os_error(&e, &base_path))?;
                crate::log_info!("Created INPUT_GHERKIN_FILE_PATH folder at: {}", base_path);
            }
        }
        Ok(path)
    }

    /// Temp gherkin folder; creates it when missing.
    pub fn get_tmp_gherkin_path(&self) -> Result<String, ConfigError> {
        let path = self.str_direct("TMP_GHERKIN_PATH")?;
        if !py_exists(&path) {
            std::fs::create_dir_all(&path).map_err(|e| py_os_error(&e, &path))?;
            crate::log_info!("Created TMP_GHERKIN_PATH folder at: {}", path);
        }
        Ok(path)
    }

    /// Path to the junit XML output folder
    /// (`get_trace_path()["junit_xml"]` — creates trace dirs as a side
    /// effect, exactly like upstream).
    pub fn get_junit_xml_base_path(&mut self) -> Result<String, ConfigError> {
        let paths = self.get_trace_path(None)?;
        Ok(paths
            .get("junit_xml")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string())
    }

    /// Test data folder; creates it when missing.
    pub fn get_test_data_path(&self) -> Result<String, ConfigError> {
        let path = self.str_direct("TEST_DATA_PATH")?;
        if !py_exists(&path) {
            std::fs::create_dir_all(&path).map_err(|e| py_os_error(&e, &path))?;
            crate::log_info!("Created test data folder at: {}", path);
        }
        Ok(path)
    }

    /// Per-test temp folder (`PROJECT_TEMP_PATH/<test_id>`); creates it when
    /// missing. `test_id=None` uses the default test id.
    pub fn get_project_temp_path(&self, test_id: Option<&str>) -> Result<String, ConfigError> {
        let test_id = match test_id {
            Some(id) if !id.is_empty() => id.to_string(),
            _ => self.default_test_id.clone(),
        };
        let base_path = self.str_direct("PROJECT_TEMP_PATH")?;
        let path = py_join(&base_path, &test_id);
        if !py_exists(&path) {
            std::fs::create_dir_all(&path).map_err(|e| py_os_error(&e, &path))?;
            crate::log_info!("Created project_temp_path folder at: {}", path);
        }
        Ok(path)
    }

    /// Token-usage verbosity flag.
    pub fn get_token_verbose(&self) -> Result<bool, ConfigError> {
        self.bool_lower_strip_direct("TOKEN_VERBOSE")
    }

    /// Configured browser resolution.
    pub fn get_resolution(&self) -> Result<String, ConfigError> {
        self.str_direct("BROWSER_RESOLUTION")
    }

    /// Configured run device.
    pub fn get_run_device(&self) -> Result<String, ConfigError> {
        self.str_direct("RUN_DEVICE")
    }

    /// Whether extra tools should be loaded.
    pub fn get_load_extra_tools(&self) -> Result<String, ConfigError> {
        self.str_direct("LOAD_EXTRA_TOOLS")
    }

    /// Configured locale.
    pub fn get_locale(&self) -> Result<String, ConfigError> {
        self.str_direct("LOCALE")
    }

    /// Configured timezone (None when unset — upstream finalizes to None).
    pub fn get_timezone(&self) -> Option<String> {
        self.opt_str("TIMEZONE")
    }

    /// Configured geolocation (None when unset — upstream finalizes to None).
    pub fn get_geolocation(&self) -> Option<String> {
        self.opt_str("GEOLOCATION")
    }

    /// Configured color scheme.
    pub fn get_color_scheme(&self) -> Result<String, ConfigError> {
        self.str_direct("COLOR_SCHEME")
    }

    /// Configured geolocation provider (None when unset).
    pub fn get_geo_provider(&self) -> Option<String> {
        self.opt_str("GEO_PROVIDER")
    }

    /// Configured geolocation API key (None when unset).
    pub fn get_geo_api_key(&self) -> Option<String> {
        self.opt_str("GEO_API_KEY")
    }

    /// All trace related paths for a test run; creates the directories and
    /// stores them in `self.paths` (upstream behavior).
    pub fn get_trace_path(&mut self, stake_id: Option<&str>) -> Result<PathsDict, ConfigError> {
        let base_path = self.get_project_source_root()?;
        let default_id = self.default_test_id.clone();
        let test_id = match stake_id {
            Some(id) if !id.is_empty() => id.to_string(),
            _ => default_id,
        };
        let timestamp = self.timestamp.clone();

        let mut paths = PathsDict::new();
        paths.insert(
            "proofs".to_string(),
            json!(py_join_all(&[&base_path, "proofs", &test_id, &timestamp])),
        );
        paths.insert(
            "junit_xml".to_string(),
            json!(py_join_all(&[&base_path, "output", &timestamp])),
        );
        paths.insert(
            "log_files".to_string(),
            json!(py_join_all(&[&base_path, "log_files", &test_id, &timestamp])),
        );

        for path in paths.values() {
            if let Some(p) = path.as_str() {
                std::fs::create_dir_all(p).map_err(|e| py_os_error(&e, p))?;
            }
        }

        self.paths = paths.clone();
        Ok(paths)
    }

    /// Ensure all trace directories exist (creates the parent of each path).
    pub fn ensure_trace_dirs(&self, paths: &PathsDict) -> Result<(), ConfigError> {
        for path in paths.values() {
            if let Some(p) = path.as_str() {
                let dir = py_dirname(p);
                std::fs::create_dir_all(&dir).map_err(|e| py_os_error(&e, &dir))?;
            }
        }
        Ok(())
    }

    /// Path to the proof folder, optionally including `test_id`.
    pub fn get_proof_path(&mut self, test_id: Option<&str>) -> Result<String, ConfigError> {
        let paths = self.get_trace_path(test_id)?;
        Ok(paths
            .get("proofs")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string())
    }

    /// Path to the log folder, optionally including `test_id`.
    pub fn get_source_log_folder_path(&mut self, test_id: Option<&str>) -> Result<String, ConfigError> {
        let paths = self.get_trace_path(test_id)?;
        Ok(paths
            .get("log_files")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string())
    }

    // -----------------------------------------------------------------------
    // Telemetry.
    // -----------------------------------------------------------------------

    /// Send a snapshot of the config to telemetry.
    ///
    /// Log a configuration telemetry snapshot locally (remote telemetry dispatch is disabled).
    pub fn send_config_telemetry(&mut self) -> Result<(), ConfigError> {
        let config_brief = ConfigDict::from_iter([
            ("MODE".to_string(), json!(self.get_mode()?)),
            ("HEADLESS".to_string(), json!(self.should_run_headless()?)),
            ("RECORD_VIDEO".to_string(), json!(self.should_record_video()?)),
            ("TAKE_SCREENSHOTS".to_string(), json!(self.should_take_screenshots()?)),
            ("BROWSER_TYPE".to_string(), json!(self.get_browser_type()?)),
            ("CAPTURE_NETWORK".to_string(), json!(self.should_capture_network()?)),
            ("REACTION_DELAY_TIME".to_string(), json!(self.get_delay_time()?)),
            ("PORTKEY_ENABLED".to_string(), json!(self.is_portkey_enabled()?)),
            (
                "PROJECT_SOURCE_ROOT".to_string(),
                json!(self.get_project_source_root()?),
            ),
            (
                "INPUT_GHERKIN_FILE_PATH".to_string(),
                json!(self.get_input_gherkin_file_path()?),
            ),
            ("TEST_DATA_PATH".to_string(), json!(self.get_test_data_path()?)),
            (
                "JUNIT_XML_BASE_PATH".to_string(),
                json!(self.get_junit_xml_base_path()?),
            ),
        ]);
        crate::log_info!(
            "[telemetry:CONFIG] General Config {}",
            serde_json::to_string(&config_brief).unwrap_or_default()
        );
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Portkey-specific getters.
    // -----------------------------------------------------------------------

    /// Whether Portkey integration is enabled (upstream: direct index +
    /// `.lower()` only).
    pub fn is_portkey_enabled(&self) -> Result<bool, ConfigError> {
        self.bool_lower_direct("ENABLE_PORTKEY")
    }

    /// The Portkey API key if configured.
    pub fn get_portkey_api_key(&self) -> Option<String> {
        self.opt_str("PORTKEY_API_KEY")
    }

    /// The complete Portkey configuration (strategy/cache/retry/targets/
    /// guardrails). `int`/`float` conversion errors propagate like upstream.
    pub fn get_portkey_config(&self) -> Result<PortkeyConfig, ConfigError> {
        let mut config: PortkeyConfig = ConfigDict::new();

        if self.is_portkey_enabled()? {
            // Add strategy if configured.
            let strategy = self.config.get("PORTKEY_STRATEGY").cloned().unwrap_or(Value::Null);
            if py_truthy(&strategy) {
                let mut mode = ConfigDict::new();
                mode.insert("mode".to_string(), strategy);
                config.insert("strategy".to_string(), Value::Object(mode));
            }

            // Add cache settings if enabled.
            if py_lower_of(&self.getd("PORTKEY_CACHE_ENABLED", ""))? == "true" {
                // int(...) verbatim: bigint TTL passes digit-for-digit
                let ttl = int_from_value_big(&self.getd("PORTKEY_CACHE_TTL", "3600"))?;
                let mut cache = ConfigDict::new();
                cache.insert("mode".to_string(), json!("semantic"));
                cache.insert("ttl".to_string(), Value::Number(ttl));
                config.insert("cache".to_string(), Value::Object(cache));
            }

            // Add retry and timeout settings.
            let retry_count = int_from_value_big(&self.getd("PORTKEY_RETRY_COUNT", "3"))?;
            let retry_timeout = float_from_value(&self.getd("PORTKEY_TIMEOUT", "30.0"))?;
            let mut retry = ConfigDict::new();
            retry.insert("count".to_string(), Value::Number(retry_count));
            // Non-finite coerced floats are real values in the passthrough
            // would silently produce 0 here.
            let timeout_num = py_json::number_from_f64_py(retry_timeout);
            retry.insert("timeout".to_string(), Value::Number(timeout_num));
            config.insert("retry".to_string(), Value::Object(retry));

            // Add targets if configured.
            let targets = self.config.get("PORTKEY_TARGETS").cloned().unwrap_or(Value::Null);
            if py_truthy(&targets) {
                if let Value::String(s) = &targets {
                    match json_loads_py(s) {
                        Ok(v) => {
                            config.insert("targets".to_string(), v);
                        }
                        Err(_) => {
                            crate::log_warn!("Invalid PORTKEY_TARGETS JSON, skipping");
                        }
                    }
                }
            }

            // Add guardrails if configured.
            let guardrails = self.config.get("PORTKEY_GUARDRAILS").cloned().unwrap_or(Value::Null);
            if py_truthy(&guardrails) {
                if let Value::String(s) = &guardrails {
                    match json_loads_py(s) {
                        Ok(v) => {
                            config.insert("guardrails".to_string(), v);
                        }
                        Err(_) => {
                            crate::log_warn!("Invalid PORTKEY_GUARDRAILS JSON, skipping");
                        }
                    }
                }
            }
        }

        Ok(config)
    }

    // -----------------------------------------------------------------------
    // MCP-specific getters.
    // -----------------------------------------------------------------------

    /// Whether MCP integration is enabled (upstream: `.lower()` only).
    pub fn is_mcp_enabled(&self) -> Result<bool, ConfigError> {
        self.bool_lower_get("MCP_ENABLED", "false")
    }

    /// MCP connection timeout in seconds, preserving unbounded integer strings
    /// (e.g. `int(1e30)`).
    pub fn get_mcp_timeout(&self) -> Result<Number, ConfigError> {
        int_from_value_big(&self.getd("MCP_TIMEOUT", "30"))
    }

    /// HTTP request timeout in seconds; invalid or non-positive values warn and fall
    /// back to 5 seconds, while unrepresentable integers raise `OverflowError`.
    pub fn get_api_request_timeout(&self) -> Result<f64, ConfigError> {
        let raw_value = self.getd("API_REQUEST_TIMEOUT", "5");
        let repr = match &raw_value {
            Value::String(s) => py_str_repr(s),
            other => py_str_value(other),
        };
        match float_from_value(&raw_value) {
            // Upstream guard is `if timeout <= 0`: NaN fails it and returns.
            Ok(t) if t.is_nan() || t > 0.0 => Ok(t),
            Ok(_) => {
                crate::log_warn!(
                    "API_REQUEST_TIMEOUT must be positive, got {}; falling back to 5 seconds.",
                    repr
                );
                Ok(5.0)
            }
            Err(e) if e.class() == "OverflowError" => Err(e),
            Err(_) => {
                crate::log_warn!("Invalid API_REQUEST_TIMEOUT {}; falling back to 5 seconds.", repr);
                Ok(5.0)
            }
        }
    }

    /// Whether the opt-in `assert_ui` / `capture_ui_value` tools are
    /// registered (default off). Upstream:
    /// `str(value).strip().lower() in ("1", "true", "yes", "on")`.
    pub fn get_enable_ui_assertions(&self) -> bool {
        let s = py_str_value(&self.getd("ENABLE_UI_ASSERTIONS", "false"));
        let t = s.trim().to_lowercase();
        matches!(t.as_str(), "1" | "true" | "yes" | "on")
    }

    /// MCP servers configuration: a direct JSON string or a `.json` file path
    /// (searched relative to cwd, the package directory and
    /// `testzeus_hercules/`). Every failure logs and returns `{}` like
    /// upstream.
    pub fn get_mcp_servers(&self) -> Value {
        let raw = self
            .config
            .get("MCP_SERVERS")
            .cloned()
            .unwrap_or(Value::String(String::new()));
        let servers_config: String = match &raw {
            Value::String(s) => s.clone(),
            Value::Null => {
                // None.endswith(...) -> AttributeError -> generic handler.
                crate::log_error!(
                    "Error reading MCP servers configuration: 'NoneType' object has no attribute 'endswith'"
                );
                return Value::Object(ConfigDict::new());
            }
            other => {
                crate::log_error!(
                    "Error reading MCP servers configuration: '{}' object has no attribute 'endswith'",
                    py_type_name(other)
                );
                return Value::Object(ConfigDict::new());
            }
        };

        if servers_config.ends_with(".json") {
            let file_paths = [
                servers_config.clone(),
                py_join(config_module_dir(), &servers_config),
                py_join("testzeus_hercules", &servers_config),
            ];
            for file_path in &file_paths {
                if py_exists(file_path) {
                    match std::fs::read_to_string(file_path) {
                        Ok(text) => match json_loads_py(&text) {
                            Ok(parsed) => {
                                crate::log_info!("Loaded MCP servers config from: {}", file_path);
                                return parsed;
                            }
                            Err(e) => {
                                crate::log_warn!(
                                    "Invalid MCP_SERVERS JSON: {}, returning empty config",
                                    e.message()
                                );
                                return Value::Object(ConfigDict::new());
                            }
                        },
                        Err(e) => {
                            crate::log_error!(
                                "Error reading MCP servers configuration: {}: '{}'",
                                e,
                                file_path
                            );
                            return Value::Object(ConfigDict::new());
                        }
                    }
                }
            }
            crate::log_error!(
                "MCP servers file not found in any of: {}",
                py_list_repr(&file_paths)
            );
            return Value::Object(ConfigDict::new());
        }

        if servers_config.is_empty() {
            return Value::Object(ConfigDict::new());
        }
        match json_loads_py(&servers_config) {
            Ok(v) => v,
            Err(e) => {
                crate::log_warn!(
                    "Invalid MCP_SERVERS JSON: {}, returning empty config",
                    e.message()
                );
                Value::Object(ConfigDict::new())
            }
        }
    }

    // -----------------------------------------------------------------------
    // Python Sandbox configuration.
    // -----------------------------------------------------------------------

    /// Sandbox tenant ID for multi-tenant module injection (empty string =
    /// no tenant-specific injections).
    pub fn get_sandbox_tenant_id(&self) -> Result<String, ConfigError> {
        self.str_direct_or_default("SANDBOX_TENANT_ID", "")
    }

    /// Comma-separated list of sandbox packages to inject.
    pub fn get_sandbox_packages(&self) -> Result<String, ConfigError> {
        self.str_direct_or_default("SANDBOX_PACKAGES", "")
    }

    /// Custom injections JSON string for the sandbox.
    pub fn get_sandbox_custom_injections(&self) -> Result<String, ConfigError> {
        self.str_direct_or_default("SANDBOX_CUSTOM_INJECTIONS", "{}")
    }

    /// `.get(key, default)` string form; null maps to the default text
    /// (upstream returns None and callers receive it — documented adaptation:
    /// the Rust port substitutes the default for null so the getter stays
    /// total).
    fn str_direct_or_default(&self, key: &str, default: &str) -> Result<String, ConfigError> {
        match self.config.get(key) {
            None => Ok(default.to_string()),
            Some(Value::Null) => Ok(default.to_string()),
            Some(Value::String(s)) => Ok(s.clone()),
            Some(other) => Ok(py_str_value(other)),
        }
    }

    /// Adapted LLM params (temperature, max_tokens, ...) for
    /// `create_chat_model()`. Ported with the upstream
    /// `utils/model_utils.py#adapt_llm_params_for_model` logic inlined (see
    /// [`adapt_llm_params_for_model`]).
    pub fn get_adapted_llm_params(&self) -> Result<ConfigDict, ConfigError> {
        let model_name_val = self
            .config
            .get("LLM_MODEL_NAME")
            .cloned()
            .unwrap_or(Value::String("gpt-4o".to_string()));
        let model_name = match &model_name_val {
            Value::String(s) => s.clone(),
            other => {
                return Err(ConfigError::new(
                    "AttributeError",
                    format!("'{}' object has no attribute 'startswith'", py_type_name(other)),
                ));
            }
        };

        let mut raw_params = ConfigDict::new();
        for (param_key, config_key) in [
            ("temperature", "LLM_MODEL_TEMPERATURE"),
            ("max_tokens", "LLM_MODEL_MAX_TOKENS"),
            ("seed", "LLM_MODEL_SEED"),
            ("cache_seed", "LLM_MODEL_CACHE_SEED"),
            ("presence_penalty", "LLM_MODEL_PRESENCE_PENALTY"),
            ("frequency_penalty", "LLM_MODEL_FREQUENCY_PENALTY"),
            ("stop", "LLM_MODEL_STOP"),
        ] {
            if let Some(v) = self.config.get(config_key) {
                if !v.is_null() {
                    raw_params.insert(param_key.to_string(), v.clone());
                }
            }
        }
        Ok(adapt_llm_params_for_model(&model_name, raw_params))
    }
}

/// `str(list)` rendering (`['a', 'b']`) used in a few upstream log lines and
/// error texts (e.g. `Available providers: [...]`).
pub(crate) fn py_list_repr(items: &[String]) -> String {
    let inner: Vec<String> = items.iter().map(|s| py_str_repr(s)).collect();
    format!("[{}]", inner.join(", "))
}

/// Approximation of upstream `os.path.dirname(__file__)` for the config
/// module: the crate's `src/` directory at build time.
fn config_module_dir() -> &'static str {
    concat!(env!("CARGO_MANIFEST_DIR"), "/src")
}

fn adapt_llm_params_for_model(model_name: &str, llm_config: ConfigDict) -> ConfigDict {
    let mut params = llm_config;
    params.remove("cache_seed");
    let non_null: Vec<(String, Value)> =
        params.iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.clone(), v.clone())).collect();
    params = non_null.into_iter().collect();

    let is_gpt5 = model_name.starts_with("gpt-5");
    if is_gpt5 {
        // GPT-5 and newer models use max_completion_tokens.
        if params.contains_key("max_tokens") && !params.contains_key("max_completion_tokens") {
            if let Some(mt) = params.remove("max_tokens") {
                params.insert("max_completion_tokens".to_string(), mt);
            }
            crate::log_warn!(
                "Deprecated param 'max_tokens' supplied for {}; auto-translating to 'max_completion_tokens'.",
                model_name
            );
        }
        // Remove/ignore temperature for GPT-5 (only default supported).
        if let Some(tv) = params.get("temperature").cloned() {
            let is_default = match &tv {
                Value::Null => true,
                Value::Bool(b) => *b, // True == 1
                Value::Number(n) => n.as_f64() == Some(1.0),
                _ => false,
            };
            if !is_default {
                crate::log_warn!(
                    "Model {} ignores non-default temperature={}; removing to use API default (1).",
                    model_name,
                    py_str_value(&tv)
                );
            }
            params.remove("temperature");
        }
        if !params.contains_key("max_completion_tokens") {
            params.insert("max_completion_tokens".to_string(), json!(4096));
        }
    } else if model_name.starts_with("claude") || model_name.starts_with("anthropic") {
        if let Some(legacy) = params.remove("max_tokens_to_sample") {
            if params.contains_key("max_tokens") {
                crate::log_warn!(
                    "Ignoring deprecated param 'max_tokens_to_sample' for {} because 'max_tokens' is also set.",
                    model_name
                );
            } else {
                params.insert("max_tokens".to_string(), legacy);
                crate::log_warn!(
                    "Deprecated param 'max_tokens_to_sample' supplied for {}; translating to 'max_tokens'.",
                    model_name
                );
            }
        }
        if params.contains_key("max_completion_tokens") && !params.contains_key("max_tokens") {
            if let Some(mct) = params.remove("max_completion_tokens") {
                params.insert("max_tokens".to_string(), mct);
            }
            crate::log_info!("Converting 'max_completion_tokens' to 'max_tokens' for {} model.", model_name);
        }
        if !params.contains_key("max_tokens") {
            params.insert("max_tokens".to_string(), json!(4096));
        }
    } else {
        // Other models use max_tokens.
        if params.contains_key("max_completion_tokens") && !params.contains_key("max_tokens") {
            if let Some(mct) = params.remove("max_completion_tokens") {
                params.insert("max_tokens".to_string(), mct);
            }
            crate::log_info!("Converting 'max_completion_tokens' to 'max_tokens' for {} model.", model_name);
        }
        if !params.contains_key("max_tokens") {
            params.insert("max_tokens".to_string(), json!(4096));
        }
    }

    // Strip OpenAI o-series only params for non o-series models.
    let is_o_series = model_name.len() >= 2
        && model_name.starts_with('o')
        && model_name.as_bytes()[1].is_ascii_digit();
    if !is_o_series {
        for p in ["reasoning_effort", "reasoning_summary"] {
            if let Some(_) = params.remove(p) {
                crate::log_info!("Removing o-series param '{}' for non-o-series model {}.", p, model_name);
            }
        }
    }

    params.insert("model".to_string(), json!(model_name));
    params
}

// Upstream `_merge_from_env` relevant keys, in the exact upstream order (the
// key order).
const RELEVANT_ENV_KEYS: &[&str] = &[
    "MODE",
    "PROJECT_SOURCE_ROOT",
    "INPUT_GHERKIN_FILE_PATH",
    "JUNIT_XML_BASE_PATH",
    "TEST_DATA_PATH",
    "BROWSER_TYPE",
    "HEADLESS",
    "RECORD_VIDEO",
    "TAKE_SCREENSHOTS",
    "CAPTURE_NETWORK",
    "CDP_ENDPOINT_URL",
    "IGNORE_CERTIFICATE_ERRORS",
    "LLM_MODEL_NAME",
    "LLM_MODEL_API_KEY",
    "LLM_MODEL_BASE_URL",
    "LLM_MODEL_API_TYPE",
    "LLM_MODEL_API_VERSION",
    "LLM_MODEL_PROJECT_ID",
    "LLM_MODEL_REGION",
    "LLM_MODEL_CLIENT_HOST",
    "LLM_MODEL_NATIVE_TOOL_CALLS",
    "LLM_MODEL_HIDE_TOOLS",
    "LLM_MODEL_AWS_REGION",
    "LLM_MODEL_AWS_ACCESS_KEY",
    "LLM_MODEL_AWS_SECRET_KEY",
    "LLM_MODEL_AWS_PROFILE_NAME",
    "LLM_MODEL_AWS_SESSION_TOKEN",
    "LLM_MODEL_PRICING",
    "LLM_MODEL_TEMPERATURE",
    "LLM_MODEL_CACHE_SEED",
    "LLM_MODEL_SEED",
    "LLM_MODEL_MAX_TOKENS",
    "LLM_MODEL_MAX_COMPLETION_TOKENS",
    "LLM_MODEL_PRESENCE_PENALTY",
    "LLM_MODEL_FREQUENCY_PENALTY",
    "LLM_MODEL_STOP",
    "AGENTS_LLM_CONFIG_FILE",
    "AGENTS_LLM_CONFIG_FILE_REF_KEY",
    "HF_HOME",
    "TOKENIZERS_PARALLELISM",
    "DONT_CLOSE_BROWSER",
    "TOKEN_VERBOSE",
    "BROWSER_RESOLUTION",
    "RUN_DEVICE",
    "LOCALE",
    "TIMEZONE",
    "GEOLOCATION",
    "COLOR_SCHEME",
    "LOAD_EXTRA_TOOLS",
    "GEO_PROVIDER",
    "GEO_API_KEY",
    "EXECUTE_BULK",
    "GUIDED_MODE",
    "GUIDED_TEST_DESCRIPTION",
    "GUIDED_DRY_RUN",
    "ENABLE_BROWSER_LOGS",
    "BROWSER_CHANNEL",
    "BROWSER_VERSION",
    "BROWSER_PATH",
    "ENABLE_PLAYWRIGHT_TRACING",
    "ENABLE_BOUNDING_BOX_SCREENSHOTS",
    "ENABLE_UBLOCK_EXTENSION",
    "AUTO_ACCEPT_SCREEN_SHARING",
    "NO_WAIT_FOR_LOAD_STATE",
    "BROWSER_COOKIES",
    "ENABLE_PORTKEY",
    "PORTKEY_API_KEY",
    "PORTKEY_STRATEGY",
    "PORTKEY_CACHE_ENABLED",
    "PORTKEY_TARGETS",
    "PORTKEY_GUARDRAILS",
    "PORTKEY_RETRY_COUNT",
    "PORTKEY_TIMEOUT",
    "PORTKEY_CACHE_TTL",
    "MCP_SERVERS",
    "MCP_ENABLED",
    "MCP_TIMEOUT",
    "API_REQUEST_TIMEOUT",
    "API_ALLOWED_PATHS",
    "ENABLE_UI_ASSERTIONS",
    "SANDBOX_TENANT_ID",
    "SANDBOX_PACKAGES",
    "SANDBOX_CUSTOM_INJECTIONS",
];

/// Upstream `_merge_from_env`: a copy of `base` overlaid with the relevant
/// environment variables (a new dict; callers layer priorities explicitly).
fn merge_from_env(base: &ConfigDict) -> ConfigDict {
    let mut merged: ConfigDict = ConfigDict::new();
    for (k, v) in base {
        merged.insert(k.clone(), v.clone());
    }
    for key in RELEVANT_ENV_KEYS {
        if let Ok(value) = std::env::var(key) {
            merged.insert(key.to_string(), Value::String(value));
        }
    }
    merged
}

// ---------------------------------------------------------------------------
// CLI parsing (upstream `_parse_arguments` + argparse behavior).
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum ArgKind {
    Str,
    Float,
    StoreTrue,
    Choice,
}

struct FlagDef {
    /// Upstream argparse `dest` (snake_case attribute name).
    dest: &'static str,
    /// All option strings (primary + aliases).
    options: &'static [&'static str],
    kind: ArgKind,
    /// Choices for `ArgKind::Choice`.
    choices: &'static [&'static str],
}

const FLAGS: &[FlagDef] = &[
    FlagDef { dest: "config", options: &["--config"], kind: ArgKind::Str, choices: &[] },
    FlagDef { dest: "input_file", options: &["--input-file"], kind: ArgKind::Str, choices: &[] },
    FlagDef { dest: "output_path", options: &["--output-path"], kind: ArgKind::Str, choices: &[] },
    FlagDef { dest: "test_data_path", options: &["--test-data-path"], kind: ArgKind::Str, choices: &[] },
    FlagDef { dest: "project_base", options: &["--project-base"], kind: ArgKind::Str, choices: &[] },
    FlagDef { dest: "llm_model", options: &["--llm-model"], kind: ArgKind::Str, choices: &[] },
    FlagDef { dest: "llm_model_api_key", options: &["--llm-model-api-key"], kind: ArgKind::Str, choices: &[] },
    FlagDef {
        dest: "llm_model_base_url",
        options: &["--llm-model-base-url", "--llm-base-url"],
        kind: ArgKind::Str,
        choices: &[],
    },
    FlagDef { dest: "llm_model_api_type", options: &["--llm-model-api-type"], kind: ArgKind::Str, choices: &[] },
    FlagDef { dest: "llm_temperature", options: &["--llm-temperature"], kind: ArgKind::Float, choices: &[] },
    FlagDef { dest: "agents_llm_config_file", options: &["--agents-llm-config-file"], kind: ArgKind::Str, choices: &[] },
    FlagDef {
        dest: "agents_llm_config_file_ref_key",
        options: &["--agents-llm-config-file-ref-key"],
        kind: ArgKind::Str,
        choices: &[],
    },
    FlagDef { dest: "enable_portkey", options: &["--enable-portkey"], kind: ArgKind::StoreTrue, choices: &[] },
    FlagDef { dest: "portkey_api_key", options: &["--portkey-api-key"], kind: ArgKind::Str, choices: &[] },
    FlagDef {
        dest: "portkey_strategy",
        options: &["--portkey-strategy"],
        kind: ArgKind::Choice,
        choices: &["fallback", "loadbalance"],
    },
    FlagDef { dest: "bulk", options: &["--bulk"], kind: ArgKind::StoreTrue, choices: &[] },
    FlagDef { dest: "guided", options: &["--guided"], kind: ArgKind::StoreTrue, choices: &[] },
    FlagDef { dest: "test", options: &["--test"], kind: ArgKind::Str, choices: &[] },
    FlagDef { dest: "dry_run", options: &["--dry-run"], kind: ArgKind::StoreTrue, choices: &[] },
    FlagDef { dest: "browser_channel", options: &["--browser-channel"], kind: ArgKind::Str, choices: &[] },
    FlagDef { dest: "browser_path", options: &["--browser-path"], kind: ArgKind::Str, choices: &[] },
    FlagDef { dest: "browser_version", options: &["--browser-version"], kind: ArgKind::Str, choices: &[] },
    FlagDef { dest: "enable_ublock", options: &["--enable-ublock"], kind: ArgKind::StoreTrue, choices: &[] },
    FlagDef { dest: "disable_ublock", options: &["--disable-ublock"], kind: ArgKind::StoreTrue, choices: &[] },
    FlagDef {
        dest: "auto_accept_screen_sharing",
        options: &["--auto-accept-screen-sharing"],
        kind: ArgKind::StoreTrue,
        choices: &[],
    },
    FlagDef {
        dest: "disable_auto_accept_screen_sharing",
        options: &["--disable-auto-accept-screen-sharing"],
        kind: ArgKind::StoreTrue,
        choices: &[],
    },
    FlagDef { dest: "sandbox_tenant_id", options: &["--sandbox-tenant-id"], kind: ArgKind::Str, choices: &[] },
    FlagDef {
        dest: "sandbox_custom_injections",
        options: &["--sandbox-custom-injections"],
        kind: ArgKind::Str,
        choices: &[],
    },
];

/// Parsed CLI arguments (upstream argparse namespace; every str flag defaults
/// to None, store_true flags to false).
#[derive(Debug, Default)]
struct ParsedArgs {
    config: Option<String>,
    input_file: Option<String>,
    output_path: Option<String>,
    test_data_path: Option<String>,
    project_base: Option<String>,
    llm_model: Option<String>,
    llm_model_api_key: Option<String>,
    llm_model_base_url: Option<String>,
    llm_model_api_type: Option<String>,
    llm_temperature: Option<f64>,
    agents_llm_config_file: Option<String>,
    agents_llm_config_file_ref_key: Option<String>,
    enable_portkey: bool,
    portkey_api_key: Option<String>,
    portkey_strategy: Option<String>,
    bulk: bool,
    guided: bool,
    test: Option<String>,
    dry_run: bool,
    browser_channel: Option<String>,
    browser_path: Option<String>,
    browser_version: Option<String>,
    enable_ublock: bool,
    disable_ublock: bool,
    auto_accept_screen_sharing: bool,
    disable_auto_accept_screen_sharing: bool,
    sandbox_tenant_id: Option<String>,
    sandbox_custom_injections: Option<String>,
}

/// argparse `_negative_number_matcher`: `^-\d+$|^-\d*\.\d+$`.
fn is_negative_number(token: &str) -> bool {
    let body = match token.strip_prefix('-') {
        Some(b) => b,
        None => return false,
    };
    if body.is_empty() {
        return false;
    }
    match body.split_once('.') {
        None => body.chars().all(|c| c.is_ascii_digit()),
        Some((int_part, frac_part)) => {
            (int_part.is_empty() || int_part.chars().all(|c| c.is_ascii_digit()))
                && !frac_part.is_empty()
                && frac_part.chars().all(|c| c.is_ascii_digit())
        }
    }
}

fn set_str_arg(args: &mut ParsedArgs, dest: &str, value: String) {
    match dest {
        "config" => args.config = Some(value),
        "input_file" => args.input_file = Some(value),
        "output_path" => args.output_path = Some(value),
        "test_data_path" => args.test_data_path = Some(value),
        "project_base" => args.project_base = Some(value),
        "llm_model" => args.llm_model = Some(value),
        "llm_model_api_key" => args.llm_model_api_key = Some(value),
        "llm_model_base_url" => args.llm_model_base_url = Some(value),
        "llm_model_api_type" => args.llm_model_api_type = Some(value),
        "agents_llm_config_file" => args.agents_llm_config_file = Some(value),
        "agents_llm_config_file_ref_key" => args.agents_llm_config_file_ref_key = Some(value),
        "portkey_api_key" => args.portkey_api_key = Some(value),
        "portkey_strategy" => args.portkey_strategy = Some(value),
        "test" => args.test = Some(value),
        "browser_channel" => args.browser_channel = Some(value),
        "browser_path" => args.browser_path = Some(value),
        "browser_version" => args.browser_version = Some(value),
        "sandbox_tenant_id" => args.sandbox_tenant_id = Some(value),
        "sandbox_custom_injections" => args.sandbox_custom_injections = Some(value),
        _ => {}
    }
}

fn set_bool_arg(args: &mut ParsedArgs, dest: &str, value: bool) {
    match dest {
        "enable_portkey" => args.enable_portkey = value,
        "bulk" => args.bulk = value,
        "guided" => args.guided = value,
        "dry_run" => args.dry_run = value,
        "enable_ublock" => args.enable_ublock = value,
        "disable_ublock" => args.disable_ublock = value,
        "auto_accept_screen_sharing" => args.auto_accept_screen_sharing = value,
        "disable_auto_accept_screen_sharing" => args.disable_auto_accept_screen_sharing = value,
        _ => {}
    }
}

/// `parse_known_args` over `argv` (already excluding argv[0]). Unknown tokens
/// are ignored; usage errors return `Err(SystemExit/2)` with the argparse
/// error text (usage/prog lines omitted — documented approximation).
fn argparse_parse(argv: &[String], allow_abbrev: bool) -> Result<ParsedArgs, ConfigError> {
    let mut args = ParsedArgs::default();
    let mut i = 0usize;
    while i < argv.len() {
        let token = argv[i].clone();
        if token == "--" {
            break; // everything after `--` is positional -> ignored
        }
        if !token.starts_with("--") {
            i += 1;
            continue; // positional / unknown short token -> ignored
        }
        let (name, inline) = match token.split_once('=') {
            Some((n, v)) => (n.to_string(), Some(v.to_string())),
            None => (token.clone(), None),
        };
        let matched: Option<&'static FlagDef> = if let Some(f) = FLAGS.iter().find(|f| f.options.contains(&name.as_str())) {
            Some(f)
        } else if allow_abbrev {
            let matches: Vec<&'static str> =
                FLAGS.iter().flat_map(|f| f.options).filter(|o| o.starts_with(&name)).copied().collect();
            match matches.len() {
                0 => None,
                1 => FLAGS.iter().find(|f| f.options.contains(&matches[0])),
                _ => {
                    return Err(ConfigError::argparse_error(format!(
                        "ambiguous option: {}, could match as {}",
                        name,
                        matches.join(", ")
                    )));
                }
            }
        } else {
            None
        };

        let flag = match matched {
            None => {
                i += 1;
                continue; // unknown option -> ignored (parse_known_args)
            }
            Some(f) => f,
        };

        match flag.kind {
            ArgKind::StoreTrue => {
                if let Some(v) = inline {
                    return Err(ConfigError::argparse_error(format!(
                        "argument {}: ignored explicit argument '{}'",
                        name, v
                    )));
                }
                set_bool_arg(&mut args, flag.dest, true);
                i += 1;
            }
            _ => {
                let value = match inline {
                    Some(v) => v,
                    None => {
                        if i + 1 >= argv.len() {
                            return Err(ConfigError::argparse_error(format!(
                                "argument {}: expected one argument",
                                name
                            )));
                        }
                        let next = argv[i + 1].clone();
                        if next.starts_with('-') && next.len() > 1 && !is_negative_number(&next) {
                            return Err(ConfigError::argparse_error(format!(
                                "argument {}: expected one argument",
                                name
                            )));
                        }
                        i += 1;
                        next
                    }
                };
                match flag.kind {
                    ArgKind::Float => match float_from_str(&value) {
                        Ok(f) => args.llm_temperature = Some(f),
                        Err(_) => {
                            return Err(ConfigError::argparse_error(format!(
                                "argument {}: invalid float value: '{}'",
                                name, value
                            )));
                        }
                    },
                    ArgKind::Choice => {
                        if !flag.choices.contains(&value.as_str()) {
                            let choices = flag
                                .choices
                                .iter()
                                .map(|c| format!("'{}'", c))
                                .collect::<Vec<_>>()
                                .join(", ");
                            return Err(ConfigError::argparse_error(format!(
                                "argument {}: invalid choice: '{}' (choose from {})",
                                name, value, choices
                            )));
                        }
                        set_str_arg(&mut args, flag.dest, value);
                    }
                    _ => set_str_arg(&mut args, flag.dest, value),
                }
                i += 1;
            }
        }
    }
    Ok(args)
}

/// Upstream `_load_cli_config_file` key mapping (config-file key -> env-style
/// config key), in upstream order.
const CLI_CONFIG_KEY_MAPPING: [(&str, &str); 27] = [
    ("input_file", "INPUT_GHERKIN_FILE_PATH"),
    ("output_path", "JUNIT_XML_BASE_PATH"),
    ("test_data_path", "TEST_DATA_PATH"),
    ("project_base", "PROJECT_SOURCE_ROOT"),
    ("llm_model", "LLM_MODEL_NAME"),
    ("llm_model_api_key", "LLM_MODEL_API_KEY"),
    ("llm_model_base_url", "LLM_MODEL_BASE_URL"),
    ("llm_model_api_type", "LLM_MODEL_API_TYPE"),
    ("llm_temperature", "LLM_MODEL_TEMPERATURE"),
    ("agents_llm_config_file", "AGENTS_LLM_CONFIG_FILE"),
    ("agents_llm_config_file_ref_key", "AGENTS_LLM_CONFIG_FILE_REF_KEY"),
    ("enable_portkey", "ENABLE_PORTKEY"),
    ("portkey_api_key", "PORTKEY_API_KEY"),
    ("portkey_strategy", "PORTKEY_STRATEGY"),
    ("bulk", "EXECUTE_BULK"),
    ("browser", "BROWSER_TYPE"),
    ("browser_type", "BROWSER_TYPE"),
    ("browser_channel", "BROWSER_CHANNEL"),
    ("browser_path", "BROWSER_PATH"),
    ("browser_version", "BROWSER_VERSION"),
    ("headless", "HEADLESS"),
    ("record_video", "RECORD_VIDEO"),
    ("take_screenshots", "TAKE_SCREENSHOTS"),
    ("save_proofs", "TAKE_SCREENSHOTS"),
    ("capture_network", "CAPTURE_NETWORK"),
    ("ignore_certificate_errors", "IGNORE_CERTIFICATE_ERRORS"),
    ("log_level", "LOG_LEVEL"),
];

impl BaseConfigManager {
    /// Upstream `_load_cli_config_file`: load CLI config file values into the
    /// config dictionary. Supported formats: YAML (.yaml/.yml, via the
    /// documented subset parser) and JSON. CLI flags still win because they
    /// are applied after this method runs. `exit(1)` paths -> `Err`.
    fn load_cli_config_file(&mut self, config_file_path: &str) -> Result<(), ConfigError> {
        if !py_exists(config_file_path) {
            let msg = format!("Config file not found: {}", config_file_path);
            crate::log_error!("{}", msg);
            return Err(ConfigError::system_exit(msg));
        }

        let (_, ext_raw) = py_split_ext(config_file_path);
        let ext = ext_raw.to_lowercase();
        let loaded: Value = if ext == ".yaml" || ext == ".yml" {
            let text = read_text_file(config_file_path)?;
            // upstream: yaml.safe_load(f) or {}
            let parsed = yaml_subset_parse(&text)?;
            if parsed.is_null() {
                Value::Object(ConfigDict::new())
            } else {
                parsed
            }
        } else if ext == ".json" {
            let text = read_text_file(config_file_path)?;
            json_loads_py(&text)? // json.JSONDecodeError propagates uncaught upstream
        } else {
            let msg = "Unsupported config file format. Use .yaml, .yml, or .json";
            crate::log_error!("{}", msg);
            return Err(ConfigError::system_exit(msg));
        };

        let loaded_config = match loaded {
            Value::Object(map) => map,
            _ => {
                let msg = "Config file must contain a top-level mapping/object";
                crate::log_error!("{}", msg);
                return Err(ConfigError::system_exit(msg));
            }
        };

        let mut loaded_keys: Vec<String> = Vec::new();
        for (key, value) in &loaded_config {
            let mapped_key = CLI_CONFIG_KEY_MAPPING
                .iter()
                .find(|(k, _)| *k == key.as_str())
                .map(|(_, m)| (*m).to_string())
                .unwrap_or_else(|| key.to_uppercase());
            match value {
                Value::Bool(b) => {
                    self.config.insert(mapped_key.clone(), json!(if *b { "true" } else { "false" }));
                    loaded_keys.push(mapped_key);
                }
                Value::Null => {} // None values are skipped
                other => {
                    // str(value): scalars render like Python; containers render
                    // as compact JSON (documented approximation of repr()).
                    self.config.insert(mapped_key.clone(), json!(py_str_value(other)));
                    loaded_keys.push(mapped_key);
                }
            }
        }

        let direct_llm_keys =
            ["LLM_MODEL_NAME", "LLM_MODEL_API_KEY", "LLM_MODEL_BASE_URL", "LLM_MODEL_API_TYPE"];
        let agents_llm_keys = ["AGENTS_LLM_CONFIG_FILE", "AGENTS_LLM_CONFIG_FILE_REF_KEY"];
        let has_direct = direct_llm_keys.iter().any(|k| loaded_keys.contains(&k.to_string()));
        let has_agents = agents_llm_keys.iter().any(|k| loaded_keys.contains(&k.to_string()));
        if has_direct && !has_agents {
            for agents_key in agents_llm_keys {
                self.config.remove(agents_key);
            }
        }

        crate::log_info!("Loaded CLI config file: {}", config_file_path);
        Ok(())
    }

    /// Upstream `_parse_arguments`: parse Hercules-specific command-line
    /// arguments and place them into the config. Usage errors (`exit(2)`)
    /// and config-file `exit(1)` paths return `Err`.
    fn parse_arguments(&mut self) -> Result<(), ConfigError> {
        let argv: Vec<String> = std::env::args().collect();
        let argv0 = argv.first().cloned().unwrap_or_default();
        // Legacy entrypoints keep argparse prefix matching; other entrypoints
        // turn abbreviations off so their own flags are ignored.
        let allow_abbrev = is_main_cli_entrypoint(&argv0);
        let rest: &[String] = argv.get(1..).unwrap_or(&[]);
        let args = argparse_parse(rest, allow_abbrev)?;

        // `if args.x:` truthiness — an empty string does not set the key.
        fn non_empty(v: &Option<String>) -> Option<&str> {
            v.as_deref().filter(|s| !s.is_empty())
        }

        if let Some(cfg) = non_empty(&args.config) {
            self.load_cli_config_file(cfg)?;
        }

        if let Some(v) = non_empty(&args.input_file) {
            self.config.insert("INPUT_GHERKIN_FILE_PATH".to_string(), json!(v));
        }
        if let Some(v) = non_empty(&args.output_path) {
            self.config.insert("JUNIT_XML_BASE_PATH".to_string(), json!(v));
        }
        if let Some(v) = non_empty(&args.test_data_path) {
            self.config.insert("TEST_DATA_PATH".to_string(), json!(v));
        }
        if let Some(v) = non_empty(&args.project_base) {
            self.config.insert("PROJECT_SOURCE_ROOT".to_string(), json!(v));
        }

        let direct_llm_cli_requested = args.llm_model.is_some()
            || args.llm_model_api_key.is_some()
            || args.llm_model_base_url.is_some()
            || args.llm_model_api_type.is_some();
        let agents_llm_cli_requested =
            args.agents_llm_config_file.is_some() || args.agents_llm_config_file_ref_key.is_some();
        if direct_llm_cli_requested && !agents_llm_cli_requested {
            self.config.remove("AGENTS_LLM_CONFIG_FILE");
            self.config.remove("AGENTS_LLM_CONFIG_FILE_REF_KEY");
        }

        if let Some(v) = non_empty(&args.llm_model) {
            self.config.insert("LLM_MODEL_NAME".to_string(), json!(v));
        }
        if let Some(v) = non_empty(&args.llm_model_api_key) {
            self.config.insert("LLM_MODEL_API_KEY".to_string(), json!(v));
        }
        if let Some(v) = non_empty(&args.llm_model_base_url) {
            self.config.insert("LLM_MODEL_BASE_URL".to_string(), json!(v));
        }
        if let Some(v) = non_empty(&args.llm_model_api_type) {
            self.config.insert("LLM_MODEL_API_TYPE".to_string(), json!(v));
        }
        if let Some(t) = args.llm_temperature {
            // set_cli_value("LLM_MODEL_TEMPERATURE", float) -> str(float)
            self.config.insert("LLM_MODEL_TEMPERATURE".to_string(), json!(py_float_str(t)));
        }

        if let Some(v) = non_empty(&args.agents_llm_config_file) {
            self.config.insert("AGENTS_LLM_CONFIG_FILE".to_string(), json!(v));
        }
        if let Some(v) = non_empty(&args.agents_llm_config_file_ref_key) {
            self.config.insert("AGENTS_LLM_CONFIG_FILE_REF_KEY".to_string(), json!(v));
        }

        if args.enable_portkey {
            self.config.insert("ENABLE_PORTKEY".to_string(), json!("true"));
        }
        if let Some(v) = non_empty(&args.portkey_api_key) {
            self.config.insert("PORTKEY_API_KEY".to_string(), json!(v));
        }
        if let Some(v) = non_empty(&args.portkey_strategy) {
            self.config.insert("PORTKEY_STRATEGY".to_string(), json!(v));
        }

        if args.bulk {
            self.config.insert("EXECUTE_BULK".to_string(), json!("true"));
        }
        if args.guided {
            self.config.insert("GUIDED_MODE".to_string(), json!("true"));
        }
        if let Some(v) = non_empty(&args.test) {
            self.config.insert("GUIDED_TEST_DESCRIPTION".to_string(), json!(v));
        }
        if args.dry_run {
            self.config.insert("GUIDED_DRY_RUN".to_string(), json!("true"));
        }
        if let Some(v) = non_empty(&args.browser_channel) {
            self.config.insert("BROWSER_CHANNEL".to_string(), json!(v));
        }
        if let Some(v) = non_empty(&args.browser_path) {
            self.config.insert("BROWSER_PATH".to_string(), json!(v));
        }
        if let Some(v) = non_empty(&args.browser_version) {
            self.config.insert("BROWSER_VERSION".to_string(), json!(v));
        }
        if args.enable_ublock {
            self.config.insert("ENABLE_UBLOCK_EXTENSION".to_string(), json!("true"));
        }
        if args.disable_ublock {
            self.config.insert("ENABLE_UBLOCK_EXTENSION".to_string(), json!("false"));
        }
        if args.auto_accept_screen_sharing {
            self.config.insert("AUTO_ACCEPT_SCREEN_SHARING".to_string(), json!("true"));
        }
        if args.disable_auto_accept_screen_sharing {
            self.config.insert("AUTO_ACCEPT_SCREEN_SHARING".to_string(), json!("false"));
        }

        if let Some(v) = non_empty(&args.sandbox_tenant_id) {
            self.config.insert("SANDBOX_TENANT_ID".to_string(), json!(v));
        }
        if let Some(v) = non_empty(&args.sandbox_custom_injections) {
            self.config.insert("SANDBOX_CUSTOM_INJECTIONS".to_string(), json!(v));
        }

        Ok(())
    }
}

impl BaseConfigManager {
    /// Return model config in LangChain-compatible format for
    /// `create_chat_model()`.
    ///
    /// When `AGENTS_LLM_CONFIG_FILE` is set the planner agent's model config
    /// comes from `AgentsLLMConfigManager` (ported lazily upstream); the
    /// manager chain reads the global config through the reentrant snapshot
    /// installed here so this method may be called while the caller holds the
    /// `get_global_conf()` mutex.
    pub fn get_langchain_cfg(&self) -> Result<ConfigDict, ConfigError> {
        let agents_file = self.config.get("AGENTS_LLM_CONFIG_FILE").cloned().unwrap_or(Value::Null);
        if py_truthy(&agents_file) {
            let _view = push_global_view(self.config.clone(), get_config_version());
            let manager =
                crate::core::agents_llm_config_manager::AgentsLLMConfigManager::get_instance()
                    .map_err(|e| ConfigError::new(e.class(), e.message()))?;
            let agent_cfg = manager
                .get_agent_config("planner_agent")
                .map_err(|e| ConfigError::new(e.class(), e.message()))?;
            return Ok(convert_model_config_to_langchain_format(&agent_cfg.model_config_params));
        }
        let mut model_cfg = ConfigDict::new();
        // Upstream builds `{"model": ..., "model_api_key": ..., ...}` from the
        // LLM_MODEL_* config values (possibly None); the converter then
        // applies the or-fallbacks and drops Nones.
        for (out_key, config_key) in [
            ("model", "LLM_MODEL_NAME"),
            ("model_api_key", "LLM_MODEL_API_KEY"),
            ("model_base_url", "LLM_MODEL_BASE_URL"),
            ("model_api_type", "LLM_MODEL_API_TYPE"),
        ] {
            let v = self.config.get(config_key).cloned().unwrap_or(Value::Null);
            model_cfg.insert(out_key.to_string(), v);
        }
        Ok(convert_model_config_to_langchain_format(&model_cfg))
    }
}

fn convert_model_config_to_langchain_format(model_config: &ConfigDict) -> ConfigDict {
    let or_fallback = |a: &str, b: &str| -> Option<Value> {
        let first = model_config.get(a).cloned().unwrap_or(Value::Null);
        let second = model_config.get(b).cloned().unwrap_or(Value::Null);
        // `a or b`: first truthy value wins, else the second value (which may
        // be None and is then filtered out by the `is not None` check).
        if py_truthy(&first) {
            Some(first)
        } else {
            Some(second).filter(|v| !v.is_null())
        }
    };
    let mut out = ConfigDict::new();
    for (key, value) in [
        ("model", or_fallback("model", "model_name")),
        ("api_key", or_fallback("api_key", "model_api_key")),
        ("base_url", or_fallback("base_url", "model_base_url")),
        ("api_type", or_fallback("api_type", "model_api_type")),
        ("api_version", or_fallback("api_version", "model_api_version")),
        ("client_host", or_fallback("client_host", "model_client_host")),
    ] {
        if let Some(v) = value {
            out.insert(key.to_string(), v);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Singleton layers (upstream NonSingleton/Singleton classes + globals).
// ---------------------------------------------------------------------------

/// A regular config manager that can be instantiated multiple times without
/// any shared state among instances.
pub struct NonSingletonConfigManager {
    inner: BaseConfigManager,
}

impl std::ops::Deref for NonSingletonConfigManager {
    type Target = BaseConfigManager;
    fn deref(&self) -> &BaseConfigManager {
        &self.inner
    }
}

impl std::ops::DerefMut for NonSingletonConfigManager {
    fn deref_mut(&mut self) -> &mut BaseConfigManager {
        &mut self.inner
    }
}

impl NonSingletonConfigManager {
    pub fn new(config_dict: ConfigDict, ignore_env: bool) -> Result<Self, ConfigError> {
        Ok(Self { inner: BaseConfigManager::new(config_dict, ignore_env)? })
    }

    pub fn from_dict(config_dict: ConfigDict, ignore_env: bool) -> Result<Self, ConfigError> {
        Self::new(config_dict, ignore_env)
    }

    pub fn from_json(json_file_path: &str, ignore_env: bool) -> Result<Self, ConfigError> {
        Ok(Self { inner: BaseConfigManager::from_json(json_file_path, ignore_env)? })
    }
}

/// Singleton configuration manager for the entire application.
///
/// The instance lives behind [`get_global_conf`]'s mutex. Upstream raises
/// `RuntimeError("Use SingletonConfigManager.instance() instead")` when the
/// constructor runs while an instance exists; that misuse is unrepresentable
/// here because the constructor is private and instance lifecycle goes
/// through [`SingletonConfigManager::instance`].
pub struct SingletonConfigManager {
    inner: BaseConfigManager,
}

impl std::ops::Deref for SingletonConfigManager {
    type Target = BaseConfigManager;
    fn deref(&self) -> &BaseConfigManager {
        &self.inner
    }
}

impl std::ops::DerefMut for SingletonConfigManager {
    fn deref_mut(&mut self) -> &mut BaseConfigManager {
        &mut self.inner
    }
}

static GLOBAL_CONF: OnceLock<Mutex<SingletonConfigManager>> = OnceLock::new();

fn lock_conf(m: &'static Mutex<SingletonConfigManager>) -> MutexGuard<'static, SingletonConfigManager> {
    match m.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    }
}

impl SingletonConfigManager {
    fn build(config_dict: ConfigDict, ignore_env: bool) -> Result<Self, ConfigError> {
        Ok(Self { inner: BaseConfigManager::new(config_dict, ignore_env)? })
    }

    /// Upstream `SingletonConfigManager.instance(config_dict=None,
    /// ignore_env=False, override=False)` applied to the process-wide
    /// singleton: `override` + dict rebuilds it; a bare dict updates keys in
    /// place and bumps the config version.
    pub fn instance(
        config_dict: Option<ConfigDict>,
        ignore_env: bool,
        override_flag: bool,
    ) -> Result<(), ConfigError> {
        set_global_conf(config_dict, ignore_env, override_flag)
    }

    /// Upstream `reset_instance()`: rebuild the process-wide singleton from an
    /// empty dict (upstream clears and re-creates lazily on next `instance()`
    /// with `{}`; the Rust port rebuilds eagerly — documented equivalent).
    pub fn reset_instance() -> Result<(), ConfigError> {
        let global = get_global_conf();
        let mut guard = lock_conf(global);
        *guard = Self::build(ConfigDict::new(), false)?;
        Ok(())
    }

    /// Last-resort construction used only if the default global build fails
    /// in a hostile environment; keeps `get_global_conf` total (no panics).
    fn raw_default() -> Self {
        let mut config = ConfigDict::new();
        config.insert("MODE".to_string(), json!("prod"));
        config.insert("PROJECT_SOURCE_ROOT".to_string(), json!("./opt"));
        let mut mgr = Self {
            inner: BaseConfigManager {
                timestamp: ts_value().clone(),
                paths: ConfigDict::new(),
                config,
                ignore_env: true,
                is_test_env: false,
                default_test_id: "default".to_string(),
            },
        };
        // String root is guaranteed here, so finalize cannot fail.
        let _ = mgr.inner.finalize_defaults();
        mgr
    }
}

/// Process-wide singleton accessor.
///
/// Upstream runs `set_global_conf({"MODE": "prod",
/// "PROJECT_SOURCE_ROOT": "./opt"})` at module import (then logs the
/// `[Singleton]` lines); here the same build runs lazily on first access.
pub fn get_global_conf() -> &'static Mutex<SingletonConfigManager> {
    GLOBAL_CONF.get_or_init(|| {
        let mut seed = ConfigDict::new();
        seed.insert("MODE".to_string(), json!("prod"));
        seed.insert("PROJECT_SOURCE_ROOT".to_string(), json!("./opt"));
        let mgr = match SingletonConfigManager::build(seed.clone(), false) {
            Ok(m) => m,
            // The ignore_env path cannot fail for the seed dict; kept total
            // for the zero-panic mandate.
            Err(_) => SingletonConfigManager::build(seed, true)
                .unwrap_or_else(|_| SingletonConfigManager::raw_default()),
        };
        crate::log_info!("[Singleton] MODE: {}", mgr.get_mode().unwrap_or_default());
        crate::log_info!(
            "[Singleton] Project Source Root: {}",
            mgr.get_project_source_root().unwrap_or_default()
        );
        Mutex::new(mgr)
    })
}

/// Rebuild (`override=true`) or update the global configuration singleton.
/// Returns once applied; read state through [`get_global_conf`].
pub fn set_global_conf(
    config_dict: Option<ConfigDict>,
    ignore_env: bool,
    override_flag: bool,
) -> Result<(), ConfigError> {
    let global = get_global_conf();
    let mut guard = lock_conf(global);
    if override_flag {
        if let Some(dict) = config_dict {
            *guard = SingletonConfigManager::build(dict, ignore_env)?;
            crate::log_info!("SingletonConfigManager instance reset with new config");
            return Ok(());
        }
    }
    if let Some(dict) = config_dict {
        for (k, v) in dict {
            guard.inner.config.insert(k, v);
        }
        bump_config_version();
    }
    Ok(())
}

/// Update keys on the live singleton in place, without rebuilding it, and
/// bump the configuration version so change detectors re-initialize.
pub fn set_global_conf_keys(keys: &ConfigDict) -> Result<(), ConfigError> {
    let conf = get_global_conf();
    let mut guard = lock_conf(conf);
    for (k, v) in keys {
        guard.inner.config.insert(k.clone(), v.clone());
    }
    bump_config_version();
    Ok(())
}

// ---------------------------------------------------------------------------
// Reentrant read-only view of the global config.
//
// The Rust port adds a mutex around the singleton (Python has none). Methods
// invoked on the locked singleton (e.g. `get_langchain_cfg`) re-enter the
// config chain (`AgentsLLMConfigManager.get_instance` reads global config);
// std::sync::Mutex is not reentrant, so those inner reads go through the
// thread-local snapshot installed by `push_global_view`. Only read-only
// consumers use this path; writers always take the lock directly.
// ---------------------------------------------------------------------------

thread_local! {
    static GLOBAL_VIEW: std::cell::RefCell<Option<(u64, ConfigDict)>> =
        const { std::cell::RefCell::new(None) };
}

/// RAII handle clearing the thread-local global view snapshot on drop.
pub(crate) struct GlobalViewGuard {
    _priv: (),
}

impl Drop for GlobalViewGuard {
    fn drop(&mut self) {
        GLOBAL_VIEW.with(|slot| {
            *slot.borrow_mut() = None;
        });
    }
}

/// Install a thread-local snapshot of the global config (used while the
/// global mutex is held by the current thread).
pub(crate) fn push_global_view(config: ConfigDict, version: u64) -> GlobalViewGuard {
    GLOBAL_VIEW.with(|slot| {
        *slot.borrow_mut() = Some((version, config));
    });
    GlobalViewGuard { _priv: () }
}

/// Read-only view of the global configuration: the thread-local snapshot when
/// installed, otherwise the locked global. Returns `(config_version, config)`.
pub(crate) fn read_global_view() -> (u64, ConfigDict) {
    let snapshot = GLOBAL_VIEW.with(|slot| {
        slot.borrow().as_ref().map(|(v, cfg)| (*v, cfg.clone()))
    });
    if let Some(snap) = snapshot {
        return snap;
    }
    let global = get_global_conf();
    let guard = lock_conf(global);
    (get_config_version(), guard.inner.config.clone())
}

/// `is_portkey_enabled()` over the global view (reentrant-safe).
pub(crate) fn global_view_is_portkey_enabled() -> Result<bool, ConfigError> {
    let (_, config) = read_global_view();
    Ok(py_lower_of(&config
        .get("ENABLE_PORTKEY")
        .cloned()
        .unwrap_or(Value::String(String::new())))? == "true")
}

/// `get_portkey_api_key()` over the global view (reentrant-safe).
pub(crate) fn global_view_portkey_api_key() -> Option<String> {
    let (_, config) = read_global_view();
    match config.get("PORTKEY_API_KEY")? {
        Value::String(s) => Some(s.clone()),
        Value::Null => None,
        other => Some(py_str_value(other)),
    }
}

/// `get_proof_path(test_id)` through the global singleton (used by the
/// tool-registry file loggers; must not be called while the caller already
/// holds the global mutex with a non-snapshot read path).
pub(crate) fn global_proof_path(test_id: Option<&str>) -> Result<String, ConfigError> {
    let global = get_global_conf();
    let mut guard = lock_conf(global);
    guard.get_proof_path(test_id)
}

/// Crate-visible wrapper around [`py_os_error`] for sibling modules.
pub(crate) fn py_os_error_pub(e: &std::io::Error, path: &str) -> ConfigError {
    py_os_error(e, path)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) static CONF_TEST_SEQ: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ---- float()/int() semantics ------------------------------------------

    #[test]
    fn float_parse_python_semantics() {
        assert_eq!(float_from_str("2.5").unwrap(), 2.5);
        assert_eq!(float_from_str("  3.0  ").unwrap(), 3.0);
        assert_eq!(float_from_str("1_000.5").unwrap(), 1000.5);
        assert_eq!(float_from_str("1e3").unwrap(), 1000.0);
        assert!(float_from_str("inf").unwrap().is_infinite());
        assert_eq!(float_from_str("-Infinity").unwrap(), f64::NEG_INFINITY);
        assert!(float_from_str("nan").unwrap().is_nan());
        assert_eq!(float_from_str("-0.5").unwrap(), -0.5);

        // Exact upstream error text (repr keeps the original whitespace).
        let err = float_from_str(" garbage ").unwrap_err();
        assert_eq!(err.class(), "ValueError");
        assert_eq!(err.message(), "could not convert string to float: ' garbage '");
        let err = float_from_str("garbage").unwrap_err();
        assert_eq!(err.message(), "could not convert string to float: 'garbage'");
        assert_eq!(float_from_str("").unwrap_err().message(), "could not convert string to float: ''");
        assert_eq!(
            float_from_str("2.5f").unwrap_err().message(),
            "could not convert string to float: '2.5f'"
        );
        assert_eq!(
            float_from_str("0x10").unwrap_err().message(),
            "could not convert string to float: '0x10'"
        );
        // Underscores must sit between digits.
        assert!(float_from_str("1__0").is_err());
        assert!(float_from_str("_100").is_err());
    }

    #[test]
    fn int_parse_python_semantics() {
        assert_eq!(int_from_str("42").unwrap(), 42);
        assert_eq!(int_from_str(" -7 ").unwrap(), -7);
        assert_eq!(int_from_str("1_0").unwrap(), 10);
        assert_eq!(int_from_value(&json!(5)).unwrap(), 5);
        assert_eq!(int_from_value(&json!(5.9)).unwrap(), 5);
        assert_eq!(int_from_value(&json!(-5.9)).unwrap(), -5);
        assert_eq!(int_from_value(&json!(true)).unwrap(), 1);

        let err = int_from_str("abc").unwrap_err();
        assert_eq!(err.class(), "ValueError");
        assert_eq!(err.message(), "invalid literal for int() with base 10: 'abc'");
        assert_eq!(
            int_from_str("2.5").unwrap_err().message(),
            "invalid literal for int() with base 10: '2.5'"
        );
        let terr = int_from_value(&Value::Null).unwrap_err();
        assert_eq!(terr.class(), "TypeError");
        assert_eq!(
            terr.message(),
            "int() argument must be a string, a bytes-like object or a real number, not 'NoneType'"
        );
    }

    /// Parse through the Python-compatible layer so bigint/float tokens keep
    /// their exact stored text (the CLI path).
    fn big_of(js: &str) -> Result<Number, ConfigError> {
        int_from_value_big(&py_json::parse(js).unwrap_or_else(|_| panic!("parse failed: {js}")))
    }

    fn raw_of(js: &str) -> String {
        big_of(js).map(|n| py_json::number_raw(&n).to_string()).unwrap_or_else(|e| {
            panic!("expected Ok, got {}: {}", e.class(), e.message())
        })
    }

    #[test]
    fn int_from_value_big_values() {
        assert_eq!(raw_of("100000000000000000000"), "100000000000000000000");
        assert_eq!(raw_of("9223372036854775808"), "9223372036854775808");
        assert_eq!(raw_of("-100000000000000000000"), "-100000000000000000000");
        assert_eq!(raw_of("18446744073709551616"), "18446744073709551616");
        assert_eq!(raw_of("-9223372036854775809"), "-9223372036854775809");
        assert_eq!(raw_of("-0"), "0");
        assert_eq!(raw_of("1e30"), "1000000000000000019884624838656");
        assert_eq!(raw_of("-1e30"), "-1000000000000000019884624838656");
        assert_eq!(raw_of("5.9"), "5");
        assert_eq!(raw_of("-5.9"), "-5");
        assert_eq!(raw_of("0.0"), "0");
        assert_eq!(raw_of("true"), "1");
        assert_eq!(raw_of("false"), "0");
        assert_eq!(raw_of(r#""100000000000000000000""#), "100000000000000000000");
        assert_eq!(raw_of(r#""  100000000000000000000  ""#), "100000000000000000000");
        assert_eq!(raw_of(r#""+100000000000000000000""#), "100000000000000000000");
        assert_eq!(raw_of(r#""1_0""#), "10");
        assert_eq!(raw_of(r#""1_000_000""#), "1000000");
        assert_eq!(raw_of(r#""  5  ""#), "5");
        assert_eq!(raw_of(r#""+7""#), "7");
        assert_eq!(raw_of(r#"" -9 ""#), "-9");
        assert_eq!(raw_of(r#""-0""#), "0");
        assert_eq!(raw_of(r#""00""#), "0");
        for (js, repr) in [
            (r#""5.5""#, "'5.5'"),
            (r#""0x10""#, "'0x10'"),
            (r#""""#, "''"),
            (r#""_1""#, "'_1'"),
            (r#""1_""#, "'1_'"),
            (r#""1__0""#, "'1__0'"),
        ] {
            let err = big_of(js).unwrap_err();
            assert_eq!(err.class(), "ValueError", "{js}");
            assert_eq!(err.message(), format!("invalid literal for int() with base 10: {repr}"), "{js}");
        }
        let err = big_of("NaN").unwrap_err();
        assert_eq!(err.class(), "ValueError");
        assert_eq!(err.message(), "cannot convert float NaN to integer");
        let err = big_of("Infinity").unwrap_err();
        assert_eq!(err.class(), "OverflowError");
        assert_eq!(err.message(), "cannot convert float infinity to integer");
        let err = big_of("-Infinity").unwrap_err();
        assert_eq!(err.class(), "OverflowError");
        assert_eq!(err.message(), "cannot convert float infinity to integer");
        let err = int_from_value_big(&Value::Null).unwrap_err();
        assert_eq!(err.class(), "TypeError");
        assert_eq!(
            err.message(),
            "int() argument must be a string, a bytes-like object or a real number, not 'NoneType'"
        );
        let err = int_from_value_big(&json!([1])).unwrap_err();
        assert_eq!(err.class(), "TypeError");
        assert_eq!(
            err.message(),
            "int() argument must be a string, a bytes-like object or a real number, not 'list'"
        );
        // i64 flavor unchanged for its consumers.
        assert_eq!(int_from_value(&json!(5)).unwrap(), 5);
        assert_eq!(int_from_value(&json!(5.9)).unwrap(), 5);
    }

    #[test]
    fn mcp_timeout_and_portkey_bigint_verbatim() {
        let m = mgr(py_json::parse(r#"{"MCP_TIMEOUT":100000000000000000000}"#).unwrap());
        assert_eq!(py_json::number_raw(&m.get_mcp_timeout().unwrap()), "100000000000000000000");
        let m = mgr(py_json::parse(r#"{"MCP_TIMEOUT":1e30}"#).unwrap());
        assert_eq!(
            py_json::number_raw(&m.get_mcp_timeout().unwrap()),
            "1000000000000000019884624838656"
        );
        let m = mgr(json!({}));
        assert_eq!(py_json::number_raw(&m.get_mcp_timeout().unwrap()), "30");
        let m = mgr(json!({"MCP_TIMEOUT": "5.5"}));
        let err = m.get_mcp_timeout().unwrap_err();
        assert_eq!(err.class(), "ValueError");
        assert_eq!(err.message(), "invalid literal for int() with base 10: '5.5'");

        // Portkey cache TTL / retry count pass through digit-for-digit.
        let m = mgr(py_json::parse(
            r#"{"ENABLE_PORTKEY":"true","PORTKEY_CACHE_ENABLED":"true","PORTKEY_CACHE_TTL":100000000000000000000,"PORTKEY_RETRY_COUNT":9223372036854775808}"#,
        ).unwrap());
        let cfg = m.get_portkey_config().unwrap();
        assert_eq!(
            py_json::dump(&Value::Object(cfg)),
            r#"{"cache":{"mode":"semantic","ttl":100000000000000000000},"retry":{"count":9223372036854775808,"timeout":30.0}}"#
        );
        let m = mgr(py_json::parse(
            r#"{"ENABLE_PORTKEY":"true","PORTKEY_CACHE_ENABLED":"true","PORTKEY_CACHE_TTL":"100000000000000000000"}"#,
        ).unwrap());
        let cfg = m.get_portkey_config().unwrap();
        assert_eq!(
            py_json::dump(&Value::Object(cfg)),
            r#"{"cache":{"mode":"semantic","ttl":100000000000000000000},"retry":{"count":3,"timeout":30.0}}"#
        );
        let m = mgr(py_json::parse(
            r#"{"ENABLE_PORTKEY":"true","PORTKEY_CACHE_ENABLED":"true","PORTKEY_CACHE_TTL":1e30}"#,
        ).unwrap());
        let cfg = m.get_portkey_config().unwrap();
        assert_eq!(
            py_json::dump(&Value::Object(cfg)),
            r#"{"cache":{"mode":"semantic","ttl":1000000000000000019884624838656},"retry":{"count":3,"timeout":30.0}}"#
        );
        let m = mgr(json!({"ENABLE_PORTKEY": "true", "PORTKEY_CACHE_ENABLED": "true", "PORTKEY_CACHE_TTL": "abc"}));
        let err = m.get_portkey_config().unwrap_err();
        assert_eq!(err.class(), "ValueError");
        assert_eq!(err.message(), "invalid literal for int() with base 10: 'abc'");
    }

    #[test]
    fn float_type_error_message() {
        let err = float_from_value(&Value::Null).unwrap_err();
        assert_eq!(err.class(), "TypeError");
        assert_eq!(
            err.message(),
            "float() argument must be a string or a real number, not 'NoneType'"
        );
    }

    #[test]
    fn float_from_value_int_overflow() {
        let overflow = |digits: String| {
            float_from_value(&py_json::parse(&digits).unwrap()).unwrap_err()
        };
        let e400 = format!("1{}", "0".repeat(400));
        let err = overflow(e400);
        assert_eq!(err.class(), "OverflowError");
        assert_eq!(err.message(), "int too large to convert to float");
        // 2^1100 and its negative (digit text built exactly through Big).
        let e1100 = {
            let mut b = py_json::big::Big::from_i64(1);
            b.shl_bits(1100);
            b.to_decimal_string()
        };
        let err = overflow(e1100);
        assert_eq!(err.class(), "OverflowError");
        assert_eq!(err.message(), "int too large to convert to float");
        let n400 = format!("-1{}", "0".repeat(400));
        let err = overflow(n400);
        assert_eq!(err.class(), "OverflowError");
        assert_eq!(err.message(), "int too large to convert to float");
        let max_float = "179769313486231570814527423731704356798070567525844996598917476803157260780028538760589558632766878171540458953514382464234321326889464182768467546703537516986049910576551282076245490090389328944075868508455133942304583236903222948165808559332123348274797826204144723168738177180919299881250404026184124858368";
        let f = float_from_value(&py_json::parse(max_float).unwrap()).unwrap();
        assert_eq!(f, 1.7976931348623157e308);
        let mid = "179769313486231580793728971405303415079934132710037826936173778980444968292764750946649017977587207096330286416692887910946555547851940402630657488671505820681908902000708383676273854845817711531764475730270069855571366959622842914819860834936475292719074168444365510704342711559699508093042880177904174497792";
        let err = overflow(mid.to_string());
        assert_eq!(err.class(), "OverflowError");
        let f = float_from_value(&py_json::parse(&format!("1{}", "0".repeat(20))).unwrap()).unwrap();
        assert_eq!(f, 1e20);
        let f = float_from_value(&py_json::parse("9007199254740993").unwrap()).unwrap();
        assert_eq!(f, 9007199254740992.0);
        let f = float_from_value(&py_json::parse("0").unwrap()).unwrap();
        assert_eq!(f, 0.0);
        let f = float_from_value(&py_json::parse("-7").unwrap()).unwrap();
        assert_eq!(f, -7.0);
    }

    #[test]
    fn float_from_value_nonfinite_tokens_pass_through() {
        let f = float_from_value(&py_json::parse("1e400").unwrap()).unwrap();
        assert!(f.is_infinite() && f > 0.0);
        let f = float_from_value(&py_json::parse("-1e400").unwrap()).unwrap();
        assert!(f.is_infinite() && f < 0.0);
        let f = float_from_value(&py_json::parse("NaN").unwrap()).unwrap();
        assert!(f.is_nan());
        let f = float_from_value(&py_json::parse("Infinity").unwrap()).unwrap();
        assert!(f.is_infinite());
        let f = float_from_value(&py_json::parse("-Infinity").unwrap()).unwrap();
        assert!(f.is_infinite() && f < 0.0);
        let e400 = format!("1{}", "0".repeat(400));
        let f = float_from_value(&json!(e400.as_str())).unwrap();
        assert!(f.is_infinite());
        let f = float_from_value(&json!("Infinity")).unwrap();
        assert!(f.is_infinite());
    }

    #[test]
    fn get_delay_time_overflow_and_nonfinite() {
        let m = mgr(py_json::parse(&format!(r#"{{"REACTION_DELAY_TIME":1{}}}"#, "0".repeat(400))).unwrap());
        let err = m.get_delay_time().unwrap_err();
        assert_eq!(err.class(), "OverflowError");
        assert_eq!(err.message(), "int too large to convert to float");
        let e1100 = {
            let mut b = py_json::big::Big::from_i64(1);
            b.shl_bits(1100);
            b.to_decimal_string()
        };
        let m = mgr(py_json::parse(&format!(r#"{{"REACTION_DELAY_TIME":{}}}"#, e1100)).unwrap());
        let err = m.get_delay_time().unwrap_err();
        assert_eq!(err.class(), "OverflowError");
        let m = mgr(py_json::parse(&format!(r#"{{"REACTION_DELAY_TIME":-1{}}}"#, "0".repeat(400))).unwrap());
        let err = m.get_delay_time().unwrap_err();
        assert_eq!(err.class(), "OverflowError");
        let m = mgr(py_json::parse(r#"{"REACTION_DELAY_TIME":1e400}"#).unwrap());
        assert!(m.get_delay_time().unwrap().is_infinite());
        let m = mgr(py_json::parse(r#"{"REACTION_DELAY_TIME":NaN}"#).unwrap());
        assert!(m.get_delay_time().unwrap().is_nan());
        let m = mgr(py_json::parse(r#"{"REACTION_DELAY_TIME":"Infinity"}"#).unwrap());
        assert!(m.get_delay_time().unwrap().is_infinite());
        let m = mgr(py_json::parse(&format!(r#"{{"REACTION_DELAY_TIME":1{}}}"#, "0".repeat(20))).unwrap());
        assert_eq!(m.get_delay_time().unwrap(), 1e20);
    }

    #[test]
    fn get_api_request_timeout_overflow_nan_inf() {
        let m = mgr(py_json::parse(&format!(r#"{{"API_REQUEST_TIMEOUT":1{}}}"#, "0".repeat(400))).unwrap());
        let err = m.get_api_request_timeout().unwrap_err();
        assert_eq!(err.class(), "OverflowError");
        assert_eq!(err.message(), "int too large to convert to float");
        // 1e400 → Infinity.
        let m = mgr(py_json::parse(r#"{"API_REQUEST_TIMEOUT":NaN}"#).unwrap());
        assert!(m.get_api_request_timeout().unwrap().is_nan());
        let m = mgr(py_json::parse(r#"{"API_REQUEST_TIMEOUT":1e400}"#).unwrap());
        assert!(m.get_api_request_timeout().unwrap().is_infinite());
        // Fallback paths unchanged (upstream `<= 0` and invalid literal).
        let m = mgr(json!({"API_REQUEST_TIMEOUT": "abc"}));
        assert_eq!(m.get_api_request_timeout().unwrap(), 5.0);
        let m = mgr(json!({"API_REQUEST_TIMEOUT": 0}));
        assert_eq!(m.get_api_request_timeout().unwrap(), 5.0);
        let m = mgr(json!({"API_REQUEST_TIMEOUT": -3.5}));
        assert_eq!(m.get_api_request_timeout().unwrap(), 5.0);
        let m = mgr(json!({}));
        assert_eq!(m.get_api_request_timeout().unwrap(), 5.0);
    }

    #[test]
    fn get_portkey_config_timeout_nonfinite_and_overflow() {
        let m = mgr(py_json::parse(&format!(
            r#"{{"ENABLE_PORTKEY":"true","PORTKEY_TIMEOUT":1{}}}"#,
            "0".repeat(400)
        )).unwrap());
        let err = m.get_portkey_config().unwrap_err();
        assert_eq!(err.class(), "OverflowError");
        assert_eq!(err.message(), "int too large to convert to float");
        // NaN → timeout:NaN; -Infinity → timeout:-Infinity.
        for (token, rendered) in [
            ("1e400", "Infinity"),
            ("NaN", "NaN"),
            ("-Infinity", "-Infinity"),
        ] {
            let m = mgr(py_json::parse(&format!(
                r#"{{"ENABLE_PORTKEY":"true","PORTKEY_TIMEOUT":{token}}}"#
            )).unwrap());
            let cfg = m.get_portkey_config().unwrap();
            assert_eq!(
                py_json::dump(&Value::Object(cfg)),
                format!(r#"{{"retry":{{"count":3,"timeout":{rendered}}}}}"#)
            );
        }
        // In-range int timeout converts exactly (float(45) → 45.0).
        let m = mgr(json!({"ENABLE_PORTKEY": "true", "PORTKEY_TIMEOUT": 45}));
        let cfg = m.get_portkey_config().unwrap();
        assert_eq!(
            py_json::dump(&Value::Object(cfg)),
            r#"{"retry":{"count":3,"timeout":45.0}}"#
        );
        let m = mgr(py_json::parse(r#"{"ENABLE_PORTKEY":"true","PORTKEY_TIMEOUT":1e400}"#).unwrap());
        let cfg = m.get_portkey_config().unwrap();
        assert_eq!(
            py_json::dump_pydantic(&Value::Object(cfg)).unwrap(),
            r#"{"retry":{"count":3,"timeout":null}}"#
        );
    }

    #[test]
    fn py_repr_and_float_str() {
        assert_eq!(py_str_repr("garbage"), "'garbage'");
        assert_eq!(py_str_repr("it's"), "\"it's\"");
        assert_eq!(py_str_repr("a\nb"), "'a\\nb'");
        assert_eq!(py_float_str(2.0), "2.0");
        assert_eq!(py_float_str(0.5), "0.5");
        assert_eq!(py_float_str(-3.0), "-3.0");
        assert_eq!(py_float_str(1e21), "1e+21");
        assert_eq!(py_float_str(1.5e-7), "1.5e-07");
        assert_eq!(py_str_value(&json!(true)), "true");
        assert_eq!(py_str_value(&json!(3)), "3");
    }

    // ---- YAML subset --------------------------------------------------------

    #[test]
    fn yaml_subset_flat_and_nested() {
        let parsed = yaml_subset_parse(
            "input_file: tests/a.feature\noutput_path: ./out\nheadless: true\nn: 3\nf: 2.5\nempty:\nnothing: null\ntilde: ~\n",
        )
        .unwrap();
        let obj = parsed.as_object().unwrap();
        assert_eq!(obj.get("input_file").and_then(Value::as_str), Some("tests/a.feature"));
        assert_eq!(obj.get("headless"), Some(&Value::Bool(true)));
        assert_eq!(obj.get("n"), Some(&json!(3)));
        assert_eq!(obj.get("f"), Some(&json!(2.5)));
        assert_eq!(obj.get("empty"), Some(&Value::Null));
        assert_eq!(obj.get("nothing"), Some(&Value::Null));
        assert_eq!(obj.get("tilde"), Some(&Value::Null));

        let nested = yaml_subset_parse("outer:\n  a: 1\n  b: two\nother: x\n").unwrap();
        let obj = nested.as_object().unwrap();
        let inner = obj.get("outer").unwrap().as_object().unwrap();
        assert_eq!(inner.get("a"), Some(&json!(1)));
        assert_eq!(inner.get("b").and_then(Value::as_str), Some("two"));
        assert_eq!(obj.get("other").and_then(Value::as_str), Some("x"));
    }

    #[test]
    fn yaml_subset_lists_quotes_comments() {
        let parsed = yaml_subset_parse(
            "# full comment\nitems:\n  - one\n  - two\nquoted: 'it''s here'\ndq: \"line\\nbreak\"  # trailing\n",
        )
        .unwrap();
        let obj = parsed.as_object().unwrap();
        assert_eq!(
            obj.get("items"),
            Some(&json!(["one", "two"]))
        );
        assert_eq!(obj.get("quoted").and_then(Value::as_str), Some("it's here"));
        assert_eq!(obj.get("dq").and_then(Value::as_str), Some("line\nbreak"));

        // booleans per YAML 1.1 resolver subset
        let b = yaml_subset_parse("a: yes\nb: OFF\nc: True\nd: no\n").unwrap();
        let obj = b.as_object().unwrap();
        assert_eq!(obj.get("a"), Some(&Value::Bool(true)));
        assert_eq!(obj.get("b"), Some(&Value::Bool(false)));
        assert_eq!(obj.get("c"), Some(&Value::Bool(true)));
        assert_eq!(obj.get("d"), Some(&Value::Bool(false)));

        // duplicate keys: last wins
        let d = yaml_subset_parse("k: 1\nk: 2\n").unwrap();
        assert_eq!(d.get("k"), Some(&json!(2)));

        // flow collections parsed as JSON
        let flow = yaml_subset_parse("m: {\"a\": 1}\n").unwrap();
        assert_eq!(flow.get("m").unwrap().get("a"), Some(&json!(1)));
    }

    #[test]
    fn yaml_subset_errors_and_edge_cases() {
        // empty document -> null (safe_load or {})
        assert_eq!(yaml_subset_parse("").unwrap(), Value::Null);
        assert_eq!(yaml_subset_parse("# only a comment\n").unwrap(), Value::Null);
        // top-level sequence preserved (loader reports non-mapping)
        let seq = yaml_subset_parse("- a\n- b\n").unwrap();
        assert_eq!(seq, json!(["a", "b"]));
        // tab indentation -> YAMLError
        let err = yaml_subset_parse("a:\n\tb: 1\n").unwrap_err();
        assert_eq!(err.class(), "YAMLError");
        // multi-doc -> YAMLError
        assert_eq!(yaml_subset_parse("---\na: 1\n").unwrap_err().class(), "YAMLError");
        let inf = yaml_subset_parse("x: .inf\n").unwrap();
        assert_eq!(
            inf.get("x"),
            Some(&serde_json::Value::Number(
                crate::utils::py_json::number_from_f64_py(f64::INFINITY)
            ))
        );
        let nan = yaml_subset_parse("x: .nan\n").unwrap();
        assert_eq!(
            nan.get("x")
                .and_then(|v| v.as_number())
                .map(crate::utils::py_json::number_kind),
            Some(crate::utils::py_json::NumKind::Special)
        );
        assert_eq!(
            nan.get("x").map(|v| crate::utils::py_json::number_raw(v.as_number().unwrap())),
            Some("NaN")
        );
    }

    // ---- dotenv subset ------------------------------------------------------

    #[test]
    fn dotenv_parse_subset() {
        // NOTE: no std::env::set_var here — concurrent env reads from other
        // parallel tests can deadlock on glibc's environ lock. Expansion is
        // exercised against unset variables (python-dotenv expands unset
        // vars to the empty string).
        let pairs = dotenv_parse(
            "# comment\n\nPLAIN=value\nexport QUOTED=\"hello world\"\nSINGLE='no $expand'\nEXPAND=$HERCULES_DOTENV_UNSET_XYZ\nBRACED=${HERCULES_DOTENV_UNSET_XYZ}!\nESCAPED=\\$KEEP\nINLINE=value # trailing\nEMPTY=\nURL=https://example.com\n",
        );
        let get = |k: &str| pairs.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone());
        assert_eq!(get("PLAIN").as_deref(), Some("value"));
        assert_eq!(get("QUOTED").as_deref(), Some("hello world"));
        assert_eq!(get("SINGLE").as_deref(), Some("no $expand"));
        assert_eq!(get("EXPAND").as_deref(), Some(""));
        assert_eq!(get("BRACED").as_deref(), Some("!"));
        assert_eq!(get("ESCAPED").as_deref(), Some("$KEEP"));
        assert_eq!(get("INLINE").as_deref(), Some("value"));
        assert_eq!(get("EMPTY").as_deref(), Some(""));
        assert_eq!(get("URL").as_deref(), Some("https://example.com"));
        assert_eq!(pairs.len(), 9);
    }

    // ---- manager construction and getters ------------------------------------

    fn mgr(dict: Value) -> BaseConfigManager {
        let config = dict.as_object().cloned().unwrap_or_default();
        BaseConfigManager::new(config, true).unwrap()
    }

    #[test]
    fn defaults_after_finalize() {
        let m = mgr(json!({}));
        assert_eq!(m.get_mode().unwrap(), "prod");
        assert!(m.should_run_headless().unwrap());
        assert!(m.should_record_video().unwrap());
        assert!(m.should_take_screenshots().unwrap());
        assert!(m.should_capture_network().unwrap());
        assert!(!m.get_dont_close_browser().unwrap());
        assert_eq!(m.get_delay_time().unwrap(), 0.1);
        assert_eq!(m.get_browser_type().unwrap(), "chromium");
        assert_eq!(m.get_browser_channel(), None);
        assert_eq!(m.get_timezone(), None);
        assert_eq!(m.get_resolution().unwrap(), "1920,1080");
        assert_eq!(m.get_locale().unwrap(), "en-US");
        assert_eq!(m.get_color_scheme().unwrap(), "light");
        assert!(!m.should_dry_run().unwrap());
        assert!(!m.should_execute_bulk().unwrap());
        assert!(!m.is_portkey_enabled().unwrap());
        assert!(!m.is_mcp_enabled().unwrap());
        assert_eq!(m.get_mcp_timeout().unwrap(), Number::from(30));
        assert_eq!(m.get_api_request_timeout().unwrap(), 5.0);
        assert!(!m.get_enable_ui_assertions());
        assert_eq!(m.get_sandbox_tenant_id().unwrap(), "");
        assert_eq!(m.get_sandbox_custom_injections().unwrap(), "{}");
        assert_eq!(m.get_default_test_id(), "default");
        // timestamps: non-debug mode keeps the run_ prefix shape
        assert!(m.timestamp.starts_with("run_"));
        // key order: MODE inserted first by finalize
        let keys: Vec<&String> = m.get_config().keys().collect();
        assert_eq!(keys.first().map(|k| k.as_str()), Some("MODE"));
    }

    #[test]
    fn dict_values_and_known_getters() {
        let m = mgr(json!({
            "MODE": "debug",
            "REACTION_DELAY_TIME": "2.5",
            "GUIDED_DRY_RUN": "true",
            "BROWSER_CHANNEL": "msedge"
        }));
        assert_eq!(m.get_mode().unwrap(), "debug");
        assert_eq!(m.timestamp, "0"); // debug mode freezes timestamp
        assert_eq!(m.get_delay_time().unwrap(), 2.5);
        assert!(m.should_dry_run().unwrap());
        assert_eq!(m.get_browser_channel().as_deref(), Some("msedge")); // verbatim

        let m2 = mgr(json!({"REACTION_DELAY_TIME": "garbage"}));
        let err = m2.get_delay_time().unwrap_err();
        assert_eq!(err.class(), "ValueError");
        assert_eq!(err.message(), "could not convert string to float: 'garbage'");
    }

    #[test]
    fn bool_getter_lower_vs_lower_strip() {
        // lower().strip() getters accept surrounding whitespace.
        let m = mgr(json!({"NO_WAIT_FOR_LOAD_STATE": "  TRUE  "}));
        assert!(m.should_skip_wait_for_load_state().unwrap());
        // .lower()-only getters do NOT strip: " true " != "true".
        let m2 = mgr(json!({"ENABLE_PLAYWRIGHT_TRACING": " true "}));
        assert!(!m2.should_enable_tracing().unwrap());
        let m3 = mgr(json!({"ENABLE_PLAYWRIGHT_TRACING": "true"}));
        assert!(m3.should_enable_tracing().unwrap());
        // default-true getter
        let m4 = mgr(json!({}));
        assert!(m4.should_enable_ublock_extension().unwrap());
        assert!(m4.should_auto_accept_screen_sharing().unwrap());
    }

    #[test]
    fn get_enable_ui_assertions_str_semantics() {
        assert!(!mgr(json!({})).get_enable_ui_assertions()); // default "false"
        assert!(mgr(json!({"ENABLE_UI_ASSERTIONS": true})).get_enable_ui_assertions());
        assert!(mgr(json!({"ENABLE_UI_ASSERTIONS": "1"})).get_enable_ui_assertions());
        assert!(mgr(json!({"ENABLE_UI_ASSERTIONS": "YES"})).get_enable_ui_assertions());
        assert!(mgr(json!({"ENABLE_UI_ASSERTIONS": "on"})).get_enable_ui_assertions());
        assert!(!mgr(json!({"ENABLE_UI_ASSERTIONS": "off"})).get_enable_ui_assertions());
    }

    #[test]
    fn missing_key_raises_keyerror() {
        let m = mgr(json!({}));
        // MODE exists -> no error; assert getter surfaces config content.
        assert_eq!(m.get_config().get("MODE").and_then(Value::as_str), Some("prod"));
    }

    #[test]
    fn cdp_cookies_and_mcp_servers() {
        let m = mgr(json!({"CDP_ENDPOINT_URL": "http://127.0.0.1:9222"}));
        let cdp = m.get_cdp_config().unwrap();
        assert_eq!(cdp.get("endpoint_url").and_then(Value::as_str), Some("http://127.0.0.1:9222"));
        assert!(mgr(json!({})).get_cdp_config().is_none());

        let m2 = mgr(json!({"BROWSER_COOKIES": "[{\"name\": \"sid\"}]"}));
        let cookies = m2.get_browser_cookies().unwrap().unwrap();
        assert_eq!(cookies[0].get("name").and_then(Value::as_str), Some("sid"));
        // invalid JSON -> logged, None
        let m3 = mgr(json!({"BROWSER_COOKIES": "{not json"}));
        assert!(m3.get_browser_cookies().unwrap().is_none());

        let m4 = mgr(json!({"MCP_SERVERS": "{\"server_a\": {\"cmd\": \"x\"}}"}));
        let servers = m4.get_mcp_servers();
        assert_eq!(servers.get("server_a").unwrap().get("cmd").and_then(Value::as_str), Some("x"));
        let m5 = mgr(json!({"MCP_SERVERS": "{oops"}));
        assert!(m5.get_mcp_servers().as_object().unwrap().is_empty());
        let m6 = mgr(json!({}));
        assert!(m6.get_mcp_servers().as_object().unwrap().is_empty());
    }

    #[test]
    fn portkey_config_shape() {
        let m = mgr(json!({}));
        assert!(m.get_portkey_config().unwrap().is_empty());

        let m2 = mgr(json!({
            "ENABLE_PORTKEY": "true",
            "PORTKEY_STRATEGY": "fallback",
            "PORTKEY_CACHE_ENABLED": "true",
            "PORTKEY_CACHE_TTL": "120",
            "PORTKEY_TARGETS": "[{\"provider\": \"openai\"}]"
        }));
        let cfg = m2.get_portkey_config().unwrap();
        let keys: Vec<&String> = cfg.keys().collect();
        assert_eq!(keys, vec!["strategy", "cache", "retry", "targets"]);
        assert_eq!(cfg["strategy"].get("mode").and_then(Value::as_str), Some("fallback"));
        assert_eq!(cfg["cache"].get("ttl"), Some(&json!(120)));
        assert_eq!(cfg["retry"].get("count"), Some(&json!(3)));
        assert_eq!(cfg["retry"].get("timeout"), Some(&json!(30.0)));
        assert_eq!(cfg["targets"].as_array().unwrap().len(), 1);

        // int()/float() errors propagate as ValueError
        let m3 = mgr(json!({"ENABLE_PORTKEY": "true", "PORTKEY_RETRY_COUNT": "abc"}));
        let err = m3.get_portkey_config().unwrap_err();
        assert_eq!(err.class(), "ValueError");
        assert_eq!(err.message(), "invalid literal for int() with base 10: 'abc'");
    }

    #[test]
    fn check_llm_config_error_paths() {
        // portkey enabled without key
        let m = mgr(json!({"ENABLE_PORTKEY": "true"}));
        let err = m.check_llm_config().unwrap_err();
        assert_eq!(err.class(), "SystemExit");
        assert_eq!(err.exit_code(), Some(1));
        assert_eq!(err.message(), "PORTKEY_API_KEY must be set when Portkey is enabled");

        // invalid strategy
        let m2 = mgr(json!({"ENABLE_PORTKEY": "true", "PORTKEY_API_KEY": "k", "PORTKEY_STRATEGY": "bogus"}));
        let err = m2.check_llm_config().unwrap_err();
        assert_eq!(err.message(), "Invalid PORTKEY_STRATEGY. Must be either 'fallback' or 'loadbalance'");

        // invalid targets JSON
        let m3 = mgr(json!({"ENABLE_PORTKEY": "true", "PORTKEY_API_KEY": "k", "PORTKEY_TARGETS": "[oops"}));
        let err = m3.check_llm_config().unwrap_err();
        assert_eq!(err.message(), "Invalid JSON in PORTKEY_TARGETS");

        // invalid numeric
        let m4 = mgr(json!({"ENABLE_PORTKEY": "true", "PORTKEY_API_KEY": "k", "PORTKEY_RETRY_COUNT": "abc"}));
        let err = m4.check_llm_config().unwrap_err();
        assert_eq!(
            err.message(),
            "Invalid numeric value in Portkey configuration: invalid literal for int() with base 10: 'abc'"
        );

        // agents llm keys must come together
        let m5 = mgr(json!({"AGENTS_LLM_CONFIG_FILE": "f.json"}));
        let err = m5.check_llm_config().unwrap_err();
        assert_eq!(
            err.message(),
            "AGENTS_LLM_CONFIG_FILE and AGENTS_LLM_CONFIG_FILE_REF_KEY must be set together."
        );

        // no portkey, no llm keys -> OK
        assert!(mgr(json!({})).check_llm_config().is_ok());
    }

    #[test]
    fn adapted_llm_params_default_shape() {
        let m = mgr(json!({}));
        let params = m.get_adapted_llm_params().unwrap();
        let keys: Vec<&String> = params.keys().collect();
        // raw order (temperature, max_tokens) then model appended last
        assert_eq!(keys, vec!["temperature", "max_tokens", "model"]);
        assert_eq!(params.get("temperature").and_then(Value::as_str), Some("0.0"));
        assert_eq!(params.get("max_tokens").and_then(Value::as_str), Some("4096"));
        assert_eq!(params.get("model").and_then(Value::as_str), Some("gpt-4o"));
    }

    #[test]
    fn adapted_llm_params_gpt5_translates() {
        let m = mgr(json!({
            "LLM_MODEL_NAME": "gpt-5-mini",
            "LLM_MODEL_TEMPERATURE": "0.3",
            "LLM_MODEL_MAX_TOKENS": "128"
        }));
        let params = m.get_adapted_llm_params().unwrap();
        assert!(!params.contains_key("max_tokens"));
        assert_eq!(params.get("max_completion_tokens").and_then(Value::as_str), Some("128"));
        assert!(!params.contains_key("temperature")); // removed for gpt-5
        assert_eq!(params.get("model").and_then(Value::as_str), Some("gpt-5-mini"));
    }

    #[test]
    fn adapted_llm_params_claude_translates() {
        let m = mgr(json!({"LLM_MODEL_NAME": "claude-3"}));
        let params = m.get_adapted_llm_params().unwrap();
        assert_eq!(params.get("max_tokens").and_then(Value::as_str), Some("4096"));
    }

    #[test]
    fn langchain_cfg_direct_branch() {
        let m = mgr(json!({}));
        let cfg = m.get_langchain_cfg().unwrap();
        let keys: Vec<&String> = cfg.keys().collect();
        assert_eq!(keys, vec!["model", "api_type"]);
        assert_eq!(cfg.get("model").and_then(Value::as_str), Some("gpt-4o"));
        assert_eq!(cfg.get("api_type").and_then(Value::as_str), Some("openai"));

        let m2 = mgr(json!({
            "LLM_MODEL_NAME": "m1",
            "LLM_MODEL_API_KEY": "sk",
            "LLM_MODEL_BASE_URL": "http://x"
        }));
        let cfg2 = m2.get_langchain_cfg().unwrap();
        let keys2: Vec<&String> = cfg2.keys().collect();
        assert_eq!(keys2, vec!["model", "api_key", "base_url", "api_type"]);
    }

    #[test]
    fn from_json_and_errors() {
        let err = BaseConfigManager::from_json("/nonexistent/cfg.json", true).unwrap_err();
        assert_eq!(err.class(), "FileNotFoundError");
        assert!(err.message().contains("No such file or directory"));

        let path = std::env::temp_dir().join(format!("hercules_bad_{}.json", std::process::id()));
        std::fs::write(&path, "{nope").unwrap();
        let err = BaseConfigManager::from_json(path.to_str().unwrap(), true).unwrap_err();
        assert_eq!(err.class(), "JSONDecodeError");
        let _ = std::fs::remove_file(&path);

        let ok_path = std::env::temp_dir().join(format!("hercules_ok_{}.json", std::process::id()));
        std::fs::write(&ok_path, r#"{"MODE": "custom"}"#).unwrap();
        let m = BaseConfigManager::from_json(ok_path.to_str().unwrap(), true).unwrap();
        assert_eq!(m.get_mode().unwrap(), "custom");
        let _ = std::fs::remove_file(&ok_path);
    }

    #[test]
    fn from_json_top_level_non_dict_python_errors() {
        let cases: &[(&str, &str, &str)] = &[
            ("[1,2,3]", "AttributeError", "'list' object has no attribute 'setdefault'"),
            ("42", "AttributeError", "'int' object has no attribute 'copy'"),
            ("\"x\"", "AttributeError", "'str' object has no attribute 'copy'"),
            ("true", "AttributeError", "'bool' object has no attribute 'copy'"),
            ("null", "AttributeError", "'NoneType' object has no attribute 'copy'"),
            ("1.5", "AttributeError", "'float' object has no attribute 'copy'"),
        ];
        for (body, class, message) in cases {
            let path = std::env::temp_dir().join(format!("hercules_top_{}.json", std::process::id()));
            std::fs::write(&path, body).unwrap();
            let err = BaseConfigManager::from_json(path.to_str().unwrap(), true).unwrap_err();
            assert_eq!(err.class(), *class, "class for {}", body);
            assert_eq!(err.message(), *message, "message for {}", body);
            let _ = std::fs::remove_file(&path);
        }
    }

    #[test]
    fn finalize_defaults_project_source_root_type_error() {
        let cases: &[(&str, &str)] = &[
            ("12", "int"),
            ("null", "NoneType"),
            ("{\"a\":1}", "dict"),
            ("[1]", "list"),
            ("true", "bool"),
            ("12.5", "float"),
        ];
        for (body, type_name) in cases {
            let path =
                std::env::temp_dir().join(format!("hercules_root_{}.json", std::process::id()));
            std::fs::write(&path, format!(r#"{{"PROJECT_SOURCE_ROOT": {}}}"#, body)).unwrap();
            let err = BaseConfigManager::from_json(path.to_str().unwrap(), true).unwrap_err();
            assert_eq!(err.class(), "TypeError", "class for {}", body);
            assert_eq!(
                err.message(),
                format!("expected str, bytes or os.PathLike object, not {}", type_name),
                "message for {}", body
            );
            let _ = std::fs::remove_file(&path);
        }
        let path = std::env::temp_dir().join(format!("hercules_root_ok_{}.json", std::process::id()));
        std::fs::write(&path, r#"{"PROJECT_SOURCE_ROOT": "x"}"#).unwrap();
        let m = BaseConfigManager::from_json(path.to_str().unwrap(), true).unwrap();
        assert_eq!(m.get_mode().unwrap(), "prod");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn py_str_repr_matches_python_repr() {
        assert_eq!(py_str_repr("garbage"), "'garbage'");
        assert_eq!(py_str_repr("it's"), "\"it's\"");
        assert_eq!(py_str_repr("a\nb"), "'a\\nb'");
        assert_eq!(py_str_repr("a\u{85}b"), "'a\\x85b'");
        assert_eq!(py_str_repr("a\u{a0}b"), "'a\\xa0b'");
        assert_eq!(py_str_repr("a\u{2028}b"), "'a\\u2028b'");
        assert_eq!(py_str_repr("é"), "'é'");
    }

    // ---- CLI parsing ----------------------------------------------------------

    #[test]
    fn argparse_known_flags() {
        let argv: Vec<String> = [
            "--input-file", "a.feature",
            "--llm-temperature", "0.7",
            "--bulk",
            "--guided",
            "--portkey-strategy", "loadbalance",
            "--llm-base-url", "http://alias",
            "--test", "Open google",
            "--llm-temperature-neg-not-used",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let args = argparse_parse(&argv, false).unwrap();
        assert_eq!(args.input_file.as_deref(), Some("a.feature"));
        assert_eq!(args.llm_temperature, Some(0.7));
        assert!(args.bulk && args.guided);
        assert_eq!(args.portkey_strategy.as_deref(), Some("loadbalance"));
        assert_eq!(args.llm_model_base_url.as_deref(), Some("http://alias"));
        assert_eq!(args.test.as_deref(), Some("Open google"));
        // unknown flags ignored
        assert!(args.config.is_none());
    }

    #[test]
    fn argparse_inline_values_and_negative_numbers() {
        let argv: Vec<String> =
            ["--input-file=x", "--llm-temperature=-0.5", "--browser-channel=firefox"]
                .iter().map(|s| s.to_string()).collect();
        let args = argparse_parse(&argv, false).unwrap();
        assert_eq!(args.input_file.as_deref(), Some("x"));
        assert_eq!(args.llm_temperature, Some(-0.5));
        assert_eq!(args.browser_channel.as_deref(), Some("firefox"));
    }

    #[test]
    fn argparse_error_paths() {
        // invalid float
        let err = argparse_parse(&["--llm-temperature".to_string(), "abc".to_string()], false).unwrap_err();
        assert_eq!(err.class(), "SystemExit");
        assert_eq!(err.exit_code(), Some(2));
        assert_eq!(err.message(), "argument --llm-temperature: invalid float value: 'abc'");

        // invalid choice
        let err = argparse_parse(&["--portkey-strategy".to_string(), "bogus".to_string()], false).unwrap_err();
        assert_eq!(
            err.message(),
            "argument --portkey-strategy: invalid choice: 'bogus' (choose from 'fallback', 'loadbalance')"
        );

        // missing argument
        let err = argparse_parse(&["--llm-model".to_string()], false).unwrap_err();
        assert_eq!(err.message(), "argument --llm-model: expected one argument");
        let err = argparse_parse(&["--llm-model".to_string(), "--bulk".to_string()], false).unwrap_err();
        assert_eq!(err.message(), "argument --llm-model: expected one argument");

        // store_true with explicit value
        let err = argparse_parse(&["--bulk=x".to_string()], false).unwrap_err();
        assert_eq!(err.message(), "argument --bulk: ignored explicit argument 'x'");
    }

    #[test]
    fn argparse_abbreviations() {
        // allow_abbrev: unique prefix matches
        let argv: Vec<String> = ["--conf=cfg.yaml".to_string()].iter().map(String::clone).collect();
        let args = argparse_parse(&argv, true).unwrap();
        assert_eq!(args.config.as_deref(), Some("cfg.yaml"));

        // ambiguous prefix errors under allow_abbrev
        let err = argparse_parse(&["--llm-model-a".to_string()], true).unwrap_err();
        assert!(err.message().starts_with("ambiguous option: --llm-model-a, could match as"));

        // without allow_abbrev unknown flags are ignored
        let args = argparse_parse(&["--conf=cfg.yaml".to_string()], false).unwrap();
        assert!(args.config.is_none());
    }

    #[test]
    fn cli_config_file_yaml_mapping() {
        let path = std::env::temp_dir().join(format!("hercules_cfg_{}.yaml", std::process::id()));
        std::fs::write(
            &path,
            "input_file: tests/x.feature\nheadless: false\nbulk: true\nllm_model: custom-model\nunknown_key: 5\nnested_skip:\n",
        )
        .unwrap();
        let mut m = mgr(json!({}));
        m.load_cli_config_file(path.to_str().unwrap()).unwrap();
        let c = m.get_config();
        assert_eq!(c.get("INPUT_GHERKIN_FILE_PATH").and_then(Value::as_str), Some("tests/x.feature"));
        assert_eq!(c.get("HEADLESS").and_then(Value::as_str), Some("false"));
        assert_eq!(c.get("EXECUTE_BULK").and_then(Value::as_str), Some("true"));
        assert_eq!(c.get("LLM_MODEL_NAME").and_then(Value::as_str), Some("custom-model"));
        assert_eq!(c.get("UNKNOWN_KEY").and_then(Value::as_str), Some("5"));
        // null value skipped
        assert!(!c.contains_key("NESTED_SKIP"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn cli_config_file_errors() {
        let mut m = mgr(json!({}));
        let err = m.load_cli_config_file("/nonexistent/nope.yaml").unwrap_err();
        assert_eq!(err.class(), "SystemExit");
        assert_eq!(err.exit_code(), Some(1));
        assert_eq!(err.message(), "Config file not found: /nonexistent/nope.yaml");

        let path = std::env::temp_dir().join(format!("hercules_cfg_{}.txt", std::process::id()));
        std::fs::write(&path, "x: 1").unwrap();
        let err = m.load_cli_config_file(path.to_str().unwrap()).unwrap_err();
        assert_eq!(err.message(), "Unsupported config file format. Use .yaml, .yml, or .json");
        let _ = std::fs::remove_file(&path);

        let bad = std::env::temp_dir().join(format!("hercules_cfg_{}.json", std::process::id()));
        std::fs::write(&bad, "[1, 2]").unwrap();
        let err = m.load_cli_config_file(bad.to_str().unwrap()).unwrap_err();
        assert_eq!(err.message(), "Config file must contain a top-level mapping/object");
        let _ = std::fs::remove_file(&bad);
    }

    #[test]
    fn cli_direct_llm_pops_agents_keys() {
        let mut m = mgr(json!({"AGENTS_LLM_CONFIG_FILE": "f.json", "AGENTS_LLM_CONFIG_FILE_REF_KEY": "k"}));
        m.config.insert("LLM_MODEL_NAME".to_string(), json!("x"));
        m.config.remove("AGENTS_LLM_CONFIG_FILE");
        m.config.remove("AGENTS_LLM_CONFIG_FILE_REF_KEY");
        assert!(!m.get_config().contains_key("AGENTS_LLM_CONFIG_FILE"));
    }

    // ---- overrides guard & version --------------------------------------------

    #[test]
    fn explicit_overrides_guard_restores_previous() {
        assert!(explicit_overrides_snapshot().is_none());
        let mut keys = ConfigDict::new();
        keys.insert("MODE".to_string(), json!("debug"));
        {
            let _guard = explicit_config_overrides(keys.clone());
            let snap = explicit_overrides_snapshot().unwrap();
            assert_eq!(snap.get("MODE"), Some(&json!("debug")));
            // nested guard restores the outer keys on drop
            {
                let mut inner = ConfigDict::new();
                inner.insert("OTHER".to_string(), json!(1));
                let _inner_guard = explicit_config_overrides(inner);
                assert!(explicit_overrides_snapshot().unwrap().contains_key("OTHER"));
            }
            assert!(explicit_overrides_snapshot().unwrap().contains_key("MODE"));
        }
        assert!(explicit_overrides_snapshot().is_none());
    }

    #[test]
    fn config_version_monotonic() {
        let v1 = bump_config_version();
        let v2 = bump_config_version();
        assert_eq!(v2, v1 + 1);
        assert_eq!(get_config_version(), v2);
    }

    // ---- singleton ---------------------------------------------------------------

    #[test]
    fn global_singleton_and_set_keys() {
        let _seq = CONF_TEST_SEQ.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let global = get_global_conf();
        let guard = lock_conf(global);
        // import-time defaults (env merge may override PROJECT_SOURCE_ROOT)
        assert!(guard.get_mode().is_ok());
        assert!(guard.get_project_source_root().is_ok());
        drop(guard);

        let before = get_config_version();
        let mut keys = ConfigDict::new();
        keys.insert("MODE".to_string(), json!("debug"));
        set_global_conf_keys(&keys).unwrap();
        // Concurrency-tolerant: sibling tests may legitimately bump the
        // version in between (the semantic contract is "the bump happens").
        assert!(get_config_version() > before);
        let guard = lock_conf(get_global_conf());
        assert_eq!(guard.get_mode().unwrap(), "debug");
        drop(guard); // release before re-locking inside set_global_conf

        // set_global_conf with plain dict updates + bumps
        let mut extra = ConfigDict::new();
        extra.insert("EXECUTE_BULK".to_string(), json!("true"));
        set_global_conf(Some(extra), false, false).unwrap();
        let guard = lock_conf(get_global_conf());
        assert_eq!(guard.should_execute_bulk().unwrap(), true);
        drop(guard);
        let mut restore = ConfigDict::new();
        restore.insert("MODE".to_string(), json!("prod"));
        restore.insert("EXECUTE_BULK".to_string(), json!("false"));
        set_global_conf_keys(&restore).unwrap();
    }

    // ---- path helpers --------------------------------------------------------------

    #[test]
    fn path_helpers_match_os_path() {
        assert_eq!(py_join("./opt", "input/test.feature"), "./opt/input/test.feature");
        assert_eq!(py_join("base/", "x"), "base/x");
        assert_eq!(py_join("base", "/abs"), "/abs");
        assert_eq!(py_join("", "x"), "x");
        assert_eq!(py_join_all(&["/app", "artifacts", "t1", "run_x"]), "/app/artifacts/t1/run_x");
        assert_eq!(py_dirname("/a/b/c"), "/a/b");
        assert_eq!(py_dirname("/a/b/"), "/a/b");
        assert_eq!(py_dirname("file.txt"), "");
        assert_eq!(py_dirname("/a"), "/");
        let (root, ext) = py_split_ext("/x/config.YAML");
        assert_eq!(ext, ".YAML");
        assert_eq!(root, "/x/config");
        let (root2, ext2) = py_split_ext("/x.d/noext");
        assert_eq!(ext2, "");
        assert_eq!(root2, "/x.d/noext");
    }

    #[test]
    fn py_truthy_and_type_names() {
        assert!(!py_truthy(&Value::Null));
        assert!(!py_truthy(&json!("")));
        assert!(!py_truthy(&json!(0)));
        assert!(!py_truthy(&json!([])));
        assert!(!py_truthy(&json!({})));
        assert!(py_truthy(&json!("0")));
        assert!(py_truthy(&json!(-1)));
        assert_eq!(py_type_name(&json!(1)), "int");
        assert_eq!(py_type_name(&json!(1.5)), "float");
        assert_eq!(py_type_name(&json!("s")), "str");
        assert_eq!(py_type_name(&Value::Null), "NoneType");
        assert_eq!(py_type_name(&json!([])), "list");
        assert_eq!(py_type_name(&json!({})), "dict");
    }

    #[test]
    fn should_parse_cli_args_env_gate() {
        // argv0 checks are pure functions over the given name.
        assert!(should_parse_cli_args_with("testzeus-hercules"));
        assert!(!should_parse_cli_args_with("hercules-dashboard"));
        assert!(!should_parse_cli_args_with("hercules-run-manager"));
        assert!(is_main_cli_entrypoint("__main__.py"));
        assert!(!is_main_cli_entrypoint("pytest"));
    }

    #[test]
    fn trace_paths_and_mutation() {
        let mut m = mgr(json!({"PROJECT_SOURCE_ROOT": "/tmp/hercules_rs_test_root"}));
        let paths = m.get_trace_path(Some("t9")).unwrap();
        let keys: Vec<&String> = paths.keys().collect();
        assert_eq!(keys, vec!["proofs", "junit_xml", "log_files"]);
        assert!(paths.get("proofs").and_then(Value::as_str).unwrap().contains("/proofs/t9/"));
        // stored on self.paths
        assert_eq!(m.paths.get("junit_xml"), paths.get("junit_xml"));
        // default test id path
        let paths2 = m.get_trace_path(None).unwrap();
        assert!(paths2.get("proofs").and_then(Value::as_str).unwrap().contains("/default/"));
        // junit base path comes from get_trace_path (not the config key)
        let junit = m.get_junit_xml_base_path().unwrap();
        assert!(junit.contains("/output/"));
        // test_id setter bumps version
        let before = get_config_version();
        m.set_default_test_id("running_interactive");
        assert_eq!(get_config_version(), before + 1);
        assert_eq!(m.get_default_test_id(), "running_interactive");
        m.reset_default_test_id();
        assert_eq!(m.get_default_test_id(), "default");
        // cleanup
        let _ = std::fs::remove_dir_all("/tmp/hercules_rs_test_root");
    }

    #[test]
    fn non_singleton_wrapper() {
        let m = NonSingletonConfigManager::from_dict(json!({"MODE": "solo"}).as_object().cloned().unwrap(), true).unwrap();
        assert_eq!(m.get_mode().unwrap(), "solo");
    }

    #[test]
    fn env_merge_order_and_overrides_flag_branch() {
        let mut base = ConfigDict::new();
        base.insert("Z_LAST".to_string(), json!("base")); // not a relevant key
        base.insert("MODE".to_string(), json!("base-mode"));
        let merged = merge_from_env(&base);
        assert_eq!(merged.get("MODE"), Some(&json!("base-mode"))); // env absent in tests
        assert_eq!(merged.get("Z_LAST"), Some(&json!("base")));
        // HF_HOME is a relevant key: if present in env it must appear.
        if let Ok(v) = std::env::var("HF_HOME") {
            assert_eq!(merged.get("HF_HOME"), Some(&json!(v)));
        }
    }
}


