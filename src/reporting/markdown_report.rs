#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/reporting/markdown_report.py`.
//!
//! Parses a (merged) JUnit XML run result and renders a human-readable
//! `Hercules_Test_Report.md` next to it, exactly like upstream.
//!
//! Adaptations (documented, semantics-preserving):
//!
//! * `xml.etree.ElementTree` is replaced by a hand-rolled minimal
//!   recursive-descent parser for well-formed XML (elements, attributes,
//!   text, nesting, CDATA, comments, PIs, entity/character references,
//!   attribute-value normalization and XML line-end normalization are all
//!   honored; xmlns attributes are ignored like any other attribute).
//!   Malformed input raises the upstream exception class `ParseError`
//!   ([`ReportError::class`] == `"ParseError"`).
//! * Python `{value:.2f}` / `{value:.6f}` formatting is reproduced by
//!   [`python_format_f64`] (exact decimal expansion of the binary double with
//!   round-half-even, identical digit output).
//! * [`python_json_string`] reproduces `json.dumps(obj, ensure_ascii=False,
//!   separators=(",", ":"))` byte-for-byte for the parsed result dicts
//!   (including `Infinity`/`NaN` tokens for non-finite floats).
//! * `glob.glob(<root>/output/*/*_result.xml)` is re-implemented by scanning
//!   `<root>/output/` (dotfile entries are never matched by `*`, same as the
//!   glob module); the newest-file-first ordering with the path as the
//!   deterministic mtime tiebreaker matches upstream.
//! * `urllib.parse.quote(..., safe="/:")` for evidence `file://` destinations
//!   is reproduced by [`python_urllib_quote`].
//! * Upstream `os.path.*` helpers are reproduced with POSIX semantics
//!   (`basename`, `dirname`, `abspath` = cwd-join + `normpath`).

use std::collections::BTreeSet;
use std::fmt;
use std::io::Write as _;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::{log_info, log_warn};

pub const REPORT_FILE_NAME: &str = "Hercules_Test_Report.md";
pub const NO_METRIC_LABEL: &str = "n/a (provider did not report)";

/// Case-level property names holding evidence artifact paths, mapped to report labels.
pub const EVIDENCE_PROPERTIES: [(&str, &str); 5] = [
    ("Screenshot folder", "Proofs Screenshot"),
    ("Video", "Proofs Video"),
    ("Network logs", "Network Logs"),
    ("Agent logs", "Agents Internal Logs"),
    ("Planner thoughts", "Planner Thoughts"),
];

/// Status emoji map (upstream `STATUS_EMOJI`, verbatim).
pub const STATUS_EMOJI: [(&str, &str); 3] = [("passed", "✅"), ("failed", "❌"), ("error", "⚠️")];

/// Failures (and errors) sort before passes in the results table
/// (upstream `_STATUS_SORT_RANK`, verbatim).
const _STATUS_SORT_RANK: [(&str, i64); 3] = [("error", 0), ("failed", 1), ("passed", 2)];

const _FINAL_RESPONSE_RE: &str = r"(?i)Final Response:\s*(.+)";

fn status_sort_rank(status: &str) -> i64 {
    _STATUS_SORT_RANK
        .iter()
        .find(|(name, _)| *name == status)
        .map(|(_, rank)| *rank)
        .unwrap_or(3)
}

fn status_emoji(status: &str) -> Option<&'static str> {
    STATUS_EMOJI
        .iter()
        .find(|(name, _)| *name == status)
        .map(|(_, emoji)| *emoji)
}


/// Domain error carrying the upstream exception class name (`ParseError`,
/// `FileNotFoundError`, `OSError`, ...) plus the Python `str(exception)` text.
#[derive(Debug, Clone)]
pub struct ReportError {
    class: &'static str,
    message: String,
}

impl ReportError {
    pub fn new(class: &'static str, message: impl Into<String>) -> Self {
        Self { class, message: message.into() }
    }

    /// Upstream exception class name.
    pub fn class(&self) -> &'static str {
        self.class
    }

    /// Python `str(exception)` text.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ReportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

impl std::error::Error for ReportError {}

fn io_error_class(err: &std::io::Error) -> &'static str {
    match err.kind() {
        std::io::ErrorKind::NotFound => "FileNotFoundError",
        std::io::ErrorKind::PermissionDenied => "PermissionError",
        std::io::ErrorKind::IsADirectory => "IsADirectoryError",
        _ => "OSError",
    }
}

/// Render OS file errors (`FileNotFoundError` / `IsADirectoryError`) for report paths.
fn io_error(err: &std::io::Error, path: &str) -> ReportError {
    let (class, text) = match err.kind() {
        std::io::ErrorKind::NotFound => (
            "FileNotFoundError",
            format!("[Errno 2] No such file or directory: '{}'", path),
        ),
        std::io::ErrorKind::PermissionDenied => (
            "PermissionError",
            format!("[Errno 13] Permission denied: '{}'", path),
        ),
        std::io::ErrorKind::IsADirectory => (
            "IsADirectoryError",
            format!("[Errno 21] Is a directory: '{}'", path),
        ),
        _ => ("OSError", format!("{}: '{}'", err, path)),
    };
    ReportError::new(class, text)
}


/// Python `repr(float)`-style shortest round-trip rendering.
///
/// Positional notation when the decimal exponent is within `[-4, 16)`
/// (`24.0`, `0.1`, `1000000000000000.0`), scientific otherwise with an
/// explicit sign and at least two exponent digits (`1e+21`, `1.5e-07`).
pub fn python_repr_f64(x: f64) -> String {
    crate::utils::py_json::py_repr_f64(x)
}

/// Insert the decimal point `precision` digits from the right of `digits`
/// (zero-padding on the left when needed).
fn place_decimal_point(digits: &str, precision: usize) -> String {
    if precision == 0 {
        return digits.to_string();
    }
    if digits.len() > precision {
        let split = digits.len() - precision;
        format!("{}.{}", &digits[..split], &digits[split..])
    } else {
        let mut out = String::from("0.");
        for _ in 0..(precision - digits.len()) {
            out.push('0');
        }
        out.push_str(digits);
        out
    }
}

/// Python f-string fixed-point formatting `{x:.{precision}f}`.
///
/// Rounds the exact decimal expansion of the binary double at `precision`
/// digits with round-half-even, producing byte-identical output to Python
/// (e.g. `0.125 -> "0.12"`, `0.375 -> "0.38"`, `2.675 -> "2.67"`).
pub fn python_format_f64(x: f64, precision: usize) -> String {
    if x.is_nan() {
        return "nan".to_string();
    }
    if x.is_infinite() {
        return if x < 0.0 { "-inf".to_string() } else { "inf".to_string() };
    }
    let neg = x < 0.0 || (x == 0.0 && x.is_sign_negative());
    let a = x.abs();

    let digits: String = if a == 0.0 {
        "0".to_string()
    } else {
        let bits = a.to_bits();
        let biased = ((bits >> 52) & 0x7FF) as i64;
        let frac = bits & ((1u64 << 52) - 1);
        // Represent floating-point value as exact dyadic `M * 2^e2`.
        let (m, e2) = if biased == 0 {
            (frac, -1074i64)
        } else {
            (frac | (1u64 << 52), biased - 1075)
        };
        if e2 >= 0 {
            // Integer value. Exact integer digits when it fits u128; bigger
            // doubles are still exact integers, and Rust's exact fixed
            // formatting of an integer-valued double equals Python's (no
            // rounding is involved).
            if e2 <= 74 {
                format!("{}", (m as u128) << e2)
            } else {
                return with_sign(&format!("{:.*}", precision, a), neg);
            }
        } else {
            let k = (-e2) as u32; // a == M / 2^k
            // Q == a * 10^precision == M * 10^precision / 2^k, exact.
            let ten_pow = 10u128.pow(precision.min(38) as u32);
            if precision > 21 || (m as u128) >= u128::MAX / ten_pow {
                // Outside the u128-safe range (never produced by this module:
                // callers use 2 and 6). Rust's exact fixed formatting agrees
                // with Python outside tie cases.
                return with_sign(&format!("{:.*}", precision, a), neg);
            }
            let q_total = (m as u128) * ten_pow;
            let quotient = if k > 127 {
                // Q / 2^k < 1 and < 0.5 -> rounds down to 0.
                0u128
            } else {
                let divisor = 1u128 << k;
                let q = q_total >> k;
                let rem = q_total & (divisor - 1);
                let double_rem = rem << 1;
                if double_rem > divisor {
                    q + 1
                } else if double_rem == divisor {
                    // Exact tie: round half to even.
                    q + (q & 1)
                } else {
                    q
                }
            };
            format!("{}", quotient)
        }
    };
    with_sign(&place_decimal_point(&digits, precision), neg)
}

