#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use serde_json::{Map, Value};

use crate::config::{float_from_str, get_global_conf, py_type_name, ConfigError};
use crate::orchestrator::scheduler::python_int_from_str_checked;
use crate::utils::model_utils::{python_repr, python_repr_str};
use crate::utils::py_json;

/// Upstream `DEFAULT_APPIUM_SERVER_PORT` (settings.py L55).
pub const DEFAULT_APPIUM_SERVER_PORT: i64 = 4723;
/// Upstream `DEFAULT_COMMAND_TIMEOUT_SECONDS` (settings.py L56).
pub const DEFAULT_COMMAND_TIMEOUT_SECONDS: f64 = 120.0;
/// Upstream `DEFAULT_SESSION_START_TIMEOUT_SECONDS` (settings.py L57).
pub const DEFAULT_SESSION_START_TIMEOUT_SECONDS: f64 = 180.0;

pub const MOBILE_ENV_KEYS: [&str; 15] = [
    "DEVICE_MANAGER",
    "DEVICE_OS",
    "APPIUM_SERVER_URL",
    "APPIUM_SERVER_PORT",
    "APPIUM_COMMAND_TIMEOUT_SECONDS",
    "APPIUM_SESSION_START_TIMEOUT_SECONDS",
    "DEVICE_NAME",
    "AUTOMATION_NAME",
    "APP_PATH",
    "APPIUM_APK_PATH",
    "APPIUM_DEVICE_UUID",
    "APPIUM_PLATFORM_VERSION",
    "APPIUM_CAPABILITIES",
    "PLATFORM_NAME",
    "ENABLE_UI_ASSERTIONS",
];

/// Deduplicated warning registry storing formatted warning messages.
fn warned_messages() -> &'static Mutex<Vec<String>> {
    static CELL: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(Vec::new()))
}

static CAPTURING: AtomicBool = AtomicBool::new(false);

fn captured_messages() -> &'static Mutex<Vec<String>> {
    static CELL: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(Vec::new()))
}

fn emit_warning(message: String) {
    if CAPTURING.load(Ordering::Relaxed) {
        captured_messages()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(message);
    }
}

pub fn begin_warning_capture() {
    captured_messages()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clear();
    CAPTURING.store(true, Ordering::Relaxed);
}

/// Close the warning capture window and return captured log messages in emission order.
pub fn end_warning_capture() -> Vec<String> {
    CAPTURING.store(false, Ordering::Relaxed);
    std::mem::take(
        &mut captured_messages()
            .lock()
            .unwrap_or_else(|p| p.into_inner()),
    )
}

#[doc(hidden)]
pub fn warn_state_snapshot() -> Vec<String> {
    warned_messages()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

/// Reset process-local warning state for test isolation.
#[doc(hidden)]
pub fn reset_warn_state() {
    warned_messages()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clear();
}

/// Upstream `_warn_once(message, *args)` (settings.py L62-68): the registry
/// key is the ALREADY-FORMATTED message (call sites render `%r`/`%d`/`%s`
/// Python-style before calling); a repeated key is a silent no-op.
fn warn_once(key: String) {
    {
        let mut set = warned_messages().lock().unwrap_or_else(|p| p.into_inner());
        if set.contains(&key) {
            return;
        }
        set.push(key.clone());
    }
    emit_warning(key);
}

/// Read an environment variable using Python `os.environ.get(key)` surrogateescape decoding.
fn env_get(key: &str) -> Option<String> {
    use std::os::unix::ffi::OsStringExt;
    for (k, v) in std::env::vars_os() {
        if py_json::surrogateescape_decode(&k.into_vec()).as_str() == key {
            return Some(py_json::surrogateescape_decode(&v.into_vec()));
        }
    }
    None
}

/// Upstream `_raw_setting(key)` (settings.py L71-80): config first, then the
/// environment. The env fallback fires when the config value is missing/null
/// or a blank string (blank after Python `strip()`); non-string non-null
/// values (int/float/bool/dict set programmatically) do NOT trigger it.
fn raw_setting(key: &str) -> Option<Value> {
    let conf = get_global_conf();
    let guard = conf.lock().unwrap_or_else(|p| p.into_inner());
    let current = guard.get_config().get(key).cloned();
    drop(guard);
    let fallback = match &current {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => super::py_strip(s).is_empty(),
        _ => false,
    };
    if fallback {
        env_get(key).map(Value::String)
    } else {
        current
    }
}

/// Format a value using Python `str(value)` semantics (`True`/`False` for bools,
/// Python repr for numbers/containers, and raw strings).
fn py_str_setting(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => py_json::py_repr_number(n),
        other => python_repr(other),
    }
}

/// Upstream `_setting(key)` (settings.py L83-91): the stripped value for
/// `key` ("" when unset). Both config and env are read on every call.
fn setting(key: &str) -> String {
    match raw_setting(key) {
        None => String::new(),
        Some(v) => super::py_strip(&py_str_setting(&v)).to_string(),
    }
}

/// Upstream `get_device_manager()` (settings.py L94-96): `_setting(...).lower()
/// or "playwright"`.
pub fn get_device_manager() -> String {
    let lowered = setting("DEVICE_MANAGER").to_lowercase();
    if lowered.is_empty() {
        "playwright".to_string()
    } else {
        lowered
    }
}

/// Upstream `_device_os_is_valid` (settings.py L99-100).
fn device_os_is_valid(value: &str) -> bool {
    value == "android" || value.starts_with("ios")
}

/// Upstream `get_device_os()` (settings.py L103-114): `ios*` prefixes keep
/// selecting iOS; an unknown value still resolves to `"android"` (never
/// raises) after the warn-once log.
pub fn get_device_os() -> String {
    let raw = setting("DEVICE_OS");
    let value = if raw.is_empty() {
        "android".to_string()
    } else {
        raw.to_lowercase()
    };
    if !device_os_is_valid(&value) {
        warn_once(format!(
            "Invalid DEVICE_OS {}; expected 'android' or 'ios'. Falling back to android.",
            python_repr_str(&value)
        ));
    }
    if value.starts_with("ios") {
        "ios".to_string()
    } else {
        "android".to_string()
    }
}

/// Upstream `get_appium_server_port()` (settings.py L117-129): default 4723;
/// `int(raw)` (PEP-515 + Unicode Nd via [`python_int_from_str_checked`]);
/// out-of-range or invalid → warn-once + default. Bigints never overflow the
/// range check.
pub fn get_appium_server_port() -> i64 {
    let raw = setting("APPIUM_SERVER_PORT");
    if raw.is_empty() {
        return DEFAULT_APPIUM_SERVER_PORT;
    }
    let parsed = python_int_from_str_checked(&raw).ok();
    let port = parsed.as_ref().and_then(|b| b.to_i64());
    let in_range = matches!(port, Some(p) if (1..=65535).contains(&p));
    if !in_range {
        warn_once(format!(
            "Invalid APPIUM_SERVER_PORT {} (must be an integer 1-65535); falling back to {}",
            python_repr_str(&raw),
            DEFAULT_APPIUM_SERVER_PORT
        ));
        return DEFAULT_APPIUM_SERVER_PORT;
    }
    // in_range implies Some; the fallback keeps the getter total.
    port.unwrap_or(DEFAULT_APPIUM_SERVER_PORT)
}

/// Upstream `get_appium_server_url()` (settings.py L132-146): returns
/// `http://127.0.0.1:<port>` using the validated port getter.
pub fn get_appium_server_url() -> String {
    let url = setting("APPIUM_SERVER_URL");
    if url.is_empty() {
        return format!("http://127.0.0.1:{}", get_appium_server_port());
    }
    if !url.contains("://") {
        warn_once(format!(
            "APPIUM_SERVER_URL {} has no scheme; using http://{}",
            python_repr_str(&url),
            url
        ));
        return format!("http://{url}");
    }
    url
}

/// CPython `float(raw)` transform (PyUnicode transformdecimalandspacetoascii
/// 123.0, `"1e٣"` → 1000.0) and Unicode White_Space → ASCII space; the bidi
/// separators U+001C..U+001F are NOT transformed (`float("\x1c30")` raises).
fn transform_decimal_and_space(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if let Some(d) = crate::orchestrator::scheduler::python_digit_value(c) {
                return char::from(b'0' + d as u8);
            }
            if c.is_whitespace() {
                return ' ';
            }
            c
        })
        .collect()
}