fn with_sign(body: &str, neg: bool) -> String {
    if neg {
        format!("-{}", body)
    } else {
        body.to_string()
    }
}

/// Python `str()` of a JSON-decoded value (`str(obj)` semantics).
pub fn python_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        // digit-for-digit, NaN/Infinity markers as `nan`/`inf`/`-inf`.
        Value::Number(n) => crate::utils::py_json::py_repr_number(n),
        Value::String(s) => s.clone(),
        other => python_repr(other),
    }
}

/// Python `repr()` of a JSON-decoded value (best-effort for containers).
pub fn python_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(_) => python_str(v),
        Value::String(s) => python_repr_str(s),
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

/// Python `repr()` of a string: single quotes preferred; double quotes when
/// the string contains `'` but no `"`.
pub fn python_repr_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    let use_double = s.contains('\'') && !s.contains('"');
    let quote = if use_double { '"' } else { '\'' };
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// `urllib.parse.quote(text, safe)` — percent-encode every byte outside the
/// unreserved set (`A-Za-z0-9_.-~`) plus the `safe` characters, UTF-8 first.
pub fn python_urllib_quote(text: &str, safe: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        let is_unreserved = b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'-' || b == b'~';
        let is_safe = safe.bytes().any(|c| c == b);
        if is_unreserved || is_safe {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

/// `json.dumps(value, ensure_ascii=False, separators=(",", ":"))` — compact
/// JSON preserving dict insertion order, with Python's non-finite float
/// literals (`Infinity` / `-Infinity` / `NaN`) and Python `repr` float
/// serialize result dicts through this helper.
pub fn python_json_string(v: &Value) -> String {
    let mut out = String::new();
    python_json_write(v, &mut out);
    out
}

fn python_json_write(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                out.push_str(&i.to_string());
            } else if let Some(u) = n.as_u64() {
                out.push_str(&u.to_string());
            } else if let Some(f) = n.as_f64() {
                out.push_str(&json_float_repr(f));
            } else {
                out.push_str("null");
            }
        }
        Value::String(s) => python_json_write_str(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                python_json_write(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (key, val)) in map.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                python_json_write_str(key, out);
                out.push(':');
                python_json_write(val, out);
            }
            out.push('}');
        }
    }
}

fn python_json_write_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// `json.dumps` float rendering: Python `repr` except non-finite values emit
/// the literals Python itself produces (`Infinity`/`-Infinity`/`NaN`).
fn json_float_repr(f: f64) -> String {
    if f.is_nan() {
        return "NaN".to_string();
    }
    if f.is_infinite() {
        return if f < 0.0 { "-Infinity".to_string() } else { "Infinity".to_string() };
    }
    python_repr_f64(f)
}

fn python_int_from_str(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let cleaned: String = if s.contains('_') {
        if !underscores_between_digits(s) {
            return None;
        }
        s.replace('_', "")
    } else {
        s.to_string()
    };
    cleaned.parse::<i64>().ok()
}

fn python_float_from_str(raw: &str) -> Option<f64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let cleaned: String = if s.contains('_') {
        if !underscores_between_digits(s) {
            return None;
        }
        s.replace('_', "")
    } else {
        s.to_string()
    };
    cleaned.parse::<f64>().ok()
}

/// Python numeric-literal rule: underscores must sit between digits.
fn underscores_between_digits(s: &str) -> bool {
    let chars: Vec<char> = s.chars().collect();
    for (i, c) in chars.iter().enumerate() {
        if *c == '_' {
            let prev_digit = i > 0 && chars[i - 1].is_ascii_digit();
            let next_digit = i + 1 < chars.len() && chars[i + 1].is_ascii_digit();
            if !prev_digit || !next_digit {
                return false;
            }
        }
    }
    true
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

fn basename(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(idx) => trimmed[idx + 1..].to_string(),
        None => trimmed.to_string(),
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

// ---------------------------------------------------------------------------
// Minimal JUnit XML parsing (ElementTree subset).
// ---------------------------------------------------------------------------

/// ElementTree-like element: tag, ordered attributes, `.text` (text before the
/// first child) and ordered children. Attribute values are JSON strings
/// (`Map<String, Value>` — serde_json's map methods exist only for `Value`).
#[derive(Debug, Clone)]
struct XmlElem {
    tag: String,
    attrs: Map<String, Value>,
    text: String,
    children: Vec<XmlElem>,
}

impl XmlElem {
    fn get(&self, name: &str, default: &str) -> String {
        self.attrs
            .get(name)
            .and_then(|v| v.as_str())
            .unwrap_or(default)
            .to_string()
    }

    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.get(name).and_then(|v| v.as_str())
    }

    /// `elem.find(tag)` — first direct child with the given tag.
    fn find(&self, tag: &str) -> Option<&XmlElem> {
        self.children.iter().find(|child| child.tag == tag)
    }

    /// `elem.findall(tag)` — direct children with the given tag.
    fn findall_children(&self, tag: &str) -> Vec<&XmlElem> {
        self.children.iter().filter(|child| child.tag == tag).collect()
    }

    /// `elem.findall("./a/b")` — relative path of child tags.
    fn findall_path(&self, path: &str) -> Vec<&XmlElem> {
        let mut current: Vec<&XmlElem> = Vec::new();
        for comp in path.split('/') {
            if comp.is_empty() || comp == "." {
                continue;
            }
            if current.is_empty() {
                current = self.findall_children(comp);
            } else {
                let mut next = Vec::new();
                for elem in current {
                    next.extend(elem.findall_children(comp));
                }
                current = next;
            }
        }
        current
    }

    /// `root.iter(tag)` — depth-first pre-order over the element and all
    /// descendants with the given tag (document order, self-inclusive).
    fn iter_tag<'a>(&'a self, tag: &str, out: &mut Vec<&'a XmlElem>) {
        if self.tag == tag {
            out.push(self);
        }
        for child in &self.children {
            child.iter_tag(tag, out);
        }
    }
}

fn xml_parse_error(message: impl Into<String>) -> ReportError {
    ReportError::new("ParseError", message)
}

fn is_forbidden_raw_char(c: char) -> bool {
    matches!(c, '\u{00}'..='\u{08}' | '\u{0B}' | '\u{0C}' | '\u{0E}'..='\u{1F}' | '\u{FFFE}' | '\u{FFFF}')
}

fn is_forbidden_char_ref(code: u64) -> bool {
    code > 0x10FFFF
        || matches!(code, 0x00..=0x08 | 0x0B | 0x0C | 0x0E..=0x1F | 0xD800..=0xDFFF | 0xFFFE..=0xFFFF)
}

fn line_column(raw: &[char], pos: usize) -> (usize, usize) {
    let mut line = 1usize;
    let mut line_start = 0usize;
    for (index, c) in raw.iter().take(pos).enumerate() {
        if *c == '\n' {
            line += 1;
            line_start = index + 1;
        }
    }
    (line, pos - line_start)
}

fn xml_parse_error_at(raw: &[char], pos: usize, message: impl Into<String>) -> ReportError {
    let (line, column) = line_column(raw, pos);
    ReportError::new("ParseError", format!("{}: line {}, column {}", message.into(), line, column))
}

fn not_well_formed_at(raw: &[char], pos: usize) -> ReportError {
    xml_parse_error_at(raw, pos, "not well-formed (invalid token)")
}