/// Python `float(raw)` over the `_setting` string: the Nd/space transform
/// feeds the shared grammar; on failure the error text quotes the ORIGINAL
/// raw (CPython renders the untouched string in the ValueError message).
fn py_float_setting(raw: &str) -> Result<f64, ConfigError> {
    let transformed = transform_decimal_and_space(raw);
    match float_from_str(&transformed) {
        Ok(f) => Ok(f),
        // Re-run strict validation on the original input if normalized float parsing fails.
        Err(_) => float_from_str(raw),
    }
}

/// Upstream `_positive_float_setting(key, default)` (settings.py L148-160):
/// empty → default; `float()` failure → 0.0; non-positive or ±inf (and NaN —
/// `NaN > 0` is False) → warn-once + default.
fn positive_float_setting(key: &str, default: f64) -> f64 {
    let raw = setting(key);
    if raw.is_empty() {
        return default;
    }
    let value = py_float_setting(&raw).unwrap_or(0.0);
    if !(value > 0.0) || value == f64::INFINITY {
        warn_once(format!(
            "Invalid {} {} (must be a positive number of seconds); using {}",
            key,
            python_repr_str(&raw),
            crate::config::py_float_str(default)
        ));
        return default;
    }
    value
}

/// Upstream `get_command_timeout_seconds()` (settings.py L162-165).
pub fn get_command_timeout_seconds() -> f64 {
    positive_float_setting("APPIUM_COMMAND_TIMEOUT_SECONDS", DEFAULT_COMMAND_TIMEOUT_SECONDS)
}

/// Upstream `get_session_start_timeout_seconds()` (settings.py L167-170).
pub fn get_session_start_timeout_seconds() -> f64 {
    positive_float_setting(
        "APPIUM_SESSION_START_TIMEOUT_SECONDS",
        DEFAULT_SESSION_START_TIMEOUT_SECONDS,
    )
}

/// Upstream `validate_mobile_settings()` (settings.py L172-186): the
/// human-readable problems, DEVICE_OS first then APPIUM_SERVER_PORT; SILENT
/// (no warn-once emission on this path).
pub fn validate_mobile_settings() -> Vec<String> {
    let mut problems: Vec<String> = Vec::new();
    let raw_os = setting("DEVICE_OS");
    let device_os = if raw_os.is_empty() {
        "android".to_string()
    } else {
        raw_os.to_lowercase()
    };
    if !device_os_is_valid(&device_os) {
        problems.push(format!(
            "DEVICE_OS={} is not valid; use 'android' or 'ios'",
            python_repr_str(&device_os)
        ));
    }
    let raw_port = setting("APPIUM_SERVER_PORT");
    if !raw_port.is_empty() {
        let port_ok = match python_int_from_str_checked(&raw_port) {
            Ok(big) => matches!(big.to_i64(), Some(p) if (1..=65535).contains(&p)),
            Err(_) => false,
        };
        if !port_ok {
            problems.push(format!(
                "APPIUM_SERVER_PORT={} is not valid; use an integer from 1 to 65535",
                python_repr_str(&raw_port)
            ));
        }
    }
    problems
}

/// Upstream `get_platform_name()` (settings.py L189-196): `"iOS"` when
/// [`get_device_os`] is ios (may fire the DEVICE_OS warn through the getter).
pub fn get_platform_name() -> String {
    if get_device_os() == "ios" {
        "iOS".to_string()
    } else {
        "Android".to_string()
    }
}

/// Upstream `warn_if_platform_name_set()` (settings.py L199-204): a PLAIN
/// warning (fires on EVERY call, not warn-once) when the deprecated
/// `PLATFORM_NAME` setting is present.
pub fn warn_if_platform_name_set() {
    let value = setting("PLATFORM_NAME");
    if !value.is_empty() {
        emit_warning(format!(
            "PLATFORM_NAME={} is deprecated and ignored; the platform is taken from DEVICE_OS ({}).",
            python_repr_str(&value),
            get_device_os()
        ));
    }
}

/// Upstream `reconcile_platform_name(capabilities)` (settings.py L206-219):
/// force `platformName` (then `appium:platformName`) to the DEVICE_OS-derived
/// value when it disagrees case-insensitively; an agreeing value is left
/// verbatim. Replacement keeps the key's position (`{**caps, key: expected}`);
/// the conflict warning is plain (fires on every call).
pub fn reconcile_platform_name(caps: &Map<String, Value>) -> Map<String, Value> {
    let expected = get_platform_name();
    let mut caps = caps.clone();
    for key in ["platformName", "appium:platformName"] {
        if let Some(v) = caps.get(key) {
            let rendered = py_str_setting(v);
            let agrees = super::py_strip(&rendered).to_lowercase() == expected.to_lowercase();
            if !agrees {
                emit_warning(format!(
                    "APPIUM_CAPABILITIES {}={} conflicts with DEVICE_OS ({}); keeping platformName={}",
                    key,
                    python_repr(v),
                    get_device_os(),
                    expected
                ));
                caps.insert(key.to_string(), Value::String(expected.clone()));
            }
        }
    }
    caps
}

/// Upstream `get_device_name()` (settings.py L222-228).
pub fn get_device_name() -> String {
    let value = setting("DEVICE_NAME");
    if !value.is_empty() {
        return value;
    }
    if get_device_os() == "ios" {
        "iPhone Simulator".to_string()
    } else {
        "emulator-5554".to_string()
    }
}

/// Upstream `get_automation_name()` (settings.py L230-235).
pub fn get_automation_name() -> String {
    let value = setting("AUTOMATION_NAME");
    if !value.is_empty() {
        return value;
    }
    if get_device_os() == "ios" {
        "XCUITest".to_string()
    } else {
        "UiAutomator2".to_string()
    }
}

/// Upstream `get_app_path()` (settings.py L238-240) — `_setting(...) or None`.
pub fn get_app_path() -> Option<String> {
    optional_setting("APP_PATH")
}

/// Upstream `get_apk_path()` (settings.py L243-245).
pub fn get_apk_path() -> Option<String> {
    optional_setting("APPIUM_APK_PATH")
}

/// Upstream `get_device_uuid()` (settings.py L248-250).
pub fn get_device_uuid() -> Option<String> {
    optional_setting("APPIUM_DEVICE_UUID")
}

/// Upstream `get_platform_version()` (settings.py L253-255).
pub fn get_platform_version() -> Option<String> {
    optional_setting("APPIUM_PLATFORM_VERSION")
}

fn optional_setting(key: &str) -> Option<String> {
    let value = setting(key);
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

/// Upstream `get_appium_capabilities()` (settings.py L258-284): returns a config
/// dict copy, or parses string capabilities via JSON and [`ast_literal_eval_subset`],
/// logging errors and degrading malformed payloads to `{}`.
fn json_loads_env_py(text: &str) -> Result<Value, ConfigError> {
    py_json::parse_argv_text(text).map_err(|e| {
        ConfigError::new(
            "JSONDecodeError",
            py_json::decode_error_text(&e, text),
        )
    })
}

pub fn get_appium_capabilities() -> Map<String, Value> {
    let raw = raw_setting("APPIUM_CAPABILITIES");
    if let Some(Value::Object(m)) = &raw {
        return m.clone();
    }
    let raw = match raw {
        None => String::new(),
        Some(v) => super::py_strip(&py_str_setting(&v)).to_string(),
    };
    if raw.is_empty() {
        return Map::new();
    }
    match json_loads_env_py(&raw) {
        Ok(Value::Object(m)) => m,
        Ok(other) => {
            emit_warning(format!(
                "APPIUM_CAPABILITIES must be a JSON object; got {}. Ignoring.",
                py_type_name(&other)
            ));
            Map::new()
        }
        Err(json_error) => match ast_literal_eval_subset(&raw) {
            Ok(LiteralParsed { value: Value::Object(m), .. }) => m,
            Ok(parsed) => {
                // The ROOT type name comes from the literal grammar: `(...)`
                // is a tuple, `[...]` a list, `{1, 2}` a set, `b'x'` bytes
                emit_warning(format!(
                    "APPIUM_CAPABILITIES must be a JSON object; got {}. Ignoring.",
                    parsed.py_type
                ));
                Map::new()
            }
            Err(()) => {
                emit_warning(format!(
                    "Failed to parse APPIUM_CAPABILITIES as a JSON object or mapping literal: {}",
                    json_error.message()
                ));
                Map::new()
            }
        },
    }
}

/// Upstream `ui_assertions_enabled()` (settings.py L288-294): reads
/// `get_global_conf().get_enable_ui_assertions()`.
pub fn ui_assertions_enabled() -> bool {
    let conf = get_global_conf();
    let guard = conf.lock().unwrap_or_else(|p| p.into_inner());
    guard.get_enable_ui_assertions()
}


/// Storage sentinel for a Python `set`/`bytes` node the subset accepted but
/// `json.dumps` refuses. Collision-free under the py_json string-storage
/// conventions: a raw NUL (MARK) is only ever followed by `u`+hex (lone
/// surrogate marker) or a second NUL (real U+0000) — never by `p`.
const PY_UNSERIALIZABLE_PREFIX: &str = "\u{0}py:";

fn py_unserializable_marker(kind: &str) -> String {
    format!("{PY_UNSERIALIZABLE_PREFIX}{kind}")
}

/// The Python type name a sentinel value stands for (`set` / `bytes`).
fn py_unserializable_kind(s: &str) -> Option<&'static str> {
    match s.strip_prefix(PY_UNSERIALIZABLE_PREFIX) {
        Some("set") => Some("set"),
        Some("bytes") => Some("bytes"),
        _ => None,
    }
}