/// Decode an XML entity reference; `amp_pos` is the index of the leading `&`
/// (RICN error position) and `pos` points at the characters after `&`.
fn decode_entity(raw: &[char], amp_pos: usize, pos: &mut usize) -> Result<char, ReportError> {
    if *pos >= raw.len() {
        return Err(xml_parse_error("error parsing entity reference"));
    }
    if raw[*pos] == '#' {
        *pos += 1;
        let hex = *pos < raw.len() && (raw[*pos] == 'x' || raw[*pos] == 'X');
        if hex {
            *pos += 1;
        }
        let start = *pos;
        while *pos < raw.len() && raw[*pos].is_ascii_hexdigit() {
            *pos += 1;
        }
        if *pos < raw.len() && is_forbidden_raw_char(raw[*pos]) {
            return Err(not_well_formed_at(raw, *pos));
        }
        if *pos == start || *pos >= raw.len() || raw[*pos] != ';' {
            return Err(xml_parse_error("error parsing entity reference"));
        }
        let digits: String = raw[start..*pos].iter().collect();
        *pos += 1;
        let code = if hex {
            u64::from_str_radix(&digits, 16)
        } else {
            u64::from_str_radix(&digits, 10)
        };
        match code {
            Ok(code) if is_forbidden_char_ref(code) => {
                Err(xml_parse_error_at(raw, amp_pos, "reference to invalid character number"))
            }
            Ok(code) => match char::from_u32(code as u32) {
                Some(decoded) => Ok(decoded),
                None => Err(xml_parse_error_at(raw, amp_pos, "reference to invalid character number")),
            },
            Err(_) => Err(xml_parse_error_at(raw, amp_pos, "reference to invalid character number")),
        }
    } else {
        let start = *pos;
        while *pos < raw.len() && raw[*pos].is_ascii_alphabetic() {
            *pos += 1;
        }
        // A forbidden code point where the entity name / `;` is expected wins
        // over the entity-syntax error (measured: `&a\x00b;`, `&\x0B;`).
        if *pos < raw.len() && is_forbidden_raw_char(raw[*pos]) {
            return Err(not_well_formed_at(raw, *pos));
        }
        if *pos == start || *pos >= raw.len() || raw[*pos] != ';' {
            return Err(xml_parse_error("error parsing entity reference"));
        }
        let name: String = raw[start..*pos].iter().collect();
        *pos += 1;
        match name.as_str() {
            "amp" => Ok('&'),
            "lt" => Ok('<'),
            "gt" => Ok('>'),
            "apos" => Ok('\''),
            "quot" => Ok('"'),
            _ => Err(xml_parse_error(format!("undefined entity {}", name))),
        }
    }
}

/// Scan element/attribute character data up to (not consuming) `terminator`,
/// decoding entities. When `attribute` is true, literal tabs and newlines
/// normalize to spaces (XML attribute-value normalization) while character
/// references are preserved as their codepoints.
fn scan_text(raw: &[char], pos: &mut usize, terminator: char, attribute: bool) -> Result<String, ReportError> {
    let mut out = String::new();
    while *pos < raw.len() {
        let c = raw[*pos];
        if c == terminator {
            return Ok(out);
        }
        if c == '&' {
            let amp_pos = *pos;
            *pos += 1;
            out.push(decode_entity(raw, amp_pos, pos)?);
            continue;
        }
        if attribute && c == '<' {
            return Err(xml_parse_error("not well-formed (invalid token)"));
        }
        // Reject forbidden XML code points as characters are scanned.
        if is_forbidden_raw_char(c) {
            return Err(not_well_formed_at(raw, *pos));
        }
        if attribute && (c == '\n' || c == '\t') {
            out.push(' ');
        } else {
            out.push(c);
        }
        *pos += 1;
    }
    Err(xml_parse_error("unclosed token"))
}

fn is_name_start(c: char) -> bool {
    c.is_alphabetic() || c == '_' || c == ':'
}

fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == ':' || c == '.' || c == '-'
}

fn scan_name(raw: &[char], pos: &mut usize) -> Result<String, ReportError> {
    if *pos >= raw.len() {
        return Err(xml_parse_error("not well-formed (invalid token)"));
    }
    // A forbidden code point where a name should start is reported at its own
    // position before name-start validity (measured: `<\u{0000}a/>` -> column 1).
    if is_forbidden_raw_char(raw[*pos]) {
        return Err(not_well_formed_at(raw, *pos));
    }
    if !is_name_start(raw[*pos]) {
        return Err(xml_parse_error("not well-formed (invalid token)"));
    }
    let start = *pos;
    while *pos < raw.len() && is_name_char(raw[*pos]) {
        *pos += 1;
    }
    // Forbidden code point right after the name (measured: `<a\u{0001}b/>` ->
    // column 2, `<r a\u{0000}b="1"/>` -> column 4).
    if *pos < raw.len() && is_forbidden_raw_char(raw[*pos]) {
        return Err(not_well_formed_at(raw, *pos));
    }
    Ok(raw[start..*pos].iter().collect())
}

/// Skip whitespace, comments, processing instructions and `<!...>`
/// declarations (DOCTYPE honored including a bracketed internal subset).
fn skip_misc(raw: &[char], pos: &mut usize) -> Result<(), ReportError> {
    while *pos < raw.len() {
        let c = raw[*pos];
        if c.is_whitespace() {
            *pos += 1;
        } else if c == '<' && *pos + 3 < raw.len() && raw[*pos + 1] == '!' && raw[*pos + 2] == '-' && raw[*pos + 3] == '-' {
            *pos += 4;
            loop {
                if *pos + 2 < raw.len() && raw[*pos] == '-' && raw[*pos + 1] == '-' && raw[*pos + 2] == '>' {
                    *pos += 3;
                    break;
                }
                if *pos >= raw.len() {
                    return Err(xml_parse_error("unclosed token"));
                }
                if is_forbidden_raw_char(raw[*pos]) {
                    return Err(not_well_formed_at(raw, *pos));
                }
                *pos += 1;
            }
        } else if c == '<' && *pos + 1 < raw.len() && raw[*pos + 1] == '?' {
            *pos += 2;
            loop {
                if *pos + 1 < raw.len() && raw[*pos] == '?' && raw[*pos + 1] == '>' {
                    *pos += 2;
                    break;
                }
                if *pos >= raw.len() {
                    return Err(xml_parse_error("unclosed token"));
                }
                if is_forbidden_raw_char(raw[*pos]) {
                    return Err(not_well_formed_at(raw, *pos));
                }
                *pos += 1;
            }
        } else if c == '<' && *pos + 1 < raw.len() && raw[*pos + 1] == '!' {
            *pos += 2;
            let mut brackets = 0i64;
            loop {
                if *pos >= raw.len() {
                    return Err(xml_parse_error("unclosed token"));
                }
                if is_forbidden_raw_char(raw[*pos]) {
                    return Err(not_well_formed_at(raw, *pos));
                }
                match raw[*pos] {
                    '[' => {
                        brackets += 1;
                        *pos += 1;
                    }
                    ']' => {
                        brackets -= 1;
                        *pos += 1;
                    }
                    '>' if brackets <= 0 => {
                        *pos += 1;
                        break;
                    }
                    _ => *pos += 1,
                }
            }
        } else {
            break;
        }
    }
    Ok(())
}

fn is_cdata_open(raw: &[char]) -> bool {
    raw.len() > 8
        && raw[1] == '!'
        && raw[2] == '['
        && raw[3] == 'C'
        && raw[4] == 'D'
        && raw[5] == 'A'
        && raw[6] == 'T'
        && raw[7] == 'A'
        && raw[8] == '['
}