/// Validate a parsed literal value before JSON serialization, surfacing a
/// domain error on `set` or `bytes` nodes.
pub fn json_dump_type_error(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => py_unserializable_kind(s)
            .map(|kind| format!("Object of type {kind} is not JSON serializable")),
        Value::Array(items) => items.iter().find_map(json_dump_type_error),
        Value::Object(map) => map.values().find_map(json_dump_type_error),
        _ => None,
    }
}

/// One ASCII base digit for a based literal (`a`-`f` count for hex).
fn base_digit(c: char, base: u32) -> bool {
    c.to_digit(base).is_some()
        || crate::orchestrator::scheduler::python_digit_value(c)
            .map(|d| d < base)
            .unwrap_or(false)
}

fn push_lone_surrogate_marker(out: &mut String, cp: u32) {
    out.push(py_json::MARK);
    out.push('u');
    out.push_str(&format!("{:04x}", cp));
}

const MAX_LITERAL_DEPTH: usize = 200;

/// How a parsed string literal was spelled (drives raw mode and bytes
/// semantics).
#[derive(Clone, Copy, PartialEq)]
enum LiteralKind {
    Str { raw: bool },
    Bytes { raw: bool },
}

impl LiteralKind {
    /// Concatenation only cares about the str/bytes split (`cannot mix bytes
    /// and nonbytes literals`); the raw spelling does not.
    fn is_bytes(self) -> bool {
        matches!(self, LiteralKind::Bytes { .. })
    }
}

struct LiteralParsed {
    value: Value,
    py_type: &'static str,
}

struct LiteralParser {
    chars: Vec<char>,
    pos: usize,
    depth: usize,
}

impl LiteralParser {
    /// Advance past CPython tokenizer whitespace (` `, `\t`, `\x0c`, normalized newlines).
    fn skip_ws(&mut self) {
        while matches!(self.chars.get(self.pos), Some(' ' | '\t' | '\u{c}' | '\n')) {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn peek_at(&self, off: usize) -> Option<char> {
        self.chars.get(self.pos + off).copied()
    }

    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(c) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_word(&mut self, word: &str) -> bool {
        let end = self.pos + word.chars().count();
        if end <= self.chars.len() {
            let text: String = self.chars[self.pos..end].iter().collect();
            if text == word {
                self.pos = end;
                return true;
            }
        }
        false
    }

    /// Degrade deeply nested capability literals (`depth > 200`) to `{}`.
    fn enter(&mut self) -> Result<(), ()> {
        self.depth += 1;
        if self.depth > MAX_LITERAL_DEPTH {
            self.depth -= 1;
            return Err(());
        }
        Ok(())
    }

    fn parse_value(&mut self) -> Result<Value, ()> {
        self.skip_ws();
        match self.peek() {
            Some('{') => self.parse_dict_or_set(),
            Some('[') => {
                self.pos += 1;
                self.parse_list()
            }
            Some('(') => {
                self.pos += 1;
                self.parse_paren()
            }
            Some(_) if self.string_kind_at().is_some() => self.parse_concat(),
            Some('T') if self.expect_word("True") => Ok(Value::Bool(true)),
            Some('F') if self.expect_word("False") => Ok(Value::Bool(false)),
            Some('N') if self.expect_word("None") => Ok(Value::Null),
            Some(c)
                if crate::orchestrator::scheduler::python_digit_value(c).is_some()
                    || c == '+'
                    || c == '-'
                    || c == '.' =>
            {
                self.parse_number()
            }
            _ => Err(()),
        }
    }

    /// `[...]` → JSON array.
    fn parse_list(&mut self) -> Result<Value, ()> {
        self.enter()?;
        let r = self.parse_seq(']');
        self.depth -= 1;
        r
    }

    /// Parse a parenthesized expression as a tuple (>= 2 items or trailing comma) or grouped value.
    fn parse_paren(&mut self) -> Result<Value, ()> {
        self.enter()?;
        let r = self.parse_paren_body();
        self.depth -= 1;
        r
    }

    fn parse_paren_body(&mut self) -> Result<Value, ()> {
        self.skip_ws();
        if self.eat(')') {
            return Ok(Value::Array(Vec::new())); // ()
        }
        let first = self.parse_value()?;
        self.skip_ws();
        if self.eat(',') {
            let mut items = vec![first];
            loop {
                self.skip_ws();
                if self.eat(')') {
                    break; // trailing comma `(2,)`
                }
                items.push(self.parse_value()?);
                self.skip_ws();
                if self.eat(',') {
                    continue;
                }
                if self.eat(')') {
                    break;
                }
                return Err(());
            }
            Ok(Value::Array(items))
        } else if self.eat(')') {
            Ok(first) // grouping `((1)) == 1`
        } else {
            Err(())
        }
    }

    /// `[...]` body: comma-separated values, trailing comma allowed (Python
    /// literal grammar).
    fn parse_seq(&mut self, close: char) -> Result<Value, ()> {
        let mut items = Vec::new();
        loop {
            self.skip_ws();
            if self.eat(close) {
                return Ok(Value::Array(items));
            }
            items.push(self.parse_value()?);
            self.skip_ws();
            if self.eat(',') {
                continue; // trailing comma allowed
            }
            if self.eat(close) {
                return Ok(Value::Array(items));
            }
            return Err(());
        }
    }

    fn parse_dict_or_set(&mut self) -> Result<Value, ()> {
        self.enter()?;
        let r = self.parse_dict_or_set_body();
        self.depth -= 1;
        r
    }

    fn parse_dict_or_set_body(&mut self) -> Result<Value, ()> {
        self.pos += 1; // '{'
        self.skip_ws();
        if self.eat('}') {
            return Ok(Value::Object(Map::new()));
        }
        let first = self.parse_hashable_element()?;
        self.skip_ws();
        if self.eat(':') {
            let key = self.json_key(&first)?;
            self.parse_dict_rest(key)
        } else {
            self.parse_set_rest(first)
        }
    }

    /// One set element / dict key candidate: containers other than tuple
    /// groups are refused before parsing (their origin bracket is still
    /// visible).
    fn parse_hashable_element(&mut self) -> Result<Value, ()> {
        self.skip_ws();
        match self.peek() {
            Some('[') | Some('{') => Err(()),
            _ => self.parse_value(),
        }
    }

    /// json.dumps key mapping: strings verbatim, bools → "true"/"false",
    /// None → "null", numbers → the dumped token text. Container keys are
    /// rejected (see [`Self::parse_hashable_element`]).
    fn json_key(&self, v: &Value) -> Result<String, ()> {
        match v {
            Value::String(s) if py_unserializable_kind(s).is_none() => Ok(s.clone()),
            Value::Bool(true) => Ok("true".to_string()),
            Value::Bool(false) => Ok("false".to_string()),
            Value::Null => Ok("null".to_string()),
            Value::Number(n) => Ok(n.as_str().to_string()),
            _ => Err(()),
        }
    }

    fn parse_dict_rest(&mut self, first_key: String) -> Result<Value, ()> {
        let mut map = Map::new();
        map.insert(first_key, self.parse_value()?);
        loop {
            self.skip_ws();
            if self.eat(',') {
                self.skip_ws();
                if self.eat('}') {
                    break; // trailing comma `{'a': 1,}`
                }
                let key = self.parse_hashable_key()?;
                self.skip_ws();
                if !self.eat(':') {
                    return Err(());
                }
                map.insert(key, self.parse_value()?);
                continue;
            }
            if self.eat('}') {
                break;
            }
            return Err(());
        }
        Ok(Value::Object(map))
    }

    /// Subsequent dict keys: containers are rejected before parsing (a list
    /// or dict key is unhashable upstream; a tuple key dies at json.dumps —
    /// documented residual).
    fn parse_hashable_key(&mut self) -> Result<String, ()> {
        self.skip_ws();
        match self.peek() {
            Some('[') | Some('{') | Some('(') => Err(()),
            _ => {
                let v = self.parse_value()?;
                self.json_key(&v)
            }
        }
    }

    /// Set body: comma-separated hashable elements, trailing comma allowed
    /// json.dumps refuses the SET before ever descending into it.
    fn parse_set_rest(&mut self, first: Value) -> Result<Value, ()> {
        let mut elements = vec![first];
        loop {
            self.skip_ws();
            if self.eat(',') {
                self.skip_ws();
                if self.eat('}') {
                    break;
                }
                elements.push(self.parse_hashable_element()?);
                continue;
            }
            if self.eat('}') {
                break;
            }
            return Err(());
        }
        Ok(Value::String(py_unserializable_marker("set")))
    }

    /// Classify a string/bytes literal at `self.pos`: `(kind, prefix_len)`.
    /// Python prefix rules (case-insensitive): u/r/b alone, rb/br for raw
    /// bytes; u+r is a SyntaxError (`'u' and 'r' prefixes are incompatible`).
    /// f-strings stay rejected (the subset never parses calls); a bare
    /// prefix letter without a quote is a NAME, not a literal.
    fn string_kind_at(&self) -> Option<(LiteralKind, usize)> {
        let mut has_u = false;
        let mut has_r = false;
        let mut has_b = false;
        let mut n = 0usize;
        while n < 2 {
            match self.peek_at(n) {
                Some('u') | Some('U') if !has_u => has_u = true,
                Some('r') | Some('R') if !has_r => has_r = true,
                Some('b') | Some('B') if !has_b => has_b = true,
                _ => break,
            }
            n += 1;
        }
        match self.peek_at(n) {
            Some('\'' | '"') => {
                let kind = match (has_u, has_r, has_b) {
                    (false, false, false) | (true, false, false) => LiteralKind::Str { raw: false },
                    (false, true, false) => LiteralKind::Str { raw: true },
                    (false, false, true) => LiteralKind::Bytes { raw: false },
                    (false, true, true) => LiteralKind::Bytes { raw: true },
                    _ => return None, // 'u' and 'r' prefixes are incompatible
                };
                Some((kind, n))
            }
            _ => None,
        }
    }

    fn parse_concat(&mut self) -> Result<Value, ()> {
        let (kind, mut out) = self.parse_one_string()?;
        loop {
            self.skip_ws();
            match self.string_kind_at() {
                Some((k, _)) if k.is_bytes() == kind.is_bytes() => {
                    let (_, more) = self.parse_one_string()?;
                    out.push_str(&more);
                }
                _ => break,
            }
        }
        Ok(match kind {
            LiteralKind::Str { .. } => Value::String(out),
            LiteralKind::Bytes { .. } => Value::String(py_unserializable_marker("bytes")),
        })
    }

    /// One string/bytes literal: prefix, quote (single or triple), body.
    /// Returns the decoded content — for bytes it is validated only.
    fn parse_one_string(&mut self) -> Result<(LiteralKind, String), ()> {
        let (kind, prefix_len) = self.string_kind_at().ok_or(())?;
        self.pos += prefix_len;
        let quote = self.peek().ok_or(())?;
        self.pos += 1;
        let triple = self.peek() == Some(quote) && self.peek_at(1) == Some(quote);
        if triple {
            self.pos += 2;
        }
        let bytes = matches!(kind, LiteralKind::Bytes { .. });
        let raw = matches!(kind, LiteralKind::Str { raw: true } | LiteralKind::Bytes { raw: true });
        let mut out = String::new();
        loop {
            let c = self.peek().ok_or(())?; // EOF → unterminated
            if triple {
                if c == quote && self.peek_at(1) == Some(quote) && self.peek_at(2) == Some(quote) {
                    self.pos += 3;
                    return Ok((kind, out));
                }
            } else if c == quote {
                self.pos += 1;
                return Ok((kind, out));
            }
            self.pos += 1;
            if c == '\\' {
                if raw {
                    out.push('\\');
                    match self.peek() {
                        Some(next) => {
                            out.push(next);
                            self.pos += 1;
                        }
                        None => return Err(()),
                    }
                } else {
                    self.parse_escape(&mut out, bytes)?;
                }
                continue;
            }
            if c == '\n' && !triple {
                return Err(());
            }
            if bytes && (c as u32) > 0x7f {
                return Err(());
            }
            out.push(c);
        }
    }

    /// Escape processing for non-raw literals (`bytes` switches the \x /
    /// octal / \u semantics to the bytes rules).
    fn parse_escape(&mut self, out: &mut String, bytes: bool) -> Result<(), ()> {
        let esc = self.peek().ok_or(())?;
        self.pos += 1;
        match esc {
            '\\' => out.push('\\'),
            '\'' => out.push('\''),
            '"' => out.push('"'),
            'a' => out.push('\u{7}'),
            'b' => out.push('\u{8}'),
            'f' => out.push('\u{c}'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'v' => out.push('\u{b}'),
            '0'..='7' => {
                let mut value: u32 = esc.to_digit(8).unwrap_or(0);
                for _ in 0..2 {
                    match self.peek().and_then(|d| d.to_digit(8)) {
                        Some(d) => {
                            value = value * 8 + d;
                            self.pos += 1;
                        }
                        None => break,
                    }
                }
                if !bytes {
                    Self::push_codepoint(out, value);
                }
            }
            'x' => {
                let mut value: u32 = 0;
                for _ in 0..2 {
                    let d = self.peek().and_then(|d| d.to_digit(16)).ok_or(())?;
                    value = value * 16 + d;
                    self.pos += 1;
                }
                if !bytes {
                    Self::push_codepoint(out, value);
                }
            }
            'u' | 'U' if !bytes => {
                let width = if esc == 'u' { 4 } else { 8 };
                let mut value: u32 = 0;
                for _ in 0..width {
                    let d = self.peek().and_then(|d| d.to_digit(16)).ok_or(())?;
                    value = value * 16 + d;
                    self.pos += 1;
                }
                // No pair combining on the literal path (see
                // push_lone_surrogate_marker): each escape stores on its own.
                Self::push_codepoint(out, value);
            }
            other => {
                out.push('\\');
                out.push(other);
            }
        }
        Ok(())
    }

    /// One decoded codepoint: real NULs store doubled (py_json convention),
    /// surrogate-range values store as lone-surrogate markers, everything
    /// else pushes the scalar char.
    fn push_codepoint(out: &mut String, value: u32) {
        if value == 0 {
            out.push(py_json::MARK);
            out.push(py_json::MARK);
        } else if (0xD800..=0xDFFF).contains(&value) {
            push_lone_surrogate_marker(out, value);
        } else {
            match char::from_u32(value) {
                Some(ch) => out.push(ch),
                None => out.push(py_json::MARK),
            }
        }
    }

    fn parse_number(&mut self) -> Result<Value, ()> {
        let token = self.parse_number_token()?;
        py_json::number_from_token(&token).map(Value::Number).map_err(|_| ())
    }

    fn parse_number_token(&mut self) -> Result<String, ()> {
        let mut sign = String::new();
        if matches!(self.peek(), Some('+') | Some('-')) {
            sign.push(self.chars[self.pos]);
            self.pos += 1;
            // Unary operators allow whitespace (`- 1` → -1 upstream).
            self.skip_ws();
        }
        // Base prefix: a '0' directly followed by x/o/b (any case).
        let base = match (self.peek(), self.peek_at(1)) {
            (Some('0'), Some(c)) => match c.to_ascii_lowercase() {
                'x' => {
                    self.pos += 2;
                    Some(16u32)
                }
                'o' => {
                    self.pos += 2;
                    Some(8u32)
                }
                'b' => {
                    self.pos += 2;
                    Some(2u32)
                }
                _ => None,
            },
            _ => None,
        };
        if let Some(base) = base {
            let digits = self.collect_based_digits(base)?;
            if digits.is_empty() {
                return Err(());
            }
            // A based literal cannot continue with '.' or an exponent
            // (0x1.5 is a SyntaxError) — anything trailing fails the
            // enclosing context like the SyntaxError would.
            return Ok(format!("{sign}{}", digits_to_decimal(&digits, base)));
        }
        // Decimal integer part: Nd/ASCII digits, PEP-515 underscores between
        // digits.
        let mut int_digits = String::new();
        let mut last_was_digit = false;
        loop {
            match self.peek() {
                Some(c) => match crate::orchestrator::scheduler::python_digit_value(c) {
                    Some(d) => {
                        int_digits.push(char::from(b'0' + d as u8));
                        self.pos += 1;
                        last_was_digit = true;
                    }
                    None if c == '_' => {
                        let next_digit = matches!(self.peek_at(1), Some(n) if crate::orchestrator::scheduler::python_digit_value(n).is_some());
                        if !last_was_digit || !next_digit {
                            return Err(());
                        }
                        self.pos += 1;
                        last_was_digit = false;
                    }
                    None => break,
                },
                None => break,
            }
        }
        if int_digits.is_empty() {
            return Err(());
        }
        let is_float = matches!(self.peek(), Some('.') | Some('e') | Some('E'));
        if !is_float {
            if int_digits.len() > 1
                && int_digits.starts_with('0')
                && int_digits.contains(|c| c != '0')
            {
                return Err(());
            }
            if int_digits.len() > 1 && int_digits.chars().all(|c| c == '0') {
                int_digits = "0".to_string();
            }
        }
        let mut token = format!("{sign}{int_digits}");
        // Fraction / exponent — floats skip the leading-zero rule entirely.
        if self.peek() == Some('.') {
            token.push('.');
            self.pos += 1;
            let mut last_was_digit = false;
            loop {
                match self.peek() {
                    Some(c) => match crate::orchestrator::scheduler::python_digit_value(c) {
                        Some(d) => {
                            token.push(char::from(b'0' + d as u8));
                            self.pos += 1;
                            last_was_digit = true;
                        }
                        None if c == '_' => {
                            let next_digit = matches!(self.peek_at(1), Some(n) if crate::orchestrator::scheduler::python_digit_value(n).is_some());
                            if !last_was_digit || !next_digit {
                                return Err(());
                            }
                            self.pos += 1;
                            last_was_digit = false;
                        }
                        None => break,
                    },
                    None => break,
                }
            }
        }
        if matches!(self.peek(), Some('e') | Some('E')) {
            token.push('e');
            self.pos += 1;
            if matches!(self.peek(), Some('+') | Some('-')) {
                token.push(self.chars[self.pos]);
                self.pos += 1;
            }
            let mut any = false;
            let mut last_was_digit = false;
            loop {
                match self.peek() {
                    Some(c) => match crate::orchestrator::scheduler::python_digit_value(c) {
                        Some(d) => {
                            token.push(char::from(b'0' + d as u8));
                            self.pos += 1;
                            any = true;
                            last_was_digit = true;
                        }
                        None if c == '_' => {
                            let next_digit = matches!(self.peek_at(1), Some(n) if crate::orchestrator::scheduler::python_digit_value(n).is_some());
                            if !last_was_digit || !next_digit {
                                return Err(());
                            }
                            self.pos += 1;
                            last_was_digit = false;
                        }
                        None => break,
                    },
                    None => break,
                }
            }
            if !any {
                return Err(());
            }
        }
        Ok(token)
    }

    /// Based-literal digits (hex/octal/binary): ASCII base digits incl. the
    /// a-f hex letters, Nd-aware via [`python_digit_value`] (CPython
    /// transforms Nd digits before the base check), PEP-515 underscores
    /// between digits.
    fn collect_based_digits(&mut self, base: u32) -> Result<Vec<u8>, ()> {
        let mut digits = Vec::new();
        let mut last_was_digit = false;
        loop {
            match self.peek() {
                Some(c) => {
                    let dv = c
                        .to_digit(base)
                        .or_else(|| {
                            crate::orchestrator::scheduler::python_digit_value(c)
                                .filter(|d| *d < base)
                        });
                    match dv {
                        Some(d) => {
                            digits.push(d as u8);
                            self.pos += 1;
                            last_was_digit = true;
                        }
                        None if c == '_' => {
                            let next = matches!(self.peek_at(1), Some(n) if base_digit(n, base));
                            if !last_was_digit || !next {
                                return Err(());
                            }
                            self.pos += 1;
                            last_was_digit = false;
                        }
                        None => break,
                    }
                }
                None => break,
            }
        }
        Ok(digits)
    }
}

fn digits_to_decimal(digits: &[u8], base: u32) -> String {    let mut acc: Vec<u8> = vec![0]; // decimal digits, most significant first
    for &d in digits {
        let mut carry = d as u32;
        for a in acc.iter_mut().rev() {
            let v = (*a as u32) * base + carry;
            *a = (v % 10) as u8;
            carry = v / 10;
        }
        while carry > 0 {
            acc.insert(0, (carry % 10) as u8);
            carry /= 10;
        }
    }
    acc.iter().map(|d| char::from(b'0' + d)).collect()
}

fn ast_literal_eval_subset(raw: &str) -> Result<LiteralParsed, ()> {
    if raw.contains(py_json::MARK) {
        return Err(());
    }
    let mut chars: Vec<char> = Vec::with_capacity(raw.len());
    let mut after_cr = false;
    for c in raw.chars() {
        match c {
            '\r' => {
                chars.push('\n');
                after_cr = true;
            }
            '\n' if after_cr => after_cr = false,
            _ => {
                after_cr = false;
                chars.push(c);
            }
        }
    }
    let first = chars
        .iter()
        .copied()
        .find(|c| !matches!(c, ' ' | '\t' | '\u{c}' | '\n'));
    let mut parser = LiteralParser { chars, pos: 0, depth: 0 };
    let value = parser.parse_value()?;
    parser.skip_ws();
    if parser.pos != parser.chars.len() {
        return Err(());
    }
    let py_type = match (&value, first) {
        (Value::Object(_), _) => "dict",
        (Value::Array(_), Some('(')) => "tuple",
        (Value::Array(_), _) => "list",
        (Value::String(s), _) => py_unserializable_kind(s).unwrap_or("str"),
        (Value::Null, _) => "NoneType",
        (Value::Bool(_), _) => "bool",
        (Value::Number(n), _) => py_json::number_type_name(n),
    };
    Ok(LiteralParsed { value, py_type })
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::json_loads_py;
    use serde_json::json;

    /// Serializes the settings tests: the warn registry, the config singleton
    /// and the process environment are process-global (cargo runs tests in
    /// parallel threads).
    fn settings_lock() -> &'static Mutex<()> {
        static CELL: OnceLock<Mutex<()>> = OnceLock::new();
        CELL.get_or_init(|| Mutex::new(()))
    }

    struct ConfGuard {
        key: &'static str,
    }
    impl ConfGuard {
        fn set(key: &'static str, value: Value) -> Self {
            let mut map = Map::new();
            map.insert(key.to_string(), value);
            let _ = crate::config::set_global_conf_keys(&map);
            Self { key }
        }
    }
    impl Drop for ConfGuard {
        fn drop(&mut self) {
            let conf = get_global_conf();
            let mut guard = conf.lock().unwrap_or_else(|p| p.into_inner());
            guard.get_config_mut().remove(self.key);
        }
    }

    struct EnvGuard {
        key: &'static str,
    }
    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            use std::os::unix::ffi::OsStringExt;
            let v = std::ffi::OsString::from_vec(py_json::surrogateescape_encode(value));
            std::env::set_var(key, v);
            Self { key }
        }
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            std::env::remove_var(self.key);
        }
    }

    #[test]
    fn defaults_match_expected() {
        let _seq = settings_lock().lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(get_device_manager(), "playwright");
        assert_eq!(get_device_os(), "android");
        assert_eq!(get_appium_server_port(), 4723);
        assert_eq!(get_appium_server_url(), "http://127.0.0.1:4723");
        assert_eq!(get_command_timeout_seconds(), 120.0);
        assert_eq!(get_session_start_timeout_seconds(), 180.0);
        assert!(validate_mobile_settings().is_empty());
        assert_eq!(get_platform_name(), "Android");
        assert_eq!(get_device_name(), "emulator-5554");
        assert_eq!(get_automation_name(), "UiAutomator2");
        assert_eq!(get_app_path(), None);
        assert_eq!(get_apk_path(), None);
        assert_eq!(get_device_uuid(), None);
        assert_eq!(get_platform_version(), None);
        assert!(get_appium_capabilities().is_empty());
        assert!(!ui_assertions_enabled());
    }

    #[test]
    fn device_os_variants_match_expected() {
        let _seq = settings_lock().lock().unwrap_or_else(|p| p.into_inner());
        reset_warn_state();
        for (val, os, platform, device, automation) in [
            ("ios", "ios", "iOS", "iPhone Simulator", "XCUITest"),
            ("ios17", "ios", "iOS", "iPhone Simulator", "XCUITest"),
            ("IOS", "ios", "iOS", "iPhone Simulator", "XCUITest"),
            ("android", "android", "Android", "emulator-5554", "UiAutomator2"),
        ] {
            let _env = EnvGuard::set("DEVICE_OS", val);
            assert_eq!(get_device_os(), os);
            assert_eq!(get_platform_name(), platform);
            assert_eq!(get_device_name(), device);
            assert_eq!(get_automation_name(), automation);
            assert!(validate_mobile_settings().is_empty());
        }
        // Invalid: resolves to android, warns once, reports a validate problem.
        let _env = EnvGuard::set("DEVICE_OS", " windows ");
        assert_eq!(get_device_os(), "android");
        assert_eq!(get_platform_name(), "Android");
        assert_eq!(get_device_name(), "emulator-5554");
        assert_eq!(
            validate_mobile_settings(),
            vec!["DEVICE_OS='windows' is not valid; use 'android' or 'ios'"]
        );
        assert_eq!(warn_state_snapshot(), vec![
            "Invalid DEVICE_OS 'windows'; expected 'android' or 'ios'. Falling back to android."
        ]);
        reset_warn_state();
    }

    #[test]
    fn port_variants_match_expected() {
        let _seq = settings_lock().lock().unwrap_or_else(|p| p.into_inner());
        reset_warn_state();
        for (val, expected) in [
            ("8080", 8080i64),
            ("1", 1),
            ("65535", 65535),
            (" 4723 ", 4723),
            ("4_2", 42),
            ("+42", 42),
            ("١٢٣", 123),
        ] {
            let _env = EnvGuard::set("APPIUM_SERVER_PORT", val);
            assert_eq!(get_appium_server_port(), expected, "{val}");
            assert!(validate_mobile_settings().is_empty(), "{val}");
        }
        for val in ["0", "65536", "-1", "abc", "4723.5", "99999999999999999999", ""] {
            let _env = EnvGuard::set("APPIUM_SERVER_PORT", val);
            assert_eq!(get_appium_server_port(), 4723, "{val}");
            if !val.is_empty() {
                assert_eq!(
                    validate_mobile_settings(),
                    vec![format!(
                        "APPIUM_SERVER_PORT='{}' is not valid; use an integer from 1 to 65535",
                        val
                    )],
                    "{val}"
                );
            } else {
                assert!(validate_mobile_settings().is_empty());
            }
        }
        reset_warn_state();
    }

    #[test]
    fn port_warn_once_is_registered_with_formatted_message() {
        let _seq = settings_lock().lock().unwrap_or_else(|p| p.into_inner());
        reset_warn_state();
        {
            let _env = EnvGuard::set("APPIUM_SERVER_PORT", "abc");
            assert_eq!(get_appium_server_port(), 4723);
            assert_eq!(get_appium_server_port(), 4723);
        }
        assert_eq!(warn_state_snapshot(), vec![
            "Invalid APPIUM_SERVER_PORT 'abc' (must be an integer 1-65535); falling back to 4723"
        ]);
        reset_warn_state();
    }

    #[test]
    fn url_and_timeout_variants_match_expected() {
        let _seq = settings_lock().lock().unwrap_or_else(|p| p.into_inner());
        reset_warn_state();
        {
            let _env = EnvGuard::set("APPIUM_SERVER_URL", "host:4723");
            assert_eq!(get_appium_server_url(), "http://host:4723");
        }
        {
            let _env = EnvGuard::set("APPIUM_SERVER_URL", "https://x:80/");
            assert_eq!(get_appium_server_url(), "https://x:80/");
        }
        {
            let _env = EnvGuard::set("APPIUM_SERVER_PORT", "0");
            assert_eq!(get_appium_server_url(), "http://127.0.0.1:4723");
        }
        for (val, expected) in [
            ("30", 30.0),
            ("0.5", 0.5),
            ("1e-2", 0.01),
            ("1e308", 1e308),
            ("30.5", 30.5),
            ("١٢٣", 123.0),
        ] {
            let _env = EnvGuard::set("APPIUM_COMMAND_TIMEOUT_SECONDS", val);
            assert_eq!(get_command_timeout_seconds(), expected, "{val}");
        }
        for val in ["abc", "0", "-5", "inf", "nan", "Infinity", ""] {
            let _env = EnvGuard::set("APPIUM_COMMAND_TIMEOUT_SECONDS", val);
            assert_eq!(get_command_timeout_seconds(), 120.0, "{val}");
        }
        {
            let _env = EnvGuard::set("APPIUM_SESSION_START_TIMEOUT_SECONDS", "90");
            assert_eq!(get_session_start_timeout_seconds(), 90.0);
        }
        reset_warn_state();
    }

    #[test]
    fn config_precedence_matches_expected() {
        let _seq = settings_lock().lock().unwrap_or_else(|p| p.into_inner());
        reset_warn_state();
        {
            let _cfg = ConfGuard::set("APPIUM_SERVER_PORT", json!(9999));
            let _env = EnvGuard::set("APPIUM_SERVER_PORT", "7777");
            assert_eq!(get_appium_server_port(), 9999);
        }
        {
            let _cfg = ConfGuard::set("APPIUM_SERVER_PORT", json!(" "));
            let _env = EnvGuard::set("APPIUM_SERVER_PORT", "7777");
            assert_eq!(get_appium_server_port(), 7777);
        }
        {
            let _cfg = ConfGuard::set("APPIUM_SERVER_PORT", Value::Null);
            let _env = EnvGuard::set("APPIUM_SERVER_PORT", "7777");
            assert_eq!(get_appium_server_port(), 7777);
        }
        {
            let _cfg = ConfGuard::set("APPIUM_COMMAND_TIMEOUT_SECONDS", json!(30.5));
            assert_eq!(get_command_timeout_seconds(), 30.5);
        }
        {
            let _cfg = ConfGuard::set("APPIUM_COMMAND_TIMEOUT_SECONDS", json!(0));
            assert_eq!(get_command_timeout_seconds(), 120.0);
        }
        {
            // str(True) = "True" → invalid device os → android.
            let _cfg = ConfGuard::set("DEVICE_OS", json!(true));
            assert_eq!(get_device_os(), "android");
            assert_eq!(
                validate_mobile_settings(),
                vec!["DEVICE_OS='true' is not valid; use 'android' or 'ios'"]
            );
        }
        {
            // str(True) = "True" → int() fails → port falls back.
            let _cfg = ConfGuard::set("APPIUM_SERVER_PORT", json!(true));
            assert_eq!(get_appium_server_port(), 4723);
            assert_eq!(
                validate_mobile_settings(),
                vec!["APPIUM_SERVER_PORT='True' is not valid; use an integer from 1 to 65535"]
            );
        }
        reset_warn_state();
    }

    #[test]
    fn appium_capabilities_parsing_matches_expected() {
        let _seq = settings_lock().lock().unwrap_or_else(|p| p.into_inner());
        reset_warn_state();
        for (raw, expected) in [
            (r#"{"appium:autoGrantPermissions":true}"#, json!({"appium:autoGrantPermissions": true})),
            (r#"{"a":1}"#, json!({"a": 1})),
            (r#"{"a": null}"#, json!({"a": null})),
            ("{'a': True, 'b': [1, 2]}", json!({"a": true, "b": [1, 2]})),
            ("{'x': 1.5, 'y': None, 'z': (1, 2)}", json!({"x": 1.5, "y": null, "z": [1, 2]})),
            ("{'n': {'deep': [1, {'k': False}]}}", json!({"n": {"deep": [1, {"k": false}]}})),
            // ARGV bytes, so the raw NUL introducing a lone-surrogate marker is
            // value keeps the marker (stdout later renders the raw byte).
            ("{\"k\":\"\u{0}udc80\"}", json!({"k": "\u{0}udc80"})),
            // CPython's compile() — caught upstream → `{}`.
            ("{'k': '\u{0}udc80'}", json!({})),
            ("[1]", json!({})),
            ("\"text\"", json!({})),
            ("{bad", json!({})),
            ("  ", json!({})),
            ("", json!({})),
        ] {
            let _env = EnvGuard::set("APPIUM_CAPABILITIES", raw);
            assert_eq!(Value::Object(get_appium_capabilities()), expected, "{raw}");
        }
        {
            let _cfg = ConfGuard::set("APPIUM_CAPABILITIES", json!({"cfg": 1}));
            assert_eq!(Value::Object(get_appium_capabilities()), json!({"cfg": 1}));
        }
        {
            let _cfg = ConfGuard::set("APPIUM_CAPABILITIES", json!("  "));
            assert!(get_appium_capabilities().is_empty());
        }
        reset_warn_state();
    }

    #[test]
    fn ui_assertions_config_setting_matches_expected() {
        let _seq = settings_lock().lock().unwrap_or_else(|p| p.into_inner());
        for (raw, expected) in [
            ("1", true),
            ("true", true),
            ("yes", true),
            ("on", true),
            ("YES", true),
            ("off", false),
            ("0", false),
            ("", false),
            ("false", false),
        ] {
            let _cfg = ConfGuard::set("ENABLE_UI_ASSERTIONS", json!(raw));
            assert_eq!(ui_assertions_enabled(), expected, "{raw}");
        }
        {
            let _cfg = ConfGuard::set("ENABLE_UI_ASSERTIONS", json!(true));
            assert!(ui_assertions_enabled());
        }
    }

    #[test]
    fn reconcile_platform_name_matches_expected() {
        let _seq = settings_lock().lock().unwrap_or_else(|p| p.into_inner());
        reset_warn_state();
        let caps = |v: Value| v.as_object().cloned().unwrap_or_default();
        {
            let _env = EnvGuard::set("DEVICE_OS", "ios");
            assert_eq!(
                Value::Object(reconcile_platform_name(&caps(json!({"platformName": "Android"})))),
                json!({"platformName": "iOS"})
            );
            assert_eq!(
                Value::Object(reconcile_platform_name(&caps(json!(
                    {"platformName": "Android", "appium:platformName": "Droid", "k": 1}
                )))),
                json!({"platformName": "iOS", "appium:platformName": "iOS", "k": 1})
            );
        }
        {
            let _env = EnvGuard::set("DEVICE_OS", "android");
            // Case-insensitive agreement keeps the verbatim value.
            assert_eq!(
                Value::Object(reconcile_platform_name(&caps(json!({"platformName": "ANDROID"})))),
                json!({"platformName": "ANDROID"})
            );
            assert_eq!(
                Value::Object(reconcile_platform_name(&caps(json!({"platformName": 5})))),
                json!({"platformName": "Android"})
            );
            assert_eq!(
                Value::Object(reconcile_platform_name(&caps(json!({"platformName": true})))),
                json!({"platformName": "Android"})
            );
            assert_eq!(
                Value::Object(reconcile_platform_name(&caps(json!({"platformName": null})))),
                json!({"platformName": "Android"})
            );
        }
        {
            let _env = EnvGuard::set("DEVICE_OS", "windows");
            assert_eq!(
                Value::Object(reconcile_platform_name(&caps(json!({"platformName": "iOS"})))),
                json!({"platformName": "Android"})
            );
        }
        reset_warn_state();
    }

    #[test]
    fn warn_capture_window_collects_plain_warnings_every_call() {
        let _seq = settings_lock().lock().unwrap_or_else(|p| p.into_inner());
        reset_warn_state();
        {
            let _env = EnvGuard::set("PLATFORM_NAME", "ios");
            begin_warning_capture();
            warn_if_platform_name_set();
            warn_if_platform_name_set();
            let msgs = end_warning_capture();
            assert_eq!(msgs, vec![
                "PLATFORM_NAME='ios' is deprecated and ignored; the platform is taken from DEVICE_OS (android).",
                "PLATFORM_NAME='ios' is deprecated and ignored; the platform is taken from DEVICE_OS (android).",
            ]);
        }
        // warn-once getters emit exactly one registry entry across two calls.
        {
            let _env = EnvGuard::set("DEVICE_OS", "windows");
            begin_warning_capture();
            let _ = get_device_os();
            let _ = get_device_os();
            let msgs = end_warning_capture();
            assert_eq!(msgs.len(), 1);
        }
        reset_warn_state();
    }

    #[test]
    fn literal_subset_rejects_names_and_garbage() {
        // Names (`inf`, `nan`, identifiers), f-strings, calls and trailing
        // garbage fail like a SyntaxError would — the caller degrades to `{}`.
        for raw in [
            "inf",
            "nan",
            "{'a': inf}",
            "{'a': frozenset({1})}",
            "{'a': 1}xx",
            "{",
            "{'a': 'x' b'y'}", // cannot mix bytes and nonbytes literals
            "{'k': 1 if True else 2}",
        ] {
            assert!(ast_literal_eval_subset(raw).is_err(), "{raw}");
        }
    }

    /// Reject `set` and `bytes` literals during JSON serialization in dump order.
    #[test]
    fn literal_subset_set_and_bytes_dump_refusal_cases() {
        for (raw, kind) in [
            ("{'a': {1, 2}}", "set"),
            ("{'a': {'s': {1, 2}}}", "set"),
            ("{'s': {1}, 't': (2,)}", "set"),
            ("{'b': b'x', 'a': {1}}", "bytes"),
            ("{'a': [{1}, 2]}", "set"),
            ("{'a': [b'x', 1]}", "bytes"),
            ("{'s': {(1, 2), 3}}", "set"),
            ("{'k': rb'\\x41'}", "bytes"),
            ("{'k': br'x' b'y'}", "bytes"),
        ] {
            let parsed = ast_literal_eval_subset(raw).unwrap_or_else(|_| panic!("{raw}"));
            assert_eq!(
                json_dump_type_error(&parsed.value).as_deref(),
                Some(format!("Object of type {kind} is not JSON serializable").as_str()),
                "{raw}"
            );
        }
        for (raw, kind) in [("{1, 2}", "set"), ("b'abc'", "bytes")] {
            let parsed = ast_literal_eval_subset(raw).unwrap();
            assert_eq!(parsed.py_type, kind, "{raw}");
            assert_eq!(py_unserializable_kind(parsed.value.as_str().unwrap()), Some(kind));
        }
        for raw in ["'a' 'b'", "((1))"] {
            let parsed = ast_literal_eval_subset(raw).unwrap();
            assert!(json_dump_type_error(&parsed.value).is_none(), "{raw}");
        }
        for (raw, py_type) in [
            ("{1, 2}", "set"),
            ("{'a'}", "set"),
            ("b'abc'", "bytes"),
            ("(1,2)", "tuple"),
            ("()", "tuple"),
            ("[1,2]", "list"),
            ("'a' 'b'", "str"),
            ("((1))", "int"),
            ("5", "int"),
            ("1.5", "float"),
            ("1e400", "float"),
            ("True", "bool"),
            ("None", "NoneType"),
        ] {
            assert_eq!(ast_literal_eval_subset(raw).unwrap().py_type, py_type, "{raw}");
        }
    }

    #[test]
    fn literal_subset_set_and_bytes_parse_cases() {
        for raw in ["{1, 2,}", "{b'x', 1}", "{'s': {1, 2}}"] {
            assert!(ast_literal_eval_subset(raw).is_ok(), "{raw}");
        }
        for raw in ["{1, [2]}", "{1, {2}}", "{[1]: 2}", "{{1}: 2}", "{'k': b'ø'}"] {
            assert!(ast_literal_eval_subset(raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn literal_subset_grammar_cases() {
        let int_of = |raw: &str| {
            let parsed = ast_literal_eval_subset(raw).unwrap_or_else(|_| panic!("{raw}"));
            match parsed.value {
                Value::Object(ref m) if m.len() == 1 => {
                    m.values().next().unwrap().to_string()
                }
                other => other.to_string(),
            }
        };
        assert_eq!(int_of("{'a': 0x1f}"), "31");
        assert_eq!(int_of("{'a': 0X1F}"), "31");
        assert_eq!(int_of("{'a': -0x1f}"), "-31");
        assert_eq!(int_of("{'a': 0x1_f}"), "31");
        assert_eq!(int_of("{'a': 0xffffffffffffffff}"), "18446744073709551615");
        assert_eq!(int_of("{'a': 0o17}"), "15");
        assert_eq!(int_of("{'a': 0b101}"), "5");
        assert_eq!(
            int_of("{'a': 0x1fffffffffffffffffffffffffffffffff}"),
            "10889035741470030830827987437816582766591"
        );
        let parsed = ast_literal_eval_subset("{0x1f: 'a'}").unwrap();
        assert_eq!(
            parsed.value,
            serde_json::json!({"31": "a"})
        );
        // Leading-zero integers: rejected when any digit is nonzero, kept
        // when the run is all zeros (normalized to 0).
        for raw in ["{'k': 010}", "{'k': 007}", "{'k': 0_1}", "{'k': -010}"] {
            assert!(ast_literal_eval_subset(raw).is_err(), "{raw}");
        }
        assert_eq!(int_of("{'k': 00}"), "0");
        assert_eq!(int_of("{'k': 0_0}"), "0");
        // Floats skip the leading-zero rule entirely.
        assert_eq!(int_of("{'k': 010.5}"), "10.5");
        assert_eq!(int_of("{'k': 00.5}"), "0.5");
        assert_eq!(int_of("{'k': 00e1}"), "0.0");
        // Implicit concatenation.
        let str_of = |raw: &str| match ast_literal_eval_subset(raw).unwrap().value {
            Value::Object(ref m) => m.values().next().unwrap().as_str().unwrap().to_string(),
            other => other.as_str().unwrap().to_string(),
        };
        assert_eq!(str_of("{'k': 'a' 'b'}"), "ab");
        assert_eq!(str_of("{'k': \"a\" 'b' 'c'}"), "abc");
        assert_eq!(str_of("{'k': u'x'}"), "x");
        assert_eq!(str_of("{'k': r'a\\t'}"), "a\\t");
        assert_eq!(str_of("{'k': r'a' 'b'}"), "ab");
        assert_eq!(str_of("{'k': '''ab'''}"), "ab");
        assert_eq!(str_of("{'k': \"\"\"ab\"\"\"}"), "ab");
        assert_eq!(str_of("'a' 'b'"), "ab");
        let parsed = ast_literal_eval_subset("{'a' 'b': 1}").unwrap();
        assert_eq!(parsed.value, serde_json::json!({"ab": 1}));
        assert_eq!(int_of("{'k': ((1))}"), "1");
        assert_eq!(int_of("{'k': (1)}"), "1");
        let parsed = ast_literal_eval_subset("{'k': (1, 2)}").unwrap();
        assert_eq!(parsed.value, serde_json::json!({"k": [1, 2]}));
    }

    #[test]
    fn literal_subset_depth_guard_boundary_cases() {
        let deep = |n: usize| format!("{}1{}", "{'a': ".repeat(n), "}".repeat(n));
        assert!(ast_literal_eval_subset(&deep(199)).is_ok());
        assert!(ast_literal_eval_subset(&deep(200)).is_ok());
        assert!(ast_literal_eval_subset(&deep(201)).is_err());
        assert!(ast_literal_eval_subset(&deep(1000)).is_err());
        let deep_list = |n: usize| format!("{{'a': {}1{}}}", "[".repeat(n), "]".repeat(n));
        assert!(ast_literal_eval_subset(&deep_list(199)).is_ok());
        assert!(ast_literal_eval_subset(&deep_list(200)).is_err());
        let deep_paren = |n: usize| format!("{{'a': {}1{}}}", "(".repeat(n), ")".repeat(n));
        assert!(ast_literal_eval_subset(&deep_paren(199)).is_ok());
        assert!(ast_literal_eval_subset(&deep_paren(200)).is_err());
        // The guard is literal-path-only: deep JSON keeps parsing.
        let deep_json = |n: usize| format!("{}1{}", "{\"a\":".repeat(n), "}".repeat(n));
        assert!(json_loads_py(&deep_json(1000)).is_ok());
    }

    #[test]
    fn literal_subset_marker_source_is_compile_error() {
        assert!(ast_literal_eval_subset("{'k': '\u{0}udc80'}").is_err());
        assert!(ast_literal_eval_subset("{'k': '\u{0}\u{0}'}").is_err());
        let parsed = ast_literal_eval_subset("{'k': '\\ud800'}").unwrap();
        match parsed.value {
            Value::Object(m) => assert!(m.contains_key("k")),
            _ => panic!("expected dict"),
        }
    }

    #[test]
    fn literal_subset_tokenizer_whitespace_and_cr_cases() {
        let str_value = |raw: &str| {
            let parsed = ast_literal_eval_subset(raw).unwrap_or_else(|_| panic!("{raw}"));
            match parsed.value {
                Value::Object(ref m) => {
                    m.values().next().unwrap().as_str().unwrap().to_string()
                }
                other => other.as_str().unwrap().to_string(),
            }
        };
        for raw in [
            "{'a':\u{b}1}",
            "{\u{b}'a':1}",
            "{'a'\u{b}:1}",
            "{'a':1\u{b}}",
            "{'a': 'x'\u{b}'y'}",
            "\u{b}'x'",
        ] {
            assert!(ast_literal_eval_subset(raw).is_err(), "{raw}");
        }
        // \\v-in-string is plain data (repr of U+000B, dumps as \\u000b).
        assert_eq!(str_value("{'a': 'x\u{b}y'}"), "x\u{b}y");
        assert_eq!(str_value("{'a': '\\v'}"), "\u{b}");
        assert!(ast_literal_eval_subset("{'a':\u{c}1}").is_ok());
        assert!(ast_literal_eval_subset("{'a': \u{c} 'b'}").is_ok());
        assert_eq!(str_value("{'a': 'x\u{c}y'}"), "x\u{c}y");
        for raw in [
            "{'a':\u{1c}1}",
            "{'a':\u{1d}1}",
            "{'a':\u{1e}1}",
            "{'a':\u{1f}1}",
            "{'a':\u{85}1}",
            "{'a':\u{a0}1}",
            "{'a':\u{2028}1}",
        ] {
            assert!(ast_literal_eval_subset(raw).is_err(), "{raw}");
        }
        assert_eq!(str_value("{'a': 'x\u{1c}y'}"), "x\u{1c}y");
        for raw in [
            "{'a': 'x\ry'}",
            "{'a': \"x\ry\"}",
            "{'a': r'x\ry'}",
            "{'a': b'x\ry'}",
            "{'a': 'x\r\ny'}",
            "{'a\rb': 1}",
            "{'a': 'x\r'",
        ] {
            assert!(ast_literal_eval_subset(raw).is_err(), "{raw}");
        }
        // Unescaped CR and CRLF between bracketed tokens act as ignorable whitespace.
        assert!(ast_literal_eval_subset("{'a':\r1}").is_ok());
        assert!(ast_literal_eval_subset("{'a':\r\n1}").is_ok());
        assert!(ast_literal_eval_subset("{\r'a':1}").is_ok());
        assert!(ast_literal_eval_subset("{'a'\r:1}").is_ok());
        assert!(ast_literal_eval_subset("{'a':1\r}").is_ok());
        assert!(ast_literal_eval_subset("{'a':\r'x'}").is_ok());
        assert!(ast_literal_eval_subset("{'a':\n1}").is_ok());
        // CR between concatenated literals joins them (line-joined source).
        assert_eq!(str_value("{'a': 'x'\r'y'}"), "xy");
        assert_eq!(str_value("{'a': 'x'\r\n'y'}"), "xy");
        // Triple-quoted literals normalize embedded CR and CRLF sequences to `\n`.
        assert_eq!(str_value("{'a': '''x\ry'''}"), "x\ny");
        assert_eq!(str_value("{'a': \"\"\"x\r\ny\"\"\"}"), "x\ny");
        // Escaped `\r` is escape PROCESSING, not a source line boundary: the
        // carriage return stays in the value (dumps as `\r`).
        assert_eq!(str_value("{'a': 'x\\ry'}"), "x\ry");
        assert_eq!(ast_literal_eval_subset("\n(1, 2)").unwrap().py_type, "tuple");
        assert_eq!(ast_literal_eval_subset("\u{c}(1, 2)").unwrap().py_type, "tuple");
        assert!(ast_literal_eval_subset("\u{b}(1, 2)").is_err());
    }
}