/// Parse a complete XML document into its root element.
fn parse_xml_document(source: &str) -> Result<XmlElem, ReportError> {
    // A leading UTF-8 BOM is consumed by the upstream parser's encoding
    // detection; strip one before scanning.
    let bom_stripped = source.strip_prefix('\u{FEFF}').unwrap_or(source);
    // XML 2.11 line-end normalization applies to the whole document entity
    // before parsing (character references keep their codepoints).
    let normalized = bom_stripped.replace("\r\n", "\n").replace('\r', "\n");
    let raw: Vec<char> = normalized.chars().collect();
    let mut pos = 0usize;

    let mut stack: Vec<XmlElem> = Vec::new();
    let mut root: Option<XmlElem> = None;

    skip_misc(&raw, &mut pos)?;

    while pos < raw.len() {
        if raw[pos] != '<' {
            // Character data inside the current element.
            if stack.is_empty() {
                // Outside the root, only whitespace (trailing Misc) is legal.
                let mut probe = pos;
                while probe < raw.len() && raw[probe].is_whitespace() {
                    probe += 1;
                }
                if probe == pos {
                    return Err(xml_parse_error("junk after document element"));
                }
                pos = probe;
                continue;
            }
            let text = scan_text(&raw, &mut pos, '<', false)?;
            if let Some(top) = stack.last_mut() {
                if top.children.is_empty() {
                    top.text.push_str(&text);
                }
                // Text after the first child is `.tail` — ignored like ET.
            }
            continue;
        }
        if raw.len() > pos + 1 && raw[pos + 1] == '/' {
            // Close tag.
            pos += 2;
            let name = scan_name(&raw, &mut pos)?;
            while pos < raw.len() && raw[pos].is_whitespace() && !is_forbidden_raw_char(raw[pos]) {
                pos += 1;
            }
            if pos >= raw.len() {
                return Err(xml_parse_error("expected '>'"));
            }
            if is_forbidden_raw_char(raw[pos]) {
                return Err(not_well_formed_at(&raw, pos));
            }
            if raw[pos] != '>' {
                return Err(xml_parse_error("expected '>'"));
            }
            pos += 1;
            let open = match stack.pop() {
                Some(open) => open,
                None => return Err(xml_parse_error("mismatched tag")),
            };
            if open.tag != name {
                return Err(xml_parse_error("mismatched tag"));
            }
            match stack.last_mut() {
                Some(parent) => parent.children.push(open),
                None => {
                    if root.is_some() {
                        return Err(xml_parse_error("junk after document element"));
                    }
                    root = Some(open);
                }
            }
            continue;
        }
        if is_cdata_open(&raw[pos..]) {
            pos += 9;
            let mut text = String::new();
            loop {
                if pos + 2 < raw.len() && raw[pos] == ']' && raw[pos + 1] == ']' && raw[pos + 2] == '>' {
                    pos += 3;
                    break;
                }
                if pos >= raw.len() {
                    return Err(xml_parse_error("unclosed token"));
                }
                if is_forbidden_raw_char(raw[pos]) {
                    return Err(not_well_formed_at(&raw, pos));
                }
                text.push(raw[pos]);
                pos += 1;
            }
            match stack.last_mut() {
                Some(top) => {
                    if top.children.is_empty() {
                        top.text.push_str(&text);
                    }
                }
                None => return Err(xml_parse_error("junk after document element")),
            }
            continue;
        }
        if raw.len() > pos + 1 && (raw[pos + 1] == '!' || raw[pos + 1] == '?') {
            skip_misc(&raw, &mut pos)?;
            continue;
        }
        // Open or self-closing element.
        pos += 1;
        let tag = scan_name(&raw, &mut pos)?;
        let mut attrs: Map<String, Value> = Map::new();
        let mut self_closing = false;
        loop {
            while pos < raw.len() && raw[pos].is_whitespace() && !is_forbidden_raw_char(raw[pos]) {
                pos += 1;
            }
            if pos >= raw.len() {
                return Err(xml_parse_error("unclosed token"));
            }
            if raw[pos] == '>' {
                pos += 1;
                break;
            }
            if raw[pos] == '/' {
                pos += 1;
                if pos >= raw.len() || raw[pos] != '>' {
                    return Err(xml_parse_error("expected '>'"));
                }
                pos += 1;
                self_closing = true;
                break;
            }
            let attr_name = scan_name(&raw, &mut pos)?;
            while pos < raw.len() && raw[pos].is_whitespace() && !is_forbidden_raw_char(raw[pos]) {
                pos += 1;
            }
            if pos >= raw.len() {
                return Err(xml_parse_error("expected '='"));
            }
            if is_forbidden_raw_char(raw[pos]) {
                return Err(not_well_formed_at(&raw, pos));
            }
            if raw[pos] != '=' {
                return Err(xml_parse_error("expected '='"));
            }
            pos += 1;
            while pos < raw.len() && raw[pos].is_whitespace() && !is_forbidden_raw_char(raw[pos]) {
                pos += 1;
            }
            if pos >= raw.len() {
                return Err(xml_parse_error("not well-formed (invalid token)"));
            }
            if is_forbidden_raw_char(raw[pos]) {
                return Err(not_well_formed_at(&raw, pos));
            }
            if raw[pos] != '"' && raw[pos] != '\'' {
                return Err(xml_parse_error("not well-formed (invalid token)"));
            }
            let quote = raw[pos];
            pos += 1;
            let value = scan_text(&raw, &mut pos, quote, true)?;
            pos += 1; // closing quote
            if attrs.contains_key(&attr_name) {
                return Err(xml_parse_error(format!("attribute {} redefined", attr_name)));
            }
            attrs.insert(attr_name, json!(value));
        }
        let elem = XmlElem { tag, attrs, text: String::new(), children: Vec::new() };
        if self_closing {
            match stack.last_mut() {
                Some(parent) => parent.children.push(elem),
                None => {
                    if root.is_some() {
                        return Err(xml_parse_error("junk after document element"));
                    }
                    root = Some(elem);
                }
            }
        } else {
            stack.push(elem);
        }
    }

    if !stack.is_empty() {
        return Err(xml_parse_error("no element found"));
    }
    match root {
        Some(root) => Ok(root),
        None => Err(xml_parse_error("no element found")),
    }
}

// ---------------------------------------------------------------------------
// Upstream private helpers (1:1 ports).
// ---------------------------------------------------------------------------

/// Best-effort integer conversion, returning `default` on failure.
fn _to_int(raw: Option<&str>, default: i64) -> i64 {
    match raw {
        Some(s) if !s.is_empty() => python_int_from_str(s).unwrap_or(default),
        _ => default,
    }
}

/// Best-effort float conversion, returning `None` on failure.
fn _to_float(raw: Option<&str>) -> Option<f64> {
    match raw {
        Some(s) if !s.is_empty() => python_float_from_str(s),
        _ => None,
    }
}

/// Duration in seconds, clamped to 0.0 unless a positive, finite number.
///
/// Negative, NaN or infinite junit `time` attributes are junk data; rendering
/// them verbatim would produce "- Duration: -5.00s", "nan" or "infs" in the
/// report.
fn _safe_duration(raw: Option<&str>) -> f64 {
    match _to_float(raw) {
        Some(v) if v.is_finite() && v > 0.0 => v,
        _ => 0.0,
    }
}

/// Make arbitrary text safe inside a markdown table cell.
pub fn _escape_cell(text: &str) -> String {
    text.replace('|', "\\|")
        .replace("\r\n", " ")
        .replace('\r', " ")
        .replace('\n', " ")
}

/// Pick a backtick fence that cannot be broken by the fenced content:
/// one longer than the longest backtick run inside the content (minimum 3).
fn _code_fence(content: &str) -> String {
    let longest_run = match Regex::new("`+") {
        Ok(re) => re.find_iter(content).map(|m| m.as_str().len()).max().unwrap_or(0),
        Err(_) => 0,
    };
    "`".repeat(3.max(longest_run + 1))
}

/// Format a cost value, or a placeholder when the provider did not report one.
pub fn _format_cost(value: Option<f64>) -> String {
    match value {
        Some(v) if v != 0.0 && v.is_finite() => python_format_f64(v, 6)
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string(),
        _ => NO_METRIC_LABEL.to_string(),
    }
}

/// Format a token count, or a placeholder when the provider did not report
/// one. Junk junit properties ("nan", "inf") fall back to the missing-metric
/// placeholder instead of aborting the report.
pub fn _format_tokens(value: Option<f64>) -> String {
    match value {
        Some(v) if v != 0.0 && v.is_finite() => python_int_f64_trunc(v),
        _ => NO_METRIC_LABEL.to_string(),
    }
}

/// Python `str(int(value))` for a finite float (truncation toward zero),
/// supporting magnitudes beyond i64 via exact decimal digits.
fn python_int_f64_trunc(value: f64) -> String {
    let t = value.trunc();
    if t.abs() < 9.0e18 {
        let as_int = t as i128;
        as_int.to_string()
    } else {
        // |t| beyond i64: emit the exact integer digits of the float.
        let bits = t.abs().to_bits();
        let biased = ((bits >> 52) & 0x7FF) as i64;
        let frac = bits & ((1u64 << 52) - 1);
        let (m, e2) = if biased == 0 {
            (frac, -1074i64)
        } else {
            (frac | (1u64 << 52), biased - 1075)
        };
        let digits = big_decimal_of(m, e2.max(0) as u64);
        if t < 0.0 {
            format!("-{}", digits)
        } else {
            digits
        }
    }
}

/// Exact decimal digits of `m * 2^e2` (repeated doubling on decimal digits).
fn big_decimal_of(m: u64, e2: u64) -> String {
    let mut digits: Vec<u8> = Vec::new();
    let mut n = m;
    if n == 0 {
        digits.push(0);
    } else {
        while n > 0 {
            digits.push((n % 10) as u8);
            n /= 10;
        }
        digits.reverse();
    }
    for _ in 0..e2 {
        let mut carry = 0u8;
        for d in digits.iter_mut().rev() {
            let v = *d * 2 + carry;
            *d = v % 10;
            carry = v / 10;
        }
        while carry > 0 {
            digits.insert(0, carry % 10);
            carry /= 10;
        }
    }
    digits.iter().map(|d| (b'0' + d) as char).collect()
}

/// Combine the message attribute and body text of a `<failure>`/`<error>`.
fn _result_message(result_elem: &XmlElem) -> String {
    let mut message = result_elem.get("message", "").trim().to_string();
    let body = result_elem.text.trim().to_string();
    if !body.is_empty() && body != message {
        message = if message.is_empty() { body } else { format!("{}\n\n{}", message, body) };
    }
    message
}

/// Extract the case cost from flattened cost properties ending in `.total_cost`.
fn _extract_case_cost(properties: &Map<String, Value>) -> Option<f64> {
    let preferred = "usage_including_cached_inference.total_cost";
    let mut candidate_keys: Vec<String> = Vec::new();
    if properties.contains_key(preferred) {
        candidate_keys.push(preferred.to_string());
    }
    for key in properties.keys() {
        if key.ends_with(".total_cost") && key != preferred {
            candidate_keys.push(key.clone());
        }
    }
    if properties.contains_key("total_cost") {
        candidate_keys.push("total_cost".to_string());
    }
    for key in candidate_keys {
        if let Some(value) = _to_float(properties.get(&key).and_then(|v| v.as_str())) {
            return Some(value);
        }
    }
    None
}

/// Parse a single `<testcase>` element into a report-friendly dict.
fn _parse_case(case_elem: &XmlElem) -> Value {
    let mut status = "passed";
    let mut failure_message = String::new();
    let failure_elem = case_elem.find("failure");
    let error_elem = case_elem.find("error");
    if let Some(elem) = failure_elem {
        status = "failed";
        failure_message = _result_message(elem);
    } else if let Some(elem) = error_elem {
        status = "error";
        failure_message = _result_message(elem);
    }

    let mut properties: Map<String, Value> = Map::new();
    for prop_elem in case_elem.findall_path("./properties/property") {
        let prop_name = prop_elem.get("name", "");
        if !prop_name.is_empty() {
            properties.insert(prop_name, json!(prop_elem.get("value", "")));
        }
    }

    let system_out_parts: Vec<String> = case_elem
        .findall_children("system-out")
        .iter()
        .map(|elem| elem.text.clone())
        .collect();
    let system_out = system_out_parts.join("\n");
    let mut final_response = String::new();
    if let Ok(re) = Regex::new(_FINAL_RESPONSE_RE) {
        if let Some(caps) = re.captures(&system_out) {
            if let Some(m) = caps.get(1) {
                final_response = m.as_str().trim().to_string();
            }
        }
    }

    let cost = _extract_case_cost(&properties);
    let time = _safe_duration(case_elem.attr("time"));
    let mut case = Map::new();
    case.insert("name".to_string(), json!(case_elem.get("name", "")));
    case.insert("feature".to_string(), json!(case_elem.get("classname", "")));
    case.insert("status".to_string(), json!(status));
    case.insert("time".to_string(), number_or_null(time).unwrap_or(Value::Null));
    case.insert("failure_message".to_string(), json!(failure_message));
    case.insert("final_response".to_string(), json!(final_response));
    case.insert("properties".to_string(), Value::Object(properties));
    case.insert(
        "cost".to_string(),
        cost.and_then(number_or_null).unwrap_or(Value::Null),
    );
    Value::Object(case)
}

fn number_or_null(value: f64) -> Option<Value> {
    Some(Value::Number(crate::utils::py_json::number_from_f64_py(
        value,
    )))
}

/// Merge a suite property across merged suites, summing numeric values.
fn _merge_suite_property(existing: &mut Map<String, Value>, name: &str, value: &str) {
    if !existing.contains_key(name) {
        existing.insert(name.to_string(), json!(value));
        return;
    }
    let old_raw = existing.get(name).and_then(|v| v.as_str()).map(|s| s.to_string());
    let old_value = old_raw.as_deref().and_then(|s| _to_float(Some(s)));
    let new_value = _to_float(Some(value));
    match (old_value, new_value) {
        (Some(o), Some(n)) => {
            // Upstream stores `str(old_value + new_value)` — a STRING.
            existing.insert(name.to_string(), json!(python_repr_f64(o + n)));
        }
        _ => {
            existing.insert(name.to_string(), json!(value));
        }
    }
}

/// Sort cases with errors first, then failures, then passes, each by name.
fn _sorted_cases(cases: &[Value]) -> Vec<Value> {
    let mut sorted: Vec<Value> = cases.to_vec();
    sorted.sort_by(|a, b| {
        let rank_a = status_sort_rank(a.get("status").and_then(|v| v.as_str()).unwrap_or(""));
        let rank_b = status_sort_rank(b.get("status").and_then(|v| v.as_str()).unwrap_or(""));
        let name_a = a.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let name_b = b.get("name").and_then(|v| v.as_str()).unwrap_or("");
        (rank_a, name_a).cmp(&(rank_b, name_b))
    });
    sorted
}

/// Collect (label, path) evidence rows that actually have a value.
fn _evidence_rows(properties: &Map<String, Value>) -> Vec<(String, String)> {
    let mut rows = Vec::new();
    for (label, prop_name) in EVIDENCE_PROPERTIES.iter() {
        let value = properties
            .get(*prop_name)
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if !value.is_empty() {
            rows.push((label.to_string(), value));
        }
    }
    rows
}

/// Python truthiness of plain string fields (`if suite["timestamp"]:`).
fn truthy_str(s: &str) -> bool {
    !s.is_empty()
}

/// Parse a (merged) JUnit XML run result into a structured dict.
///
/// Returns a dict with `run_id`, `xml_path`, a `suite` summary (name, tests,
/// failures, errors, time, total_cost, total_tokens, timestamp, properties)
/// and a `cases` list with per-scenario details, in upstream insertion order.
pub fn parse_run_results(junit_xml_path: &str) -> Result<Value, ReportError> {
    let source = std::fs::read_to_string(junit_xml_path)
        .map_err(|err| io_error(&err, junit_xml_path))?;
    let root = parse_xml_document(&source)?;

    let mut suite: Map<String, Value> = Map::new();
    suite.insert("name".to_string(), json!(""));
    suite.insert("tests".to_string(), json!(0));
    suite.insert("failures".to_string(), json!(0));
    suite.insert("errors".to_string(), json!(0));
    suite.insert("time".to_string(), json!(0.0));
    suite.insert("timestamp".to_string(), json!(""));
    suite.insert("properties".to_string(), json!({}));
    suite.insert("total_cost".to_string(), Value::Null);
    suite.insert("total_tokens".to_string(), Value::Null);

    let mut cases: Vec<Value> = Vec::new();
    let mut suite_time = 0.0f64;

    let mut suite_elems: Vec<&XmlElem> = Vec::new();
    root.iter_tag("testsuite", &mut suite_elems);
    for suite_elem in suite_elems {
        let name = suite_elem.get("name", "");
        let current_name = suite.get("name").and_then(|v| v.as_str()).unwrap_or("");
        if !truthy_str(current_name) {
            suite.insert("name".to_string(), json!(name));
        }
        let timestamp = suite_elem.get("timestamp", "");
        let current_ts = suite.get("timestamp").and_then(|v| v.as_str()).unwrap_or("");
        if !truthy_str(current_ts) {
            suite.insert("timestamp".to_string(), json!(timestamp));
        }
        let tests = suite.get("tests").and_then(|v| v.as_i64()).unwrap_or(0);
        suite.insert(
            "tests".to_string(),
            json!(tests + _to_int(suite_elem.attr("tests"), 0)),
        );
        let failures = suite.get("failures").and_then(|v| v.as_i64()).unwrap_or(0);
        suite.insert(
            "failures".to_string(),
            json!(failures + _to_int(suite_elem.attr("failures"), 0)),
        );
        let errors = suite.get("errors").and_then(|v| v.as_i64()).unwrap_or(0);
        suite.insert(
            "errors".to_string(),
            json!(errors + _to_int(suite_elem.attr("errors"), 0)),
        );
        suite_time += _safe_duration(suite_elem.attr("time"));
        suite.insert(
            "time".to_string(),
            number_or_null(suite_time).unwrap_or(Value::Null),
        );

        if let Some(props) = suite.get_mut("properties").and_then(|v| v.as_object_mut()) {
            for prop_elem in suite_elem.findall_path("./properties/property") {
                let prop_name = prop_elem.get("name", "");
                if !prop_name.is_empty() {
                    _merge_suite_property(props, &prop_name, &prop_elem.get("value", ""));
                }
            }
        }

        for case_elem in suite_elem.findall_children("testcase") {
            cases.push(_parse_case(case_elem));
        }
    }

    let props_map: Map<String, Value> = suite
        .get("properties")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let total_cost = _to_float(props_map.get("total_execution_cost").and_then(|v| v.as_str()));
    let total_tokens = _to_float(props_map.get("total_token_used").and_then(|v| v.as_str()));
    suite.insert(
        "total_cost".to_string(),
        total_cost.and_then(number_or_null).unwrap_or(Value::Null),
    );
    suite.insert(
        "total_tokens".to_string(),
        total_tokens.and_then(number_or_null).unwrap_or(Value::Null),
    );

    let run_id = basename(&dirname(&abspath(junit_xml_path)));

    let mut out = Map::new();
    out.insert("run_id".to_string(), json!(run_id));
    out.insert("xml_path".to_string(), json!(junit_xml_path));
    out.insert("suite".to_string(), Value::Object(suite));
    out.insert("cases".to_string(), Value::Array(cases));
    Ok(Value::Object(out))
}

pub fn parse_run_results_value(path: &str) -> Result<Value, ReportError> {
    parse_run_results(path)
}

/// Generate a markdown report from a merged JUnit XML run result.
///
/// * `output_path` — where to write the report; defaults to
///   `Hercules_Test_Report.md` next to the XML file.
/// * `run_meta` — extra run metadata rendered as key/value header lines.
///
/// Returns the generated markdown text.
pub fn generate_markdown_report(
    junit_xml_path: &str,
    output_path: Option<&str>,
    run_meta: Option<&Value>,
) -> Result<String, ReportError> {
    let data = parse_run_results(junit_xml_path)?;
    let suite = data.get("suite").cloned().unwrap_or(json!({}));
    let suite_map = suite.as_object().cloned().unwrap_or_default();
    let cases: Vec<Value> = data
        .get("cases")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let tests = suite_map.get("tests").and_then(|v| v.as_i64()).unwrap_or(0);
    let failures = suite_map.get("failures").and_then(|v| v.as_i64()).unwrap_or(0);
    let errors = suite_map.get("errors").and_then(|v| v.as_i64()).unwrap_or(0);
    let suite_time = suite_map.get("time").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let total_cost = suite_map.get("total_cost").and_then(|v| v.as_f64());
    let total_tokens = suite_map.get("total_tokens").and_then(|v| v.as_f64());
    let timestamp = suite_map.get("timestamp").and_then(|v| v.as_str()).unwrap_or("");

    let passed = (tests - failures - errors).max(0);
    let overall_status = if errors != 0 {
        "ERRORS ⚠"
    } else if failures != 0 {
        "FAILED ❌"
    } else {
        "PASSED ✅"
    };

    let run_id = data.get("run_id").and_then(|v| v.as_str()).unwrap_or("");

    let mut lines: Vec<String> = Vec::new();
    lines.push("# Hercules Test Report".to_string());
    lines.push(String::new());
    lines.push(format!("- Run ID: {}", _escape_cell(run_id)));
    if truthy_str(timestamp) {
        lines.push(format!("- Timestamp: {}", _escape_cell(timestamp)));
    }
    if let Some(Value::Object(meta)) = run_meta {
        for (key, value) in meta.iter() {
            lines.push(format!("- {}: {}", _escape_cell(key), _escape_cell(&python_str(value))));
        }
    }

    lines.push(String::new());
    lines.push("## Summary".to_string());
    lines.push(String::new());
    lines.push(format!("Overall status: {}", overall_status));
    lines.push(String::new());
    lines.push(format!("- Total tests: {}", tests));
    lines.push(format!("- Passed: {}", passed));
    lines.push(format!("- Failed: {}", failures));
    lines.push(format!("- Errors: {}", errors));
    lines.push(format!("- Duration: {}s", python_format_f64(suite_time, 2)));
    lines.push(format!("- Total cost: {}", _format_cost(total_cost)));
    lines.push(format!("- Total tokens: {}", _format_tokens(total_tokens)));

    lines.push(String::new());
    lines.push("## Results".to_string());
    lines.push(String::new());
    if !cases.is_empty() {
        lines.push("| Status | Scenario | Feature | Duration (s) | Cost |".to_string());
        lines.push("| --- | --- | --- | --- | --- |".to_string());
        for case in _sorted_cases(&cases) {
            let status = case.get("status").and_then(|v| v.as_str()).unwrap_or("");
            let name = case.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let feature = case.get("feature").and_then(|v| v.as_str()).unwrap_or("");
            let time = case.get("time").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let cost = case.get("cost").and_then(|v| v.as_f64());
            let emoji = status_emoji(status).unwrap_or(status);
            lines.push(format!(
                "| {} | {} | {} | {} | {} |",
                emoji,
                _escape_cell(name),
                _escape_cell(feature),
                python_format_f64(time, 2),
                _format_cost(cost)
            ));
        }
    } else {
        lines.push("No scenarios recorded in this run.".to_string());
    }

    lines.push(String::new());
    lines.push("## Failures".to_string());
    lines.push(String::new());
    let failed_cases: Vec<Value> = cases
        .iter()
        .filter(|case| {
            matches!(
                case.get("status").and_then(|v| v.as_str()),
                Some("failed") | Some("error")
            )
        })
        .cloned()
        .collect();
    if failed_cases.is_empty() {
        lines.push("No failures recorded for this run.".to_string());
    }
    for case in _sorted_cases(&failed_cases) {
        let name = case.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let feature = case.get("feature").and_then(|v| v.as_str()).unwrap_or("");
        let status = case.get("status").and_then(|v| v.as_str()).unwrap_or("");
        let failure_message = case.get("failure_message").and_then(|v| v.as_str()).unwrap_or("");
        let final_response = case.get("final_response").and_then(|v| v.as_str()).unwrap_or("");
        let case_props = case
            .get("properties")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();

        lines.push(String::new());
        lines.push(format!("### {}", _escape_cell(name)));
        lines.push(String::new());
        lines.push(format!("- Feature: {}", _escape_cell(feature)));
        lines.push(format!("- Status: {}", status));
        if !failure_message.is_empty() {
            lines.push(String::new());
            lines.push("**Failure message:**".to_string());
            lines.push(String::new());
            let fence = _code_fence(failure_message);
            lines.push(fence.clone());
            lines.push(failure_message.to_string());
            lines.push(fence);
        }
        if !final_response.is_empty() {
            lines.push(String::new());
            lines.push(format!("**Final response:** {}", _escape_cell(final_response)));
        }
        let evidence = _evidence_rows(&case_props);
        if !evidence.is_empty() {
            lines.push(String::new());
            lines.push("**Evidence:**".to_string());
            lines.push(String::new());
            lines.push("| Evidence | Path |".to_string());
            lines.push("| --- | --- |".to_string());
            for (label, path) in evidence {
                // Quote and absolutize the destination (spaces/parens break raw
                // markdown links; relative paths make invalid file:// URLs) while
                // keeping the raw value as the visible label.
                let display = _escape_cell(&path);
                let destination = python_urllib_quote(&abspath(&path), "/:");
                lines.push(format!("| {} | [{}](file://{}) |", label, display, destination));
            }
        }
    }

    lines.push(String::new());
    lines.push("## Coverage notes".to_string());
    lines.push(String::new());
    let mut features: BTreeSet<&str> = BTreeSet::new();
    for case in &cases {
        if let Some(f) = case.get("feature").and_then(|v| v.as_str()) {
            if !f.is_empty() {
                features.insert(f);
            }
        }
    }
    if !features.is_empty() {
        lines.push("Distinct features exercised in this run:".to_string());
        lines.push(String::new());
        for feature in &features {
            lines.push(format!("- {}", _escape_cell(feature)));
        }
    } else {
        lines.push("No feature information available in this run.".to_string());
    }
    lines.push(String::new());

    let mut report_text = lines.join("\n");
    while report_text.ends_with('\n') {
        report_text.pop();
    }
    report_text.push('\n');

    let output_path_owned = match output_path {
        Some(p) => p.to_string(),
        None => path_join(&dirname(&abspath(junit_xml_path)), REPORT_FILE_NAME),
    };
    let out_parent = dirname(&abspath(&output_path_owned));
    if !out_parent.is_empty() {
        std::fs::create_dir_all(&out_parent)
            .map_err(|err| ReportError::new(io_error_class(&err), format!("{}", err)))?;
    }
    let mut handle = std::fs::File::create(&output_path_owned)
        .map_err(|err| ReportError::new(io_error_class(&err), format!("{}", err)))?;
    handle
        .write_all(report_text.as_bytes())
        .map_err(|err| ReportError::new(io_error_class(&err), format!("{}", err)))?;
    log_info!("Markdown report written to: {}", output_path_owned);

    Ok(report_text)
}

/// Generate a Markdown report from `run_meta`, validating that `run_meta` is a
/// JSON object before performing any I/O.
pub fn ensure_run_meta_object(run_meta: Option<&Value>) -> Result<(), ReportError> {
    match run_meta {
        None => Ok(()),
        Some(meta) if meta.is_object() => Ok(()),
        Some(_) => Err(ReportError::new("TypeError", "run meta must be an object")),
    }
}

pub fn generate_markdown_report_value(path: &str, run_meta: Option<&Value>) -> Result<String, ReportError> {
    ensure_run_meta_object(run_meta)?;
    generate_markdown_report(path, None, run_meta)
}

/// Generate a markdown report for the most recent run under a project root.
///
/// Scans `<root>/output/*/*_result.xml` (the upstream `glob.glob` pattern;
/// `*` never matches dotfile entries), newest file first with the path as the
/// deterministic mtime tiebreaker. Returns the report path, or `None` when no
/// parseable runs exist. One malformed result file degrades to the newest
/// parseable run (upstream catches `ET.ParseError` only — other errors
/// propagate).
pub fn generate_latest_report(project_source_root: &str) -> Result<Option<String>, ReportError> {
    let output_dir = path_join(project_source_root, "output");
    let mut candidates: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&output_dir) {
        let mut names: Vec<String> = entries
            .filter_map(|entry| entry.ok())
            .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        for name in names {
            let dir_path = path_join(&output_dir, &name);
            let is_dir = std::fs::metadata(&dir_path).map(|m| m.is_dir()).unwrap_or(false);
            if !is_dir {
                continue;
            }
            if let Ok(file_entries) = std::fs::read_dir(&dir_path) {
                let mut file_names: Vec<String> = file_entries
                    .filter_map(|entry| entry.ok())
                    .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
                    .map(|entry| entry.file_name().to_string_lossy().to_string())
                    .collect();
                file_names.sort();
                for file_name in file_names {
                    if fnmatch_glob(&file_name, "*_result.xml") {
                        candidates.push(path_join(&dir_path, &file_name));
                    }
                }
            }
        }
    }
    if candidates.is_empty() {
        log_info!("No run result XML files found under: {}", project_source_root);
        return Ok(None);
    }

    // Newest file first; the path breaks mtime ties deterministically so
    // run_YYYYMMDD_HHMMSS names resolve chronologically.
    let mtime_of = |path: &str| -> Result<f64, ReportError> {
        let meta = std::fs::metadata(path)
            .map_err(|err| ReportError::new(io_error_class(&err), format!("{}", err)))?;
        let modified = meta
            .modified()
            .map_err(|err| ReportError::new(io_error_class(&err), format!("{}", err)))?;
        Ok(modified
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0))
    };
    let mut keyed: Vec<(f64, String)> = Vec::with_capacity(candidates.len());
    for path in &candidates {
        keyed.push((mtime_of(path)?, path.clone()));
    }
    keyed.sort_by(|a, b| b.0.total_cmp(&a.0).then(b.1.cmp(&a.1)));

    for (_, latest_xml) in &keyed {
        let output_path = path_join(&dirname(&abspath(latest_xml)), REPORT_FILE_NAME);
        match generate_markdown_report(latest_xml, Some(&output_path), None) {
            Ok(_) => return Ok(Some(output_path)),
            Err(err) if err.class() == "ParseError" => {
                // One malformed result file must not abort reporting when readable runs exist.
                log_warn!("Skipping malformed run result XML {}: {}", latest_xml, err.message());
                continue;
            }
            Err(err) => return Err(err),
        }
    }

    log_warn!("No parseable run result XML files found under: {}", project_source_root);
    Ok(None)
}

/// glob-module style match for `*_result.xml`: `*` never matches a leading
/// dot (dotfiles are hidden from `*`), otherwise like `fnmatch` on POSIX.
fn fnmatch_glob(name: &str, pattern: &str) -> bool {
    if name.starts_with('.') && pattern.starts_with('*') {
        return false;
    }
    fnmatchcase(name, pattern)
}

/// Python `fnmatch.fnmatchcase` (case-sensitive glob matching).
fn fnmatchcase(name: &str, pattern: &str) -> bool {
    let name_chars: Vec<char> = name.chars().collect();
    let pat_chars: Vec<char> = pattern.chars().collect();
    fnmatch_inner(&name_chars, &pat_chars)
}

fn fnmatch_inner(name: &[char], pat: &[char]) -> bool {
    if pat.is_empty() {
        return name.is_empty();
    }
    match pat[0] {
        '*' => {
            for k in 0..=name.len() {
                if fnmatch_inner(&name[k..], &pat[1..]) {
                    return true;
                }
            }
            false
        }
        '?' => !name.is_empty() && fnmatch_inner(&name[1..], &pat[1..]),
        '[' => {
            if name.is_empty() {
                return false;
            }
            let mut j = 1usize;
            let negate = j < pat.len() && pat[j] == '!';
            if negate {
                j += 1;
            }
            if j < pat.len() && pat[j] == ']' {
                j += 1;
            }
            let start = j;
            while j < pat.len() && pat[j] != ']' {
                j += 1;
            }
            if j >= pat.len() {
                // Unterminated bracket: literal '['.
                return name[0] == '[' && fnmatch_inner(&name[1..], &pat[1..]);
            }
            let stuff = &pat[start..j];
            let c = name[0];
            let mut matched = false;
            let mut k = 0usize;
            while k < stuff.len() {
                if k + 2 < stuff.len() && stuff[k + 1] == '-' {
                    if c >= stuff[k] && c <= stuff[k + 2] {
                        matched = true;
                    }
                    k += 3;
                } else {
                    if c == stuff[k] {
                        matched = true;
                    }
                    k += 1;
                }
            }
            if negate {
                matched = !matched;
            }
            if matched {
                fnmatch_inner(&name[1..], &pat[j + 1..])
            } else {
                false
            }
        }
        c => !name.is_empty() && name[0] == c && fnmatch_inner(&name[1..], &pat[1..]),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_cell_strips_newlines_and_pipes() {
        assert_eq!(_escape_cell("a|b"), "a\\|b");
        assert_eq!(_escape_cell("a\rb"), "a b");
        let escaped = _escape_cell("a\r\nb\nc\rd");
        assert!(!escaped.contains('\r'));
        assert!(!escaped.contains('\n'));
        assert_eq!(escaped, "a b c d");
    }

    #[test]
    fn code_fence_negotiates_length() {
        assert_eq!(_code_fence("plain"), "```");
        assert_eq!(_code_fence("has ``` inside"), "````");
        // Two 2-backtick runs: fence is one longer than the longest run.
        assert_eq!(_code_fence("`` ``"), "```");
    }

    #[test]
    fn format_cost_and_tokens_placeholders() {
        assert_eq!(_format_cost(Some(0.25)), "0.25");
        assert_eq!(_format_cost(Some(2.5)), "2.5");
        assert_eq!(_format_cost(Some(10.0)), "10");
        assert_eq!(_format_cost(Some(0.0)), NO_METRIC_LABEL);
        assert_eq!(_format_cost(Some(f64::INFINITY)), NO_METRIC_LABEL);
        assert_eq!(_format_cost(None), NO_METRIC_LABEL);
        assert_eq!(_format_tokens(Some(100.0)), "100");
        assert_eq!(_format_tokens(Some(321.9)), "321");
        assert_eq!(_format_tokens(Some(f64::NAN)), NO_METRIC_LABEL);
        assert_eq!(_format_tokens(Some(f64::INFINITY)), NO_METRIC_LABEL);
        assert_eq!(_format_tokens(Some(0.0)), NO_METRIC_LABEL);
    }

    #[test]
    fn python_format_f64_rounds_half_even() {
        assert_eq!(python_format_f64(0.125, 2), "0.12");
        assert_eq!(python_format_f64(0.375, 2), "0.38");
        assert_eq!(python_format_f64(2.675, 2), "2.67");
        assert_eq!(python_format_f64(12.5, 2), "12.50");
        assert_eq!(python_format_f64(0.0, 2), "0.00");
        assert_eq!(python_format_f64(-1.5, 2), "-1.50");
        assert_eq!(python_format_f64(0.25, 6), "0.250000");
        assert_eq!(python_format_f64(2e-19, 6), "0.000000");
        assert_eq!(python_format_f64(12.5, 0), "12");
    }

    #[test]
    fn python_repr_f64_matches_python_repr() {
        assert_eq!(python_repr_f64(24.0), "24.0");
        assert_eq!(python_repr_f64(0.1), "0.1");
        assert_eq!(python_repr_f64(2.0 / 3.0), "0.6666666666666666");
        assert_eq!(python_repr_f64(1e21), "1e+21");
        assert_eq!(python_repr_f64(1.5e-7), "1.5e-07");
        assert_eq!(python_repr_f64(0.0001), "0.0001");
        assert_eq!(python_repr_f64(0.00001), "1e-05");
        assert_eq!(python_repr_f64(1e15), "1000000000000000.0");
        assert_eq!(python_repr_f64(1e16), "1e+16");
    }

    #[test]
    fn safe_duration_clamps_junk() {
        assert_eq!(_safe_duration(Some("12.5")), 12.5);
        assert_eq!(_safe_duration(Some("-1.5")), 0.0);
        assert_eq!(_safe_duration(Some("NaN")), 0.0);
        assert_eq!(_safe_duration(Some("inf")), 0.0);
        assert_eq!(_safe_duration(Some("Infinity")), 0.0);
        assert_eq!(_safe_duration(None), 0.0);
        assert_eq!(_safe_duration(Some("")), 0.0);
    }

    #[test]
    fn merge_suite_property_sums_numeric() {
        let mut props: Map<String, Value> = Map::new();
        _merge_suite_property(&mut props, "cost", "0.5");
        _merge_suite_property(&mut props, "cost", "0.25");
        assert_eq!(props.get("cost").and_then(|v| v.as_str()), Some("0.75"));
        _merge_suite_property(&mut props, "label", "abc");
        _merge_suite_property(&mut props, "label", "def");
        assert_eq!(props.get("label").and_then(|v| v.as_str()), Some("def"));
    }

    #[test]
    fn parse_error_on_malformed_xml() {
        let dir = std::env::temp_dir().join(format!("herc_mdtest_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("broken.xml");
        std::fs::write(&path, "<testsuites><testsuite><testcase broken").unwrap();
        let err = parse_run_results(path.to_str().unwrap()).expect_err("must fail");
        assert_eq!(err.class(), "ParseError");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_missing_file_maps_to_file_not_found() {
        let err = parse_run_results("/nonexistent/hercules/nope.xml").expect_err("must fail");
        assert_eq!(err.class(), "FileNotFoundError");
    }

    #[test]
    fn parse_run_results_extracts_statuses_and_costs() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<testsuites>
  <testsuite name="Feature: Bike Filter" tests="2" failures="1" errors="0" time="12.5" timestamp="2026-09-09T10:00:00">
    <properties>
      <property name="total_execution_cost" value="0.25"/>
      <property name="total_token_used" value="100"/>
    </properties>
    <testcase name="Scenario: filter bikes by max price" classname="Feature: Bike Filter" time="5.0">
      <properties>
        <property name="usage_including_cached_inference.total_cost" value="0.12"/>
      </properties>
      <system-out>Final Response: Two bikes were displayed as expected.</system-out>
    </testcase>
    <testcase name="Scenario: filter bikes above budget" classname="Feature: Bike Filter" time="7.5">
      <failure message="Assertion failed: expected 2 bikes, got 0">Traceback (most recent call last): ...</failure>
    </testcase>
  </testsuite>
</testsuites>"#;
        let dir = std::env::temp_dir().join(format!("herc_mdtest2_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bike_filter_result.xml");
        std::fs::write(&path, xml).unwrap();

        let data = parse_run_results(path.to_str().unwrap()).unwrap();
        let suite = data.get("suite").unwrap();
        assert_eq!(suite.get("tests").and_then(|v| v.as_i64()), Some(2));
        assert_eq!(suite.get("failures").and_then(|v| v.as_i64()), Some(1));
        assert_eq!(suite.get("errors").and_then(|v| v.as_i64()), Some(0));
        assert_eq!(suite.get("time").and_then(|v| v.as_f64()), Some(12.5));
        assert_eq!(suite.get("total_cost").and_then(|v| v.as_f64()), Some(0.25));
        assert_eq!(suite.get("total_tokens").and_then(|v| v.as_f64()), Some(100.0));
        let cases = data.get("cases").and_then(|v| v.as_array()).unwrap();
        assert_eq!(cases[0].get("status").and_then(|v| v.as_str()), Some("passed"));
        assert_eq!(cases[0].get("cost").and_then(|v| v.as_f64()), Some(0.12));
        assert_eq!(
            cases[0].get("final_response").and_then(|v| v.as_str()),
            Some("Two bikes were displayed as expected.")
        );
        assert_eq!(cases[1].get("status").and_then(|v| v.as_str()), Some("failed"));
        assert!(cases[1]
            .get("failure_message")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .starts_with("Assertion failed: expected 2 bikes, got 0"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn urllib_quote_matches_python() {
        assert_eq!(python_urllib_quote("/a b/c(1)?x=1", "/:"), "/a%20b/c%281%29%3Fx%3D1");
        assert_eq!(python_urllib_quote("plain/path.txt", "/:"), "plain/path.txt");
    }

    #[test]
    fn fnmatchcase_behaves_like_python() {
        assert!(fnmatchcase("agents_llm_config.json", "agents_llm_config*"));
        assert!(fnmatchcase(".env", ".env*"));
        assert!(fnmatchcase("x.sqlite3", "*.sqlite*"));
        assert!(!fnmatchcase("a.db", "*.sqlite*"));
        assert!(fnmatchcase("abc", "a?c"));
        assert!(!fnmatchcase("abc", "ab"));
    }

    #[test]
    fn run_meta_non_object_raises_type_error() {
        for js in ["[]", "[1,2]", "\"a string\"", "\"\"", "5", "-1.5", "0", "null", "true", "false", "NaN"] {
            let meta = crate::utils::py_json::parse(js).unwrap_or_else(|_| panic!("parse failed: {js}"));
            let err = ensure_run_meta_object(Some(&meta)).unwrap_err();
            assert_eq!(err.class(), "TypeError", "{js}");
            assert_eq!(err.message(), "run meta must be an object", "{js}");
        }
        // Absent argv → upstream `{}` → OK.
        assert!(ensure_run_meta_object(None).is_ok());
        // Objects (incl. empty) → OK; nested values are rendered, not validated.
        assert!(ensure_run_meta_object(Some(&json!({}))).is_ok());
        assert!(ensure_run_meta_object(Some(&json!({"a":1,"c":[1,"x"]}))).is_ok());
        assert!(ensure_run_meta_object(Some(&crate::utils::py_json::parse("{\"a\":NaN}").unwrap())).is_ok());
    }
}
