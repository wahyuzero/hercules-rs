#![forbid(unsafe_code)]

use serde_json::{Map, Number, Value};

// ---------------------------------------------------------------------------
// Number model
// ---------------------------------------------------------------------------

/// Which Python scalar a stored `Number` text represents.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NumKind {
    /// Python `int` — stored digit-for-digit, never re-formatted.
    Int,
    /// Python `float` — stored as Python `repr` text.
    Float,
    /// The three JSON-literal markers `NaN` / `Infinity` / `-Infinity`
    /// (also the storage for out-of-range float tokens).
    Special,
}

/// Build a `Number` that serializes as the exact token `raw`.
///
/// Requires `serde_json`'s `arbitrary_precision` feature to preserve exact number tokens.
pub fn number_from_raw(raw: String) -> Number {
    serde_json::Number::from_string_unchecked(raw)
}

/// The exact token text a `Number` serializes to.
pub fn number_raw(n: &Number) -> &str {
    n.as_str()
}

/// Classify a stored number (see [`NumKind`]).
pub fn number_kind(n: &Number) -> NumKind {
    let s = n.as_str();
    if s == "NaN" || s == "Infinity" || s == "-Infinity" {
        NumKind::Special
    } else if s.contains(['.', 'e', 'E']) {
        NumKind::Float
    } else {
        NumKind::Int
    }
}

/// Python `float(value)` of a stored number, including the special markers
/// (`NaN` → NaN, `Infinity` → inf). `None` only if the stored text is not a
/// float-shaped token.
pub fn number_f64_py(n: &Number) -> Option<f64> {
    match number_kind(n) {
        NumKind::Int => None,
        _ => n.as_str().parse::<f64>().ok(),
    }
}

/// Python truthiness of a stored number (`bool(NaN)` is `True`,
/// `bool(0)`/`bool(0.0)` are `False`, bigints are non-zero).
pub fn number_truthy(n: &Number) -> bool {
    match number_kind(n) {
        NumKind::Int => n.as_str().parse::<i64>().map(|i| i != 0).unwrap_or(true),
        _ => n
            .as_str()
            .parse::<f64>()
            .map(|f| f != 0.0)
            .unwrap_or(true),
    }
}

/// Python `type()` name for a stored number (`NaN`/`Infinity` are floats,
/// digit strings are ints).
pub fn number_type_name(n: &Number) -> &'static str {
    match number_kind(n) {
        NumKind::Int => "int",
        _ => "float",
    }
}

/// Compare a Python `int` against `threshold` (`>=`). `None` when the value
/// is not an int token (floats/lone NaN markers are ints only by accident).
pub fn int_ge(n: &Number, threshold: i64) -> Option<bool> {
    let s = int_digits(n)?;
    Some(match s.parse::<i128>() {
        Ok(i) => i >= threshold as i128,
        // Beyond i128 the sign decides: huge negative < threshold.
        Err(_) => !s.starts_with('-'),
    })
}

/// `lo <= x < hi` for a Python `int` token; `None` for non-int numbers.
pub fn int_in_range(n: &Number, lo: i64, hi: i64) -> Option<bool> {
    let s = int_digits(n)?;
    Some(match s.parse::<i128>() {
        Ok(i) => i >= lo as i128 && i < hi as i128,
        Err(_) => !s.starts_with('-') && lo <= 0 && hi > 0,
    })
}

/// Digit text of an int token; `None` for float-shaped numbers and markers.
pub fn int_digits(n: &Number) -> Option<&str> {
    match number_kind(n) {
        NumKind::Int => Some(n.as_str()),
        _ => None,
    }
}

/// Python-faithful `Number` from an f64: non-finite values become the
/// `NaN`/`Infinity`/`-Infinity` markers (instead of serde's `from_f64` →
/// two-digit exponents `1e-09`/`1e+16`, scientific switch < 1e-4 and
/// >= 1e16 — byte-identical to `json.dumps(float)` upstream).
pub fn number_from_f64_py(f: f64) -> Number {
    if f.is_nan() {
        number_from_raw("NaN".to_string())
    } else if f.is_infinite() {
        number_from_raw(if f > 0.0 { "Infinity" } else { "-Infinity" }.to_string())
    } else {
        number_from_raw(py_repr_f64(f))
    }
}

/// Python `repr(float)` — shortest round-trip digits, positional when the
/// decimal exponent is within `[-4, 16)`, scientific otherwise with an
/// explicit sign and at least two exponent digits (`1e+21`, `1.5e-07`,
/// `5e-324`). Canonical implementation shared by the `python_repr` paths.
pub fn py_repr_f64(x: f64) -> String {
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
    // Shortest round-trip digits via scientific formatting: "d.ddd e exp".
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
                out.push_str(&digits);
                for _ in digits.len()..point {
                    out.push('0');
                }
                out.push_str(".0");
            }
        }
    } else {
        // Scientific: mantissa in d[.ddd] form, explicit sign, >= 2 digits.
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        let exp = exp10; // value == d.ddd * 10^exp10
        if exp < 0 {
            out.push('-');
        } else {
            out.push('+');
        }
        let mag = exp.unsigned_abs();
        if mag < 10 {
            out.push('0');
        }
        out.push_str(&mag.to_string());
    }
    out
}

/// Python `repr()` / `str()` of a stored number: ints digit-for-digit,
/// `NaN`/`Infinity` → `nan`/`inf`/`-inf`, floats via [`py_repr_f64`].
pub fn py_repr_number(n: &Number) -> String {
    match number_kind(n) {
        NumKind::Int => n.as_str().to_string(),
        NumKind::Special => match n.as_str() {
            "NaN" => "nan".to_string(),
            "Infinity" => "inf".to_string(),
            _ => "-inf".to_string(),
        },
        NumKind::Float => py_repr_f64(n.as_str().parse::<f64>().unwrap_or(0.0)),
    }
}

// ---------------------------------------------------------------------------
// Lone-surrogate markers inside strings
// ---------------------------------------------------------------------------

/// Marker introducer for lone surrogates stored in Rust strings.
pub const MARK: char = '\u{0}';

/// Append the lossless marker for a lone surrogate code point.
fn push_surrogate_mark(out: &mut String, cp: u32) {
    out.push(MARK);
    out.push('u');
    out.push_str(&format!("{:04x}", cp));
}

/// A lone surrogate found in a rendered value: char index of the first
/// surrogate, how many consecutive markers form the run, and the code point
/// of the first one. Positions are *decoded* char positions — exactly what
/// CPython reports (`surrogate == 1 char`), so a marker's 6 storage chars
/// collapse to one.
#[derive(Debug, Clone, Copy)]
pub struct SurrogateSpot {
    pub first: usize,
    pub run_len: usize,
    pub cp: u32,
}

/// Decode a `\0uXXXX` surrogate marker at `idx`, returning its code point if present.
pub fn is_marker_at(chars: &[char], idx: usize) -> Option<u32> {
    if idx + 5 < chars.len() && chars[idx + 1] == 'u' {
        let hex: String = chars[idx + 2..idx + 6].iter().collect();
        if hex.len() == 4 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
            if let Ok(cp) = u32::from_str_radix(&hex, 16) {
                if (0xD800..=0xDFFF).contains(&cp) {
                    return Some(cp);
                }
            }
        }
    }
    None
}

/// Scan a stored string for the first lone-surrogate marker (or run of
/// consecutive markers). `None` when the string carries none. A doubled NUL
/// (a real U+0000 in the Python str) is not a marker.
pub fn find_surrogate_mark(s: &str) -> Option<SurrogateSpot> {
    let chars: Vec<char> = s.chars().collect();
    let mut idx = 0usize;
    while idx < chars.len() {
        if chars[idx] == MARK {
            match is_marker_at(&chars, idx) {
                Some(cp) => {
                    let mut run_end = idx + 6;
                    while is_marker_at(&chars, run_end).is_some() {
                        run_end += 6;
                    }
                    return Some(SurrogateSpot {
                        first: idx,
                        run_len: (run_end - idx) / 6,
                        cp,
                    });
                }
                None => {
                    // Doubled NUL (real U+0000) or a lone NUL text — skip.
                    idx += if chars.get(idx + 1) == Some(&MARK) { 2 } else { 1 };
                }
            }
        } else {
            idx += 1;
        }
    }
    None
}

/// Scan a *rendered output line* for surrogate markers. Markers only reach a
/// line through [`dump`]; a clean line contains no raw NUL at all.
pub fn line_surrogate_error(line: &str) -> Option<String> {
    let spot = find_surrogate_mark(line)?;
    Some(unicode_encode_error_message(spot))
}

/// Scan a rendered output line for unencodable lone surrogates (U+D800..=U+DC7F)
/// under UTF-8 `surrogateescape`, returning a `UnicodeEncodeError` payload if found.
pub fn stdout_encode_error(line: &str) -> Option<String> {
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0usize;
    let mut pos = 0usize; // decoded char position (markers collapse to 1)
    let mut run: Option<SurrogateSpot> = None;
    while i < chars.len() {
        if chars[i] == MARK {
            if chars.get(i + 1) == Some(&MARK) {
                // Real U+0000 — encodes fine; it also ends an open error run.
                if let Some(spot) = run.take() {
                    return Some(unicode_encode_error_message(spot));
                }
                pos += 1;
                i += 2;
                continue;
            }
            match is_marker_at(&chars, i) {
                Some(cp) => {
                    let encodable = (0xDC80..=0xDCFF).contains(&cp);
                    match &mut run {
                        // Any surrogate marker extends a started run.
                        Some(spot) => spot.run_len += 1,
                        None => {
                            if encodable {
                                pos += 1;
                                i += 6;
                                continue;
                            }
                            run = Some(SurrogateSpot { first: pos, run_len: 1, cp });
                        }
                    }
                    pos += 1;
                    i += 6;
                    continue;
                }
                None => {
                    // Lone NUL text — not a marker, encodes fine.
                    pos += 1;
                    i += 1;
                    continue;
                }
            }
        }
        if let Some(spot) = run.take() {
            return Some(unicode_encode_error_message(spot));
        }
        pos += 1;
        i += 1;
    }
    run.map(unicode_encode_error_message)
}

/// The exact `UnicodeEncodeError` text CPython's UTF-8 encoder produces for a
/// lone surrogate (or run of consecutive lone surrogates) at `spot.first`.
pub fn unicode_encode_error_message(spot: SurrogateSpot) -> String {
    format!("UnicodeEncodeError: {}", unicode_encode_error_text(spot))
}

pub fn unicode_encode_error_text(spot: SurrogateSpot) -> String {
    if spot.run_len == 1 {
        format!(
            "'utf-8' codec can't encode character '\\u{:04x}' in position {}: surrogates not allowed",
            spot.cp, spot.first
        )
    } else {
        format!(
            "'utf-8' codec can't encode characters in position {}-{}: surrogates not allowed",
            spot.first,
            spot.first + spot.run_len - 1
        )
    }
}

pub fn backslashreplace_stderr(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == MARK {
            if chars.get(i + 1) == Some(&MARK) {
                out.push('\u{0}');
                i += 2;
                continue;
            }
            if let Some(cp) = is_marker_at(&chars, i) {
                out.push_str(&format!("\\u{:04x}", cp));
                i += 6;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

pub fn surrogateescape_decode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        match std::str::from_utf8(&bytes[i..]) {
            Ok(valid) => {
                out.push_str(valid);
                break;
            }
            Err(e) => {
                let good = e.valid_up_to();
                if good > 0 {
                    out.push_str(std::str::from_utf8(&bytes[i..i + good]).unwrap_or(""));
                }
                i += good;
                // The byte at `i` cannot start a valid sequence: surrogateescape
                // maps exactly that ONE byte to \udcXX and re-syncs after it.
                let b = bytes[i];
                push_surrogate_mark(&mut out, 0xDC00 + b as u32);
                i += 1;
            }
        }
    }
    out
}

/// Python `os.fsencode` semantics for strings produced by
/// [`surrogateescape_decode`]: each `\udc80`-`\udcff` surrogate maps back to
/// its original byte; a doubled NUL (real U+0000) collapses to one 0x00 byte.
/// Only used on argv-decoded strings, whose markers are always `\udcXX`.
pub fn surrogateescape_encode(s: &str) -> Vec<u8> {
    let chars: Vec<char> = s.chars().collect();
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == MARK {
            if chars.get(i + 1) == Some(&MARK) {
                out.push(0u8);
                i += 2;
                continue;
            }
            if let Some(cp) = is_marker_at(&chars, i) {
                if (0xDC80..=0xDCFF).contains(&cp) {
                    out.push((cp - 0xDC00) as u8);
                    i += 6;
                    continue;
                }
                // Unreachable via argv (decode only yields \udcXX); fall back
                // to the literal marker chars.
            }
        }
        let mut buf = [0u8; 4];
        out.extend_from_slice(chars[i].encode_utf8(&mut buf).as_bytes());
        i += 1;
    }
    out
}

/// Encode a rendered output line to UTF-8 bytes with `surrogateescape` handling,
/// mapping U+DC80..=U+DCFF markers back to raw bytes and preserving real NULs.
pub fn stdout_encode(line: &str) -> Vec<u8> {
    let chars: Vec<char> = line.chars().collect();
    let mut out = Vec::with_capacity(line.len());
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == MARK {
            if let Some(cp) = is_marker_at(&chars, i) {
                if (0xDC80..=0xDCFF).contains(&cp) {
                    out.push((cp - 0xDC00) as u8);
                    i += 6;
                    continue;
                }
            }
        }
        let mut buf = [0u8; 4];
        out.extend_from_slice(chars[i].encode_utf8(&mut buf).as_bytes());
        i += 1;
    }
    out
}

/// True when the string carries at least one lone-surrogate marker (or a real
/// U+0000 doubled-NUL). Cheap pre-check for paths that must special-case
/// surrogate argv (env vars cannot carry the marker's NUL byte).
pub fn has_surrogate_mark(s: &str) -> bool {
    s.chars().any(|c| c == MARK)
}

/// Collapse internal doubled-NUL storage markers back into single `\0` characters for disk writes.
pub fn collapse_doubled_nul_for_disk(s: &str) -> String {
    if !s.contains(MARK) {
        return s.to_string();
    }
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(chars.len());
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == MARK && chars.get(i + 1) == Some(&MARK) {
            out.push('\u{0}');
            i += 2;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

// ---------------------------------------------------------------------------
// Parse — Python json.loads semantics
// ---------------------------------------------------------------------------

/// Which CPython `json.scanner` (C accelerator, Modules/_json.c) message a
/// parse failure maps to. The message text is rendered with line/column/char
/// *where* the failure happened exactly like `json.loads`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PyJsonErrKind {
    /// `Expecting value` — scan_once found no value start (StopIteration).
    ExpectingValue,
    /// `Expecting property name enclosed in double quotes`.
    ExpectingPropertyName,
    /// `Expecting ':' delimiter`.
    ExpectingColon,
    /// `Expecting ',' delimiter`.
    ExpectingComma,
    /// `Illegal trailing comma before end of object` (CPython 3.14 wording).
    TrailingCommaObject,
    /// `Illegal trailing comma before end of array` (CPython 3.14 wording).
    TrailingCommaArray,
    /// `Extra data` — trailing non-whitespace after a complete value.
    ExtraData,
    /// `Unterminated string starting at` — reported at the *opening* quote.
    UnterminatedString,
    /// `Invalid control character at` — raw char < 0x20 inside a string.
    InvalidControlChar,
    /// `Invalid \escape` — backslash escape not in the JSON table.
    InvalidEscape,
    /// `Invalid \uXXXX escape` — reported at the `u` of the escape.
    InvalidUEscape,
    /// `Unexpected UTF-8 BOM (decode using utf-8-sig)` — checked by
    /// `json.loads` itself at position 0, before any scanning.
    Utf8Bom,
}

impl PyJsonErrKind {
    /// The bare CPython message (before ": line L column C (char P)").
    pub fn message(self) -> &'static str {
        match self {
            PyJsonErrKind::ExpectingValue => "Expecting value",
            PyJsonErrKind::ExpectingPropertyName => {
                "Expecting property name enclosed in double quotes"
            }
            PyJsonErrKind::ExpectingColon => "Expecting ':' delimiter",
            PyJsonErrKind::ExpectingComma => "Expecting ',' delimiter",
            PyJsonErrKind::TrailingCommaObject => "Illegal trailing comma before end of object",
            PyJsonErrKind::TrailingCommaArray => "Illegal trailing comma before end of array",
            PyJsonErrKind::ExtraData => "Extra data",
            PyJsonErrKind::UnterminatedString => "Unterminated string starting at",
            PyJsonErrKind::InvalidControlChar => "Invalid control character at",
            // CPython's C scanner sends the literal `Invalid \escape` (no repr
            // of the offending char — that is the pure-Python variant only).
            PyJsonErrKind::InvalidEscape => "Invalid \\escape",
            PyJsonErrKind::InvalidUEscape => "Invalid \\uXXXX escape",
            PyJsonErrKind::Utf8Bom => "Unexpected UTF-8 BOM (decode using utf-8-sig)",
        }
    }
}

/// Parse failure: which CPython message plus the byte offset into the input
/// document where the C scanner would report it (always the start of the
/// relevant character; converted to a *character* offset by
/// [`decode_error_text`]).
#[derive(Debug)]
pub struct PyJsonError {
    pub kind: PyJsonErrKind,
    /// Byte offset into the document passed to [`parse`].
    pub pos: usize,
}

impl PyJsonError {
    fn at(kind: PyJsonErrKind, pos: usize) -> Self {
        PyJsonError { kind, pos }
    }
}

impl std::fmt::Display for PyJsonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.kind.message())
    }
}

/// Render a parse failure as CPython's `JSONDecodeError` string:
/// `{msg}: line {lineno} column {colno} (char {pos})` with
/// `lineno = doc.count('\n', 0, pos) + 1` and
/// `colno = pos - doc.rfind('\n', 0, pos)` (json/decoder.py, pure char
/// arithmetic: `\t` counts one column, multi-byte chars count one column,
/// and `column` resets after every newline).
pub fn decode_error_text(err: &PyJsonError, doc: &str) -> String {
    let byte_pos = err.pos.min(doc.len());
    let prefix = doc.get(..byte_pos).unwrap_or(doc);
    // Markers contain no newlines, so line counting is unaffected.
    let char_pos = py_display_len(prefix);
    let lineno = prefix.matches('\n').count() + 1;
    let colno = match prefix.char_indices().rev().find(|(_, c)| *c == '\n') {
        // Python rfind returns the *index* of the newline; colno = pos - idx.
        Some((b, _)) => char_pos - py_display_len(&prefix[..b]),
        // No newline before pos: rfind gives -1, so colno = pos + 1.
        None => char_pos + 1,
    };
    format!(
        "{}: line {} column {} (char {})",
        err.kind.message(),
        lineno,
        colno,
        char_pos
    )
}

/// Compute display length in Python characters, counting each surrogate/NUL marker as one char.
fn py_display_len(s: &str) -> usize {
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    let mut n = 0usize;
    while i < chars.len() {
        if chars[i] == MARK {
            if chars.get(i + 1) == Some(&MARK) {
                i += 2;
                n += 1;
                continue;
            }
            if is_marker_at(&chars, i).is_some() {
                i += 6;
                n += 1;
                continue;
            }
        }
        i += 1;
        n += 1;
    }
    n
}

/// Python `json.loads`-compatible parse: accepts the three literal
/// extensions, lone surrogate escapes, out-of-range floats and unbounded
/// integers; rejects everything else JSON-strict. Failures carry the
/// CPython message kind and the C-scanner position (see
/// [`decode_error_text`]).
pub fn parse(text: &str) -> Result<Value, PyJsonError> {
    parse_impl(text, false)
}

/// Parse JSON from CLI argument text, permitting surrogateescape markers and Python extensions.
pub fn parse_argv_text(text: &str) -> Result<Value, PyJsonError> {
    parse_impl(text, true)
}

fn parse_impl(text: &str, raw_markers: bool) -> Result<Value, PyJsonError> {
    // json.loads() itself rejects a leading BOM before any scanning
    // (json/__init__.py: `s.startswith('\ufeff')`), so ` \ufeff{}` is a
    // value error at the BOM instead.
    if text.starts_with('\u{feff}') {
        return Err(PyJsonError::at(PyJsonErrKind::Utf8Bom, 0));
    }
    let mut p = Parser { s: text.as_bytes(), i: 0, raw_markers };
    p.skip_ws();
    let v = p.parse_value()?;
    p.skip_ws();
    if p.i != p.s.len() {
        return Err(PyJsonError::at(PyJsonErrKind::ExtraData, p.i)); // Extra data
    }
    Ok(v)
}

/// Raw `\0uXXXX` marker (all six bytes ASCII) starting at `idx`.
fn is_marker_bytes(s: &[u8], idx: usize) -> Option<u32> {
    if idx + 6 > s.len() || s[idx + 1] != b'u' {
        return None;
    }
    let hex = &s[idx + 2..idx + 6];
    if !hex.iter().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    match u32::from_str_radix(std::str::from_utf8(hex).ok()?, 16) {
        Ok(cp) if (0xD800..=0xDFFF).contains(&cp) => Some(cp),
        _ => None,
    }
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
    raw_markers: bool,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(c) = self.peek() {
            match c {
                b' ' | b'\t' | b'\n' | b'\r' => self.i += 1,
                _ => break,
            }
        }
    }

    fn expect(&mut self, b: u8) -> Result<(), PyJsonError> {
        if self.peek() == Some(b) {
            self.i += 1;
            Ok(())
        } else {
            Err(PyJsonError::at(PyJsonErrKind::ExpectingValue, self.i))
        }
    }

    fn parse_value(&mut self) -> Result<Value, PyJsonError> {
        self.skip_ws();
        // CPython raises StopIteration(idx) at the value-start position for
        // every unmatched value; the decoder renders it as "Expecting value"
        // at exactly this index (token start included: `not json` reports
        // char 0, `-NaN` reports the `-`).
        let value_start = self.i;
        match self.peek() {
            Some(b'{') => self.parse_object(),
            Some(b'[') => self.parse_array(),
            Some(b'"') => self.parse_string().map(Value::String),
            Some(b't') => self.literal("true", Value::Bool(true)),
            Some(b'f') => self.literal("false", Value::Bool(false)),
            Some(b'n') => self.literal("null", Value::Null),
            Some(b'N') => self.literal_special("NaN", "NaN"),
            Some(b'I') => self.literal_special("Infinity", "Infinity"),
            Some(b'-') => {
                if self.s[self.i + 1..].starts_with(b"Infinity") {
                    self.i += "-Infinity".len();
                    Ok(Value::Number(number_from_raw("-Infinity".to_string())))
                } else {
                    self.parse_number()
                }
            }
            Some(c) if c.is_ascii_digit() => self.parse_number(),
            _ => Err(PyJsonError::at(PyJsonErrKind::ExpectingValue, value_start)),
        }
    }

    fn literal(&mut self, word: &str, v: Value) -> Result<Value, PyJsonError> {
        // On mismatch CPython falls through to the number scanner and raises
        // StopIteration at the token start; the value has not been consumed.
        if self.s[self.i..].starts_with(word.as_bytes()) {
            self.i += word.len();
            Ok(v)
        } else {
            Err(PyJsonError::at(
                PyJsonErrKind::ExpectingValue,
                self.i,
            ))
        }
    }

    fn literal_special(&mut self, word: &str, raw: &str) -> Result<Value, PyJsonError> {
        if self.s[self.i..].starts_with(word.as_bytes()) {
            self.i += word.len();
            Ok(Value::Number(number_from_raw(raw.to_string())))
        } else {
            Err(PyJsonError::at(
                PyJsonErrKind::ExpectingValue,
                self.i,
            ))
        }
    }

    fn parse_object(&mut self) -> Result<Value, PyJsonError> {
        self.expect(b'{')?;
        let mut map = Map::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.i += 1;
            return Ok(Value::Object(map));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                // Also covers EOF after `{` or after a `,`.
                return Err(PyJsonError::at(
                    PyJsonErrKind::ExpectingPropertyName,
                    self.i,
                ));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(PyJsonError::at(PyJsonErrKind::ExpectingColon, self.i));
            }
            self.i += 1;
            let val = self.parse_value()?;
            // Duplicate keys: last wins (Python dict semantics).
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b'}') => {
                    self.i += 1;
                    return Ok(Value::Object(map));
                }
                Some(b',') => {}
                _ => {
                    // EOF or any other char: "Expecting ',' delimiter" at it.
                    return Err(PyJsonError::at(PyJsonErrKind::ExpectingComma, self.i));
                }
            }
            let comma_idx = self.i;
            self.i += 1;
            self.skip_ws();
            if self.peek() == Some(b'}') {
                return Err(PyJsonError::at(
                    PyJsonErrKind::TrailingCommaObject,
                    comma_idx,
                ));
            }
            // Otherwise the loop head reports a non-`"` next char (or EOF)
            // as a property-name error.
        }
    }

    fn parse_array(&mut self) -> Result<Value, PyJsonError> {
        self.expect(b'[')?;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.i += 1;
            return Ok(Value::Array(items));
        }
        loop {
            let val = self.parse_value()?;
            items.push(val);
            self.skip_ws();
            match self.peek() {
                Some(b']') => {
                    self.i += 1;
                    return Ok(Value::Array(items));
                }
                Some(b',') => {}
                _ => {
                    // EOF or any other char: "Expecting ',' delimiter" at it.
                    return Err(PyJsonError::at(PyJsonErrKind::ExpectingComma, self.i));
                }
            }
            let comma_idx = self.i;
            self.i += 1;
            self.skip_ws();
            if self.peek() == Some(b']') {
                return Err(PyJsonError::at(
                    PyJsonErrKind::TrailingCommaArray,
                    comma_idx,
                ));
            }
            // Not `]` (or EOF): CPython loops straight into the next value
            // scan, so EOF lands as "Expecting value" at len and a junk char
            // as "Expecting value" at its index.
        }
    }

    fn parse_string(&mut self) -> Result<String, PyJsonError> {
        let begin = self.i; // reported by "Unterminated string starting at"
        self.expect(b'"')?;
        let mut out = String::new();
        loop {
            match self.peek() {
                None => {
                    return Err(PyJsonError::at(
                        PyJsonErrKind::UnterminatedString,
                        begin,
                    ))
                }
                Some(b'"') => {
                    self.i += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    let backslash = self.i;
                    self.i += 1;
                    match self.peek() {
                        Some(b'"') => {
                            out.push('"');
                            self.i += 1;
                        }
                        Some(b'\\') => {
                            out.push('\\');
                            self.i += 1;
                        }
                        Some(b'/') => {
                            out.push('/');
                            self.i += 1;
                        }
                        Some(b'b') => {
                            out.push('\u{8}');
                            self.i += 1;
                        }
                        Some(b'f') => {
                            out.push('\u{c}');
                            self.i += 1;
                        }
                        Some(b'n') => {
                            out.push('\n');
                            self.i += 1;
                        }
                        Some(b'r') => {
                            out.push('\r');
                            self.i += 1;
                        }
                        Some(b't') => {
                            out.push('\t');
                            self.i += 1;
                        }
                        Some(b'u') => {
                            // Both a truncated escape and a bad hex digit
                            // report at the `u` (Modules/_json.c raises at
                            // `next - 1` / `end - 5`, both the u index).
                            let u_idx = self.i;
                            self.i += 1;
                            let cp = self.hex4(u_idx)?;
                            if (0xD800..=0xDBFF).contains(&cp) {
                                // High surrogate: pair only when a low
                                // surrogate escape follows immediately.
                                if self.peek() == Some(b'\\')
                                    && self.s.get(self.i + 1) == Some(&b'u')
                                {
                                    let save = self.i;
                                    let u2_idx = self.i + 1;
                                    self.i += 2;
                                    let lo = self.hex4(u2_idx)?;
                                    if (0xDC00..=0xDFFF).contains(&lo) {
                                        let c = 0x10000
                                            + ((cp - 0xD800) << 10)
                                            + (lo - 0xDC00);
                                        match char::from_u32(c) {
                                            Some(ch) => out.push(ch),
                                            None => {
                                                return Err(PyJsonError::at(
                                                    PyJsonErrKind::InvalidUEscape,
                                                    u2_idx,
                                                ))
                                            }
                                        }
                                    } else {
                                        // High followed by another \u escape
                                        // that is not a low surrogate: the
                                        // first escape stays lone, the second
                                        // is re-examined from scratch.
                                        push_surrogate_mark(&mut out, cp);
                                        self.i = save;
                                    }
                                } else {
                                    push_surrogate_mark(&mut out, cp);
                                }
                            } else if (0xDC00..=0xDFFF).contains(&cp) {
                                push_surrogate_mark(&mut out, cp);
                            } else if cp == 0 {
                                // Real U+0000 is stored DOUBLED so the single
                                // NUL can introduce lone-surrogate markers
                                // without ambiguity; dump collapses the pair.
                                out.push(MARK);
                                out.push(MARK);
                            } else {
                                match char::from_u32(cp) {
                                    Some(ch) => out.push(ch),
                                    None => {
                                        return Err(PyJsonError::at(
                                            PyJsonErrKind::InvalidUEscape,
                                            u_idx,
                                        ))
                                    }
                                }
                            }
                        }
                        None => {
                            // Backslash as the last char of the doc: the C
                            // scanner hits `next == len` right after the
                            // backslash and reports the opening quote.
                            return Err(PyJsonError::at(
                                PyJsonErrKind::UnterminatedString,
                                begin,
                            ));
                        }
                        _ => {
                            // "Invalid \escape" at the backslash.
                            return Err(PyJsonError::at(
                                PyJsonErrKind::InvalidEscape,
                                backslash,
                            ));
                        }
                    }
                }
                Some(c) if c < 0x20 => {
                    // A raw NUL that introduces a lone-surrogate marker is a
                    // str carries the real U+DCXX char there — json.loads
                    // accepts any char >= 0x20 inside strings, so the marker
                    // form (which it already is). A genuine NUL (file text)
                    if c == 0
                        && self.raw_markers
                        && is_marker_bytes(self.s, self.i).is_some()
                    {
                        for k in 0..6 {
                            out.push(self.s[self.i + k] as char);
                        }
                        self.i += 6;
                        continue;
                    }
                    return Err(PyJsonError::at(PyJsonErrKind::InvalidControlChar, self.i));
                }
                Some(_) => {
                    // Copy the raw UTF-8 byte; multi-byte sequences are
                    // copied verbatim and stay valid UTF-8.
                    let start = self.i;
                    self.i += 1;
                    while self.peek().map(|b| b & 0xC0 == 0x80).unwrap_or(false) {
                        self.i += 1;
                    }
                    match std::str::from_utf8(&self.s[start..self.i]) {
                        Ok(frag) => out.push_str(frag),
                        Err(_) => {
                            return Err(PyJsonError::at(
                                PyJsonErrKind::UnterminatedString,
                                begin,
                            ))
                        }
                    }
                }
            }
        }
    }

    fn hex4(&mut self, u_idx: usize) -> Result<u32, PyJsonError> {
        if self.i + 4 > self.s.len() {
            return Err(PyJsonError::at(PyJsonErrKind::InvalidUEscape, u_idx));
        }
        let mut v = 0u32;
        for k in 0..4 {
            let c = self.s[self.i + k] as char;
            let d = c
                .to_digit(16)
                .ok_or_else(|| PyJsonError::at(PyJsonErrKind::InvalidUEscape, u_idx))?;
            v = v * 16 + d;
        }
        self.i += 4;
        Ok(v)
    }

    fn parse_number(&mut self) -> Result<Value, PyJsonError> {
        let start = self.i;
        if self.peek() == Some(b'-') {
            self.i += 1;
            if self.i > self.s.len() - 1 {
                return Err(PyJsonError::at(PyJsonErrKind::ExpectingValue, start));
            }
        }
        match self.peek() {
            Some(b'0') => self.i += 1,
            Some(c) if c.is_ascii_digit() => {
                while matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
                    self.i += 1;
                }
            }
            _ => return Err(PyJsonError::at(PyJsonErrKind::ExpectingValue, start)),
        }
        // Fraction only when the '.' is followed by a digit; otherwise the
        // dot is left for the enclosing context to reject.
        if self.peek() == Some(b'.')
            && matches!(self.s.get(self.i + 1), Some(c) if c.is_ascii_digit())
        {
            self.i += 2;
            while matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
                self.i += 1;
            }
        }
        // Exponent: `e`/`E` with optional sign; without digits CPython
        // rewinds to the `e` (backtrack) and the number ends before it.
        if matches!(self.peek(), Some(b'e') | Some(b'E')) {
            let e_start = self.i;
            self.i += 1;
            if matches!(self.peek(), Some(b'+') | Some(b'-')) {
                self.i += 1;
            }
            while matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
                self.i += 1;
            }
            if !matches!(self.s.get(self.i - 1), Some(c) if c.is_ascii_digit()) {
                self.i = e_start;
            }
        }
        let token = std::str::from_utf8(&self.s[start..self.i])
            .map_err(|_| PyJsonError::at(PyJsonErrKind::ExpectingValue, start))?;
        Ok(Value::Number(
            number_from_token(token).map_err(|_| PyJsonError::at(PyJsonErrKind::ExpectingValue, start))?,
        ))
    }
}

/// Store a JSON number token in Python shape (see module docs).
pub fn number_from_token(token: &str) -> Result<Number, ()> {
    if token.contains(['.', 'e', 'E']) {
        // Rust f64 parse covers every valid JSON float form, maps `1e999`
        // to inf and `2.5e-324` to the nearest subnormal exactly like
        // CPython's float().
        let f = token.parse::<f64>().map_err(|_| ())?;
        if f.is_nan() {
            return Ok(number_from_raw("NaN".to_string()));
        }
        if f.is_infinite() {
            return Ok(number_from_raw(
                if f > 0.0 { "Infinity" } else { "-Infinity" }.to_string(),
            ));
        }
        Ok(number_from_raw(py_repr_f64(f)))
    } else {
        // Python int: digit-for-digit; json.loads("-0") yields int 0.
        let normalized = if token == "-0" { "0" } else { token };
        Ok(number_from_raw(normalized.to_string()))
    }
}

// ---------------------------------------------------------------------------
// Dump — json.dumps(obj, ensure_ascii=False, separators=(",", ":")) semantics
// ---------------------------------------------------------------------------

/// Serialization failure of a Python-faithful dump.
#[derive(Debug, Clone)]
pub enum DumpError {
    /// `PydanticSerializationError` text (position inside the field string).
    PydanticSerialization { message: String },
}

pub fn dump(v: &Value) -> String {
    let mut out = String::new();
    write_value(v, PyFlavor::Passthrough, &mut out);
    out
}

/// Pydantic-flavored dump (upstream prd/plan/coverage surfaces): non-finite
/// `PydanticSerializationError` with the position inside the offending
/// string, matching upstream's model dump order.
pub fn dump_pydantic(v: &Value) -> Result<String, DumpError> {
    if let Some(spot) = pydantic_first_surrogate(v) {
        return Err(DumpError::PydanticSerialization {
            message: format!(
                "Error serializing to JSON: {}",
                unicode_encode_error_message(spot)
            ),
        });
    }
    let mut out = String::new();
    write_value(v, PyFlavor::Pydantic, &mut out);
    Ok(out)
}

#[derive(Clone, Copy, PartialEq)]
enum PyFlavor {
    Passthrough,
    Pydantic,
}

/// Locate the first lone-surrogate marker in pydantic serialization order.
fn pydantic_first_surrogate(v: &Value) -> Option<SurrogateSpot> {
    match v {
        Value::String(s) => find_surrogate_mark(s),
        Value::Array(items) => items.iter().find_map(pydantic_first_surrogate),
        Value::Object(map) => map.values().find_map(pydantic_first_surrogate),
        _ => None,
    }
}

fn write_value(v: &Value, flavor: PyFlavor, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => match flavor {
            PyFlavor::Passthrough => out.push_str(n.as_str()),
            PyFlavor::Pydantic => match number_kind(n) {
                NumKind::Special => out.push_str("null"),
                _ => out.push_str(n.as_str()),
            },
        },
        Value::String(s) => write_string(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_value(item, flavor, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (k, val)) in map.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_string(k, out);
                out.push(':');
                write_value(val, flavor, out);
            }
            out.push('}');
        }
    }
}

fn write_string(s: &str, out: &mut String) {
    out.push('"');
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'"' => {
                out.push_str("\\\"");
                i += 1;
            }
            b'\\' => {
                out.push_str("\\\\");
                i += 1;
            }
            0x08 => {
                out.push_str("\\b");
                i += 1;
            }
            b'\t' => {
                out.push_str("\\t");
                i += 1;
            }
            b'\n' => {
                out.push_str("\\n");
                i += 1;
            }
            0x0c => {
                out.push_str("\\f");
                i += 1;
            }
            b'\r' => {
                out.push_str("\\r");
                i += 1;
            }
            0x00 if bytes.get(i + 1) == Some(&0) => {
                out.push_str("\\u0000");
                i += 2;
            }
            0x00
                if bytes.get(i + 1) == Some(&b'u')
                    && bytes
                        .get(i + 2..i + 6)
                        .is_some_and(|h| h.iter().all(|b| (*b as char).is_ascii_hexdigit())) =>
            {
                let hex: String = bytes[i + 2..i + 6].iter().map(|b| *b as char).collect();
                out.push(MARK);
                out.push('u');
                out.push_str(&hex);
                i += 6;
            }
            b if b < 0x20 => {
                out.push_str(&format!("\\u{:04x}", b));
                i += 1;
            }
            _ => {
                // Copy the raw UTF-8 sequence.
                let start = i;
                i += 1;
                while i < bytes.len() && bytes[i] & 0xC0 == 0x80 {
                    i += 1;
                }
                out.push_str(std::str::from_utf8(&bytes[start..i]).unwrap_or("\u{fffd}"));
            }
        }
    }
    out.push('"');
}


/// See [`big::Big`] / [`big::big_div_round_f64`] — the shared helper behind
/// the scheduler true-division and the config int-getter surfaces.
pub mod big {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Big {
    /// `true` for negative values; zero is always positive (`int('-0') == 0`).
    neg: bool,
    /// Little-endian base-2^32 limbs, no trailing zeros; empty = zero.
    mag: Vec<u32>,
}

/// Failure modes of [`big_div_round_f64`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BigDivError {
    /// CPython: `OverflowError: integer division result too large for a float`
    /// (quotient rounds to ≥ 2^1024).
    Overflow,
    ZeroDivision,
}

impl Big {
    pub fn zero() -> Big {
        Big { neg: false, mag: Vec::new() }
    }

    pub fn from_i64(i: i64) -> Big {
        let neg = i < 0;
        let u = i.unsigned_abs();
        let mut big = Big::from_u64(u);
        if !big.is_zero() {
            big.neg = neg;
        }
        big
    }

    pub fn from_u64(u: u64) -> Big {
        let mut mag = Vec::new();
        if u != 0 {
            mag.push(u as u32);
            let hi = (u >> 32) as u32;
            if hi != 0 {
                mag.push(hi);
            }
        }
        Big { neg: false, mag }
    }

    pub fn is_zero(&self) -> bool {
        self.mag.is_empty()
    }

    pub fn is_negative(&self) -> bool {
        self.neg
    }

    /// Parse an already-validated signed decimal digit string (optional
    /// single `+`/`-`, then ASCII digits only — callers own the Python
    /// `int()` literal validation). `None` on an empty/non-digit body.
    pub fn parse_signed_digits(s: &str) -> Option<Big> {
        let (neg, body) = match s.strip_prefix(['+', '-']) {
            Some(rest) => (s.starts_with('-'), rest),
            None => (false, s),
        };
        if body.is_empty() || !body.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        // Accumulate in base-1e9 chunks so each multiply-add stays in u64.
        let mut big = Big::zero();
        let bytes = body.as_bytes();
        let head = bytes.len() % 9;
        let mut consume = |chunk: &[u8]| {
            let mut v: u32 = 0;
            for &b in chunk {
                v = v * 10 + (b - b'0') as u32;
            }
            big.mul_add_small(1_000_000_000, v);
        };
        if head > 0 {
            consume(&bytes[..head]);
        }
        for chunk in bytes[head..].chunks(9) {
            consume(chunk);
        }
        if neg && !big.is_zero() {
            big.neg = true;
        }
        Some(big)
    }

    pub fn to_decimal_string(&self) -> String {
        if self.is_zero() {
            return "0".to_string();
        }
        const BASE: u32 = 1_000_000_000;
        let mut parts: Vec<String> = Vec::new();
        let mut cur = self.clone();
        while !cur.is_zero() {
            let rem = cur.divmod_small(BASE);
            parts.push(if cur.is_zero() {
                rem.to_string()
            } else {
                format!("{:09}", rem)
            });
        }
        let mut out = String::new();
        if self.neg {
            out.push('-');
        }
        out.push_str(&parts.into_iter().rev().collect::<String>());
        out
    }

    /// The value as `i64` when exact, `None` otherwise (Python ints are
    /// unbounded; `i64`-bound consumers clamp to their own domain).
    pub fn to_i64(&self) -> Option<i64> {
        if self.mag.len() > 2 {
            return None;
        }
        let u = if self.mag.is_empty() {
            0u64
        } else if self.mag.len() == 1 {
            self.mag[0] as u64
        } else {
            ((self.mag[1] as u64) << 32) | self.mag[0] as u64
        };
        if self.neg {
            if u <= (i64::MAX as u64) + 1 {
                // u == 2^63 wraps to i64::MIN, which is exactly -u.
                Some((u as i64).wrapping_neg())
            } else {
                None
            }
        } else if u <= i64::MAX as u64 {
            Some(u as i64)
        } else {
            None
        }
    }

    pub fn from_f64_trunc(f: f64) -> Option<Big> {
        if !f.is_finite() {
            return None;
        }
        let t = f.abs().trunc();
        if t == 0.0 {
            return Some(Big::zero());
        }
        let bits = t.to_bits();
        let biased = ((bits >> 52) & 0x7ff) as i64;
        let frac = bits & 0xF_FFFF_FFFF_FFFF;
        let (m, e) = if biased == 0 {
            (frac, -1074i64)
        } else {
            (frac | (1u64 << 52), biased - 1075)
        };
        let mut big = Big::from_u64(m);
        if e >= 0 {
            big.shl_bits(e as u32);
        } else {
            big.shr_bits((-e) as u32);
        }
        big.neg = f < 0.0;
        Some(big)
    }

    fn normalize(&mut self) {
        while self.mag.last() == Some(&0) {
            self.mag.pop();
        }
        if self.mag.is_empty() {
            self.neg = false;
        }
    }

    fn mul_add_small(&mut self, mul: u32, add: u32) {
        let mut carry = add as u64;
        for limb in self.mag.iter_mut() {
            let v = (*limb as u64) * (mul as u64) + carry;
            *limb = v as u32;
            carry = v >> 32;
        }
        if carry != 0 {
            self.mag.push(carry as u32);
        }
        self.normalize();
    }

    /// `self = self / m`, returns the remainder (0 ≤ m < 2^31).
    fn divmod_small(&mut self, m: u32) -> u32 {
        let mut rem: u64 = 0;
        for limb in self.mag.iter_mut().rev() {
            let cur = (rem << 32) | *limb as u64;
            *limb = (cur / m as u64) as u32;
            rem = cur % m as u64;
        }
        self.normalize();
        rem as u32
    }

    pub(crate) fn shl_bits(&mut self, n: u32) {
        if self.is_zero() || n == 0 {
            return;
        }
        let limbs = (n / 32) as usize;
        let bits = n % 32;
        if bits > 0 {
            let mut carry = 0u32;
            for limb in self.mag.iter_mut() {
                let new_carry = *limb >> (32 - bits);
                *limb = (*limb << bits) | carry;
                carry = new_carry;
            }
            if carry != 0 {
                self.mag.push(carry);
            }
        }
        if limbs > 0 {
            self.mag.splice(0..0, std::iter::repeat(0u32).take(limbs));
        }
        self.normalize();
    }

    /// Shift right dropping low bits — only used where the dropped bits are
    /// known zero (exact f64 decompositions).
    fn shr_bits(&mut self, n: u32) {
        let limbs = (n / 32) as usize;
        let bits = n % 32;
        if limbs >= self.mag.len() {
            self.mag.clear();
        } else if bits > 0 {
            let new_len = self.mag.len() - limbs;
            for i in 0..new_len {
                let src = i + limbs;
                let mut v = self.mag[src] >> bits;
                if src + 1 < self.mag.len() {
                    v |= self.mag[src + 1] << (32 - bits);
                }
                self.mag[i] = v;
            }
            self.mag.truncate(new_len);
        } else {
            self.mag.drain(0..limbs);
        }
        self.normalize();
    }

    fn bit_len(&self) -> usize {
        match self.mag.last() {
            None => 0,
            Some(&top) => 32 * self.mag.len() - top.leading_zeros() as usize,
        }
    }

    fn bit(&self, i: usize) -> bool {
        self.mag.get(i / 32).map(|l| (l >> (i % 32)) & 1 == 1).unwrap_or(false)
    }

    /// Magnitude compare (signs ignored — division works on magnitudes).
    fn cmp_mag(&self, other: &Big) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        if self.mag.len() != other.mag.len() {
            return self.mag.len().cmp(&other.mag.len());
        }
        for i in (0..self.mag.len()).rev() {
            match self.mag[i].cmp(&other.mag[i]) {
                Ordering::Equal => continue,
                ord => return ord,
            }
        }
        Ordering::Equal
    }

    /// `rem = rem * 2 + bit` (bit ∈ {0,1}); magnitude only.
    fn shl1_or(&mut self, bit: bool) {
        let mut carry = if bit { 1u32 } else { 0 };
        for limb in self.mag.iter_mut() {
            let new_carry = *limb >> 31;
            *limb = (*limb << 1) | carry;
            carry = new_carry;
        }
        if carry != 0 {
            self.mag.push(carry);
        }
        self.normalize();
    }

    /// `self -= other` on magnitudes; requires `self >= other` (division
    /// invariant: remainder < divisor).
    fn sub_assign_mag(&mut self, other: &Big) {
        let mut borrow = 0i64;
        for i in 0..self.mag.len() {
            let o = other.mag.get(i).copied().unwrap_or(0) as i64;
            let v = self.mag[i] as i64 - o - borrow;
            if v < 0 {
                self.mag[i] = (v + (1i64 << 32)) as u32;
                borrow = 1;
            } else {
                self.mag[i] = v as u32;
                borrow = 0;
            }
        }
        self.normalize();
    }
}

pub fn big_div_round_f64(a: &Big, b: &Big) -> Result<f64, BigDivError> {
    use std::cmp::Ordering;
    let neg = a.neg != b.neg;
    let sign_bit: u64 = if neg { 1u64 << 63 } else { 0 };
    if a.is_zero() {
        return Ok(f64::from_bits(sign_bit)); // ±0.0
    }
    if b.is_zero() {
        return Err(BigDivError::ZeroDivision);
    }
    let la = a.bit_len();

    // Long-division producing the top 55 significant quotient bits plus a
    // sticky flag for everything below. Integer phase walks the bits of |a|;
    // the fractional phase (only when the quotient < 2^54-ish) continues
    // doubling the remainder — it terminates because the remainder is
    // nonzero at that point and doubles strictly toward the divisor.
    let mut rem = Big::zero();
    let mut h55: u64 = 0;
    let mut collected = 0u32;
    let mut first_pos: Option<i64> = None;
    let mut sticky_int = false;
    for i in (0..la).rev() {
        rem.shl1_or(a.bit(i));
        let mut q = false;
        if rem.cmp_mag(b) != Ordering::Less {
            rem.sub_assign_mag(b);
            q = true;
        }
        if q || first_pos.is_some() {
            if first_pos.is_none() {
                first_pos = Some(i as i64);
            }
            collected += 1;
            if collected <= 55 {
                h55 = (h55 << 1) | q as u64;
            } else if q {
                sticky_int = true;
            }
        }
    }
    if collected < 55 {
        let mut pos = -1i64;
        while collected < 55 {
            rem.shl1_or(false);
            let mut q = false;
            if rem.cmp_mag(b) != Ordering::Less {
                rem.sub_assign_mag(b);
                q = true;
            }
            if q || first_pos.is_some() {
                if first_pos.is_none() {
                    first_pos = Some(pos);
                }
                collected += 1;
                h55 = (h55 << 1) | q as u64;
            }
            pos -= 1;
        }
    }
    let sticky = sticky_int || !rem.is_zero();
    let first = first_pos.unwrap_or(0); // |a| > 0 guarantees a significant bit
    let e55 = first - 54;
    let k = e55 + 1074; // value in units of the smallest subnormal 2^-1074

    // Normal iff value ≥ (2^52 - 1/2) units, i.e. it rounds to a normal float
    // (the tie at exactly half rounds up to 2^-1022 — mantissa even). With
    // h55 ≥ 2^54 the comparison needs no epsilon: subnormal implies
    // h55·2^k < 2^52 - 1/2 < 2^52 and the h55/sticky bits below decide.
    let normal = if k >= 0 {
        true
    } else if 52 - k > 64 {
        // RHS ≥ 2^64 > h55 < 2^55: strictly subnormal territory.
        false
    } else {
        let hi_pow = (52 - k) as u32;
        let lo_pow = (-k - 1) as u32;
        (h55 as u128) >= (1u128 << hi_pow) - (1u128 << lo_pow)
    };

    if normal {
        // Round the 55-bit window to 53 bits (guard = second-lowest bit,
        // half = its weight; lowest bit + sticky break exact ties to even).
        let mut h53 = h55 >> 2;
        let low2 = h55 & 3;
        if low2 == 3 || (low2 == 2 && (sticky || (h53 & 1) == 1)) {
            h53 += 1;
        }
        let mut e1 = e55 + 2;
        if h53 >= 1u64 << 53 {
            h53 >>= 1;
            e1 += 1;
        }
        if e1 > 971 {
            // Quotient rounds to ≥ 2^1024 — CPython raises instead.
            return Err(BigDivError::Overflow);
        }
        if e1 == -1075 {
            return Ok(f64::from_bits((1u64 << 52) | sign_bit));
        }
        let bits = (((e1 + 1075) as u64) << 52) | (h53 - (1u64 << 52));
        Ok(f64::from_bits(bits | sign_bit))
    } else {
        let sh = (-k) as u32;
        if sh > 55 {
            // value < 2^55·2^-56 < half the smallest subnormal → rounds to 0.
            return Ok(f64::from_bits(sign_bit));
        }
        let h2 = (h55 >> sh) as u128;
        let j = (h55 as u128) & ((1u128 << sh) - 1);
        let half = 1u128 << (sh - 1);
        let mut m = h2;
        if j > half || (j == half && (sticky || (h2 & 1) == 1)) {
            m += 1;
        }
        if m == 0 {
            return Ok(f64::from_bits(sign_bit));
        }
        // m ≤ 2^52 (m = 2^52 encodes the round-up-to-2^-1022 boundary case).
        Ok(f64::from_bits((m as u64) | sign_bit))
        } // else
    } // fn
} // end of pub mod big

#[cfg(test)]
mod tests {
    use super::*;
    use super::big::{big_div_round_f64, Big, BigDivError};
    use serde_json::json;

    fn p(text: &str) -> Value {
        parse(text).unwrap_or_else(|_| panic!("parse failed: {text}"))
    }

    fn dump_val(v: Value) -> String {
        dump(&v)
    }

    // ---------------------------------------------------------- parse: numbers
    #[test]
    fn parse_nan_infinity_literals() {
        assert_eq!(dump_val(p("NaN")), "NaN");
        assert_eq!(dump_val(p("Infinity")), "Infinity");
        assert_eq!(dump_val(p("-Infinity")), "-Infinity");
        assert_eq!(dump_val(p("  NaN  ")), "NaN");
        assert_eq!(dump_val(p(r#"{"a":NaN}"#)), r#"{"a":NaN}"#);
        assert_eq!(dump_val(p(r#"{"a":[NaN,Infinity]}"#)), r#"{"a":[NaN,Infinity]}"#);
        // "NaN" inside a string is data, not a literal.
        assert_eq!(dump_val(p(r#"{"a":"NaN"}"#)), r#"{"a":"NaN"}"#);
        // A literal must be delimiter-terminated (Python: Expecting ',').
        assert!(parse(r#"{"a":Infinityx}"#).is_err());
        assert!(parse(r#"{"a":NaN.x}"#).is_err());
    }

    #[test]
    fn parse_float_overflow_underflow() {
        assert_eq!(dump_val(p("1e999")), "Infinity");
        assert_eq!(dump_val(p("-1e999")), "-Infinity");
        assert_eq!(dump_val(p("1.7976931348623157e309")), "Infinity");
        assert_eq!(dump_val(p("1.7976931348623159e309")), "Infinity");
        assert_eq!(dump_val(p("1e-999")), "0.0");
        assert_eq!(dump_val(p("-1e-999")), "-0.0");
        assert_eq!(dump_val(p("5e-324")), "5e-324");
        assert_eq!(dump_val(p("2.5e-324")), "5e-324"); // nearest subnormal
    }

    #[test]
    fn parse_float_repr_shapes() {
        assert_eq!(dump_val(p("1e30")), "1e+30");
        assert_eq!(dump_val(p("1e+30")), "1e+30");
        assert_eq!(dump_val(p("1E5")), "100000.0");
        assert_eq!(dump_val(p("1e-7")), "1e-07");
        assert_eq!(dump_val(p("1.5e-7")), "1.5e-07");
        assert_eq!(dump_val(p("1e-5")), "1e-05");
        assert_eq!(dump_val(p("0.0001")), "0.0001");
        assert_eq!(dump_val(p("1e15")), "1000000000000000.0");
        assert_eq!(dump_val(p("1e16")), "1e+16");
        assert_eq!(dump_val(p("1e308")), "1e+308");
        assert_eq!(dump_val(p("1.50")), "1.5");
        assert_eq!(dump_val(p("0.0")), "0.0");
        assert_eq!(dump_val(p("-0.0")), "-0.0");
        assert_eq!(dump_val(p("2500000000000.0")), "2500000000000.0");
    }

    // ------------------------------------------------------------ parse: ints
    #[test]
    fn parse_bigints_verbatim() {
        for (token, expect) in [
            ("123456789012345678901234567890", "123456789012345678901234567890"),
            ("18446744073709551616", "18446744073709551616"),          // 2^64
            ("9223372036854775807", "9223372036854775807"),            // 2^63-1
            ("9223372036854775808", "9223372036854775808"),            // 2^63
            ("18446744073709551615", "18446744073709551615"),          // u64::MAX
            ("18446744073709551617", "18446744073709551617"),          // u64::MAX+1
            ("999999999999999999999999", "999999999999999999999999"),
            ("-100000000000000000000", "-100000000000000000000"),
            ("-9223372036854775809", "-9223372036854775809"),
            ("10", "10"),
            ("-0", "0"), // json.loads("-0") == 0
        ] {
            assert_eq!(dump_val(p(token)), expect, "token {token}");
            assert_eq!(dump_val(p(&format!(r#"{{"a":{token}}}"#))), format!(r#"{{"a":{expect}}}"#));
        }
        // Leading zeros are invalid JSON (Python: Expecting ',' delimiter).
        assert!(parse("{\"a\":01}").is_err());
        assert!(parse("{\"a\":01.5}").is_err());
    }

    #[test]
    fn number_helpers() {
        let big = number_from_token("123456789012345678901234567890").unwrap();
        assert_eq!(number_kind(&big), NumKind::Int);
        assert_eq!(py_repr_number(&big), "123456789012345678901234567890");
        assert!(number_truthy(&big));
        assert_eq!(number_type_name(&big), "int");
        assert_eq!(int_ge(&big, 500), Some(true));
        assert_eq!(int_in_range(&big, 400, 500), Some(false));

        let nan = number_from_token("NaN").unwrap();
        assert_eq!(number_kind(&nan), NumKind::Special);
        assert_eq!(py_repr_number(&nan), "nan");
        assert!(number_truthy(&nan)); // bool(NaN) is True
        assert_eq!(number_type_name(&nan), "float");
        assert_eq!(int_ge(&nan, 500), None); // not an int

        let inf = number_from_token("-Infinity").unwrap();
        assert_eq!(py_repr_number(&inf), "-inf");
        assert!(number_truthy(&inf));

        let zero = number_from_token("0").unwrap();
        assert!(!number_truthy(&zero));
        let zero_f = number_from_token("0.0").unwrap();
        assert!(!number_truthy(&zero_f));

        let neg_big = number_from_token("-100000000000000000000").unwrap();
        assert_eq!(int_ge(&neg_big, 500), Some(false));
        assert_eq!(int_in_range(&neg_big, 400, 500), Some(false));
    }

    // -------------------------------------------------------- parse: surrogates
    #[test]
    fn parse_lone_surrogates_and_pairs() {
        // Valid pair combines into the astral char.
        assert_eq!(p(r#""\ud83d\ude00""#), json!("\u{1f600}"));
        // Lone surrogates are stored via the NUL marker and never crash the
        // parse itself (Python json.loads accepts them).
        let v = p(r#""\ud800""#);
        assert!(matches!(v, Value::String(_)));
        assert!(find_surrogate_mark(v.as_str().unwrap()).is_some());
        let v2 = p(r#""\udc00\ud800""#); // low-then-high: two loners
        assert!(find_surrogate_mark(v2.as_str().unwrap()).is_some());
        let v3 = p(r#""\ud800\ud800""#); // high-then-high: two loners
        assert!(find_surrogate_mark(v3.as_str().unwrap()).is_some());
        let v4 = p(r#""\ud800x""#); // high followed by non-escape: lone
        assert!(find_surrogate_mark(v4.as_str().unwrap()).is_some());
        // A real NUL via \u0000 must not be mistaken for a marker.
        let v5 = p(r#""\u0000""#);
        assert!(find_surrogate_mark(v5.as_str().unwrap()).is_none());
        // Real NUL followed by text that LOOKS like a marker.
        let v6 = p(r#""\u0000ud800""#);
        assert!(find_surrogate_mark(v6.as_str().unwrap()).is_none());
    }

    #[test]
    fn surrogate_markers_round_trip_through_dump() {
        // Real NUL: stored doubled, dumped as the \u0000 escape like Python.
        let v = p(r#""\u0000ud800""#);
        assert_eq!(dump(&v), "\"\\u0000ud800\"");
        // Valid pair dumps as the raw emoji (ensure_ascii=False).
        let v2 = p(r#""\ud83d\ude00""#);
        assert_eq!(dump(&v2), "\"\u{1f600}\"");
    }

    #[test]
    fn collapse_doubled_nul_for_disk_checks_nul_runs() {
        assert_eq!(collapse_doubled_nul_for_disk("k: ab"), "k: ab");
        // A single (non-doubled) storage NUL is not a real-NUL pair: kept.
        assert_eq!(collapse_doubled_nul_for_disk("k: a\u{0}b"), "k: a\u{0}b");
        // Runs 1..4 (storage 2..8 NUL chars -> 1..4 disk chars).
        assert_eq!(collapse_doubled_nul_for_disk("a\u{0}\u{0}b"), "a\u{0}b");
        assert_eq!(
            collapse_doubled_nul_for_disk("a\u{0}\u{0}\u{0}\u{0}b"),
            "a\u{0}\u{0}b"
        );
        assert_eq!(
            collapse_doubled_nul_for_disk("a\u{0}\u{0}\u{0}\u{0}\u{0}\u{0}b"),
            "a\u{0}\u{0}\u{0}b"
        );
        assert_eq!(
            collapse_doubled_nul_for_disk(
                "a\u{0}\u{0}\u{0}\u{0}\u{0}\u{0}\u{0}\u{0}b"
            ),
            "a\u{0}\u{0}\u{0}\u{0}b"
        );
        // Real doubled NUL followed by literal `ud800` text collapses only the doubled NUL.
        assert_eq!(
            collapse_doubled_nul_for_disk("\u{0}\u{0}ud800"),
            "\u{0}ud800"
        );
        // Lone-surrogate markers remain untouched here because callers reject them before writing.
        let marker = "\u{0}ud800";
        assert_eq!(collapse_doubled_nul_for_disk(marker), marker);
    }

    #[test]
    fn line_surrogate_error_positions() {
        // `... can't encode character '\ud800' in position 1: ...`
        let line = dump(&p(r#"{"a":"\ud800"}"#));
        let msg = line_surrogate_error(&line).unwrap();
        assert_eq!(
            msg,
            "UnicodeEncodeError: 'utf-8' codec can't encode character '\\ud800' in position 6: surrogates not allowed"
        );
        // Run of consecutive surrogates: `characters in position 1-2`.
        let line2 = dump(&p(r#"{"a":"\ud800\ud800"}"#));
        let msg2 = line_surrogate_error(&line2).unwrap();
        assert_eq!(
            msg2,
            "UnicodeEncodeError: 'utf-8' codec can't encode characters in position 6-7: surrogates not allowed"
        );
        // Lone surrogate inside a longer string: position counts chars.
        let line3 = dump(&p(r#"{"a":"lone \ud800 mid"}"#));
        let msg3 = line_surrogate_error(&line3).unwrap();
        assert_eq!(
            msg3,
            "UnicodeEncodeError: 'utf-8' codec can't encode character '\\ud800' in position 11: surrogates not allowed"
        );
        // A clean line has no surrogate error.
        assert!(line_surrogate_error(r#"{"a":"ok"}"#).is_none());
    }

    #[test]
    fn stdout_encode_error_cases() {
        assert!(stdout_encode_error("{\"k\":\"\u{0}udc80\"}").is_none());
        let msg = stdout_encode_error("{\"k\":\"\u{0}ud800\"}").unwrap();
        assert_eq!(
            msg,
            "UnicodeEncodeError: 'utf-8' codec can't encode character '\\ud800' in position 6: surrogates not allowed"
        );
        // A DC80-DCFF marker before the error shifts the decoded position
        let msg = stdout_encode_error("{\"k\":\"\u{0}udc80\u{0}ud800\"}").unwrap();
        assert_eq!(
            msg,
            "UnicodeEncodeError: 'utf-8' codec can't encode character '\\ud800' in position 7: surrogates not allowed"
        );
        let msg = stdout_encode_error("{\"k\":\"\u{0}ud800\u{0}ud800\"}").unwrap();
        assert_eq!(
            msg,
            "UnicodeEncodeError: 'utf-8' codec can't encode characters in position 6-7: surrogates not allowed"
        );
        // A real NUL (doubled NUL storage) encodes fine and does not start a
        // run; it also ends one.
        assert!(stdout_encode_error("\u{0}\u{0}\u{0}ud800").is_some());
        assert!(stdout_encode_error("\u{0}\u{0}ok").is_none());
        assert!(stdout_encode_error("{\"a\":\"ok\"}").is_none());
    }

    #[test]
    fn stdout_encode_cases() {
        assert_eq!(stdout_encode("a\u{0}b"), b"a\x00b");
        assert_eq!(stdout_encode("a\u{0}\u{0}b"), b"a\x00\x00b");
        assert_eq!(stdout_encode("a\u{0}\u{0}\u{0}\u{0}b"), b"a\x00\x00\x00\x00b");
        assert_eq!(stdout_encode("{\"k\":\"\u{0}udc80\"}"), b"{\"k\":\"\x80\"}");
        // Non-encodable markers were refused upstream; the encoder must not
        // silently re-interpret them (they pass through as storage text).
        assert_eq!(stdout_encode("\u{0}ud800"), "\u{0}ud800".as_bytes());
        // The marker scan is greedy like stdout_encode_error's: a real NUL
        // followed by "uXXXX" hex text is judged (and encoded) as a marker.
        assert_eq!(stdout_encode("\u{0}udcff"), b"\xff");
    }

    #[test]
    fn dump_pydantic_nonfinite_becomes_null() {
        let v = p(r#"{"source_metadata":{"n":NaN,"i":Infinity,"ni":-Infinity,"inf":1e999,"t":1e-999}}"#);
        let out = dump_pydantic(&v).unwrap();
        assert_eq!(
            out,
            r#"{"source_metadata":{"n":null,"i":null,"ni":null,"inf":null,"t":0.0}}"#
        );
        let v2 = p(r#"{"source_metadata":{"big":1000000000000000000000000000000}}"#);
        assert_eq!(
            dump_pydantic(&v2).unwrap(),
            r#"{"source_metadata":{"big":1000000000000000000000000000000}}"#
        );
    }

    #[test]
    fn dump_pydantic_surrogate_error() {
        let v = p(r#"{"project_name":"lone \ud800 surrogate"}"#);
        let err = dump_pydantic(&v).unwrap_err();
        match err {
            DumpError::PydanticSerialization { message } => assert_eq!(
                message,
                "Error serializing to JSON: UnicodeEncodeError: 'utf-8' codec can't encode character '\\ud800' in position 5: surrogates not allowed"
            ),
        }
        let v2 = p(r#"{"summary":"sur \udffe rogue"}"#);
        match dump_pydantic(&v2).unwrap_err() {
            DumpError::PydanticSerialization { message } => assert_eq!(
                message,
                "Error serializing to JSON: UnicodeEncodeError: 'utf-8' codec can't encode character '\\udffe' in position 4: surrogates not allowed"
            ),
        }
        // Nested field error: `source_metadata.s` at position 0.
        let v3 = p(r#"{"source_metadata":{"s":"\ud800"}}"#);
        match dump_pydantic(&v3).unwrap_err() {
            DumpError::PydanticSerialization { message } => assert_eq!(
                message,
                "Error serializing to JSON: UnicodeEncodeError: 'utf-8' codec can't encode character '\\ud800' in position 0: surrogates not allowed"
            ),
        }
    }

    // -------------------------------------------------- parse: acceptance edges
    #[test]
    fn parse_rejects_strict_json_shapes() {
        for bad in [
            "not json", "", "{", "[1,]", "\"unterminated", "nul", "{\"a\":}",
            "{\"a\" 1}", "[]]", "{\"a\":1,}", "{5}", "[", "{\"a\": 1", "[1 2]",
            "{'k':1}", "{\"k\": 'v'}", "Infinity", "-Infinity", "NaN",
        ] {
            if matches!(bad, "Infinity" | "-Infinity" | "NaN") {
                assert!(parse(bad).is_ok());
            } else {
                assert!(parse(bad).is_err(), "expected reject: {bad:?}");
            }
        }
        // Python-legal float forms serde rejects: `1.` ends the int and the
        // dot becomes a delimiter error.
        assert!(parse("1.").is_err());
        assert!(parse("{\"a\":1.}").is_err());
        assert!(parse("{\"a\":.5}").is_err());
        assert!(parse("{\"a\":1.e5}").is_err());
        // Extra data / trailing commas.
        assert!(parse("1 2").is_err());
        assert!(parse("[1,2,]").is_err());
        // Raw control characters inside strings are rejected.
        assert!(parse("\"a\nb\"").is_err());
        // Invalid escapes.
        assert!(parse(r#""\x41""#).is_err());
        assert!(parse(r#""\u12""#).is_err());
        // BOM.
        assert!(parse("\u{feff}1").is_err());
        // Duplicate keys: last wins.
        assert_eq!(dump_val(p("{\"dup\":1,\"dup\":2}")), r#"{"dup":2}"#);
    }

    #[test]
    fn parse_plain_scalars_and_containers() {
        assert_eq!(dump_val(p("null")), "null");
        assert_eq!(dump_val(p("true")), "true");
        assert_eq!(dump_val(p("42")), "42");
        assert_eq!(dump_val(p("\"str\"")), "\"str\"");
        assert_eq!(dump_val(p("[1,2,3]")), "[1,2,3]");
        assert_eq!(dump_val(p("{\"a\":1,\"b\":[true,null]}")), "{\"a\":1,\"b\":[true,null]}");
        // Escapes.
        assert_eq!(dump_val(p(r#""a\"b\\c\/d\b\f\n\r\te""#)), "\"a\\\"b\\\\c/d\\b\\f\\n\\r\\te\"");
        // Non-ASCII stays raw (ensure_ascii=False).
        assert_eq!(dump_val(p("\"ä日本語🏠\"")), "\"ä日本語🏠\"");
        // DEL stays raw with ensure_ascii=False.
        assert_eq!(dump_val(p("\"\u{7f}\"")), "\"\u{7f}\"");
        // Empty containers.
        assert_eq!(dump_val(p("{}")), "{}");
        assert_eq!(dump_val(p("[]")), "[]");
    }

    #[test]
    fn number_from_f64_py_stores_python_repr() {
        let cases: &[(f64, &str)] = &[
            (1e-9, "1e-09"),
            (1e-5, "1e-05"),
            (1e-7, "1e-07"),
            (1.5e-8, "1.5e-08"),
            (3e-7, "3e-07"),
            (1.0 / 9e7, "1.1111111111111112e-08"),
            (3.3333333333333334e-08, "3.3333333333333334e-08"),
            (1e-17, "1e-17"),
            (1e-10, "1e-10"),
            (1e10, "10000000000.0"),
            (1e15, "1000000000000000.0"),
            (1e16, "1e+16"),
            (1e30, "1e+30"),
            (1e21, "1e+21"),
            (30.0, "30.0"),
            (4.25, "4.25"),
            (0.5, "0.5"),
            (12.345, "12.345"),
        ];
        for (value, text) in cases {
            let n = number_from_f64_py(*value);
            assert_eq!(n.as_str(), *text, "stored text for {}", value);
            assert_eq!(number_kind(&n), NumKind::Float);
        }
        assert_eq!(number_from_f64_py(f64::NAN).as_str(), "NaN");
        assert_eq!(number_from_f64_py(f64::INFINITY).as_str(), "Infinity");
        assert_eq!(number_from_f64_py(f64::NEG_INFINITY).as_str(), "-Infinity");
        // Round-trip: as_f64 keeps the exact value.
        assert_eq!(number_from_f64_py(0.1).as_f64(), Some(0.1));
    }

    #[test]
    fn py_repr_f64_matches_python() {
        assert_eq!(py_repr_f64(24.0), "24.0");
        assert_eq!(py_repr_f64(0.1), "0.1");
        assert_eq!(py_repr_f64(2.0 / 3.0), "0.6666666666666666");
        assert_eq!(py_repr_f64(1e21), "1e+21");
        assert_eq!(py_repr_f64(1.5e-7), "1.5e-07");
        assert_eq!(py_repr_f64(0.0001), "0.0001");
        assert_eq!(py_repr_f64(0.00001), "1e-05");
        assert_eq!(py_repr_f64(1e15), "1000000000000000.0");
        assert_eq!(py_repr_f64(1e16), "1e+16");
        assert_eq!(py_repr_f64(1e30), "1e+30");
        assert_eq!(py_repr_f64(1e-7), "1e-07");
        assert_eq!(py_repr_f64(-0.0), "-0.0");
        assert_eq!(py_repr_f64(0.0), "0.0");
        assert_eq!(py_repr_f64(f64::NAN), "nan");
        assert_eq!(py_repr_f64(f64::INFINITY), "inf");
        assert_eq!(py_repr_f64(f64::NEG_INFINITY), "-inf");
        assert_eq!(py_repr_f64(5e-324), "5e-324");
    }

    #[test]
    fn number_from_f64_py_marks_nonfinite() {
        let n = number_from_f64_py(f64::NAN);
        assert_eq!(number_raw(&n), "NaN");
        let n2 = number_from_f64_py(f64::INFINITY);
        assert_eq!(number_raw(&n2), "Infinity");
        let n3 = number_from_f64_py(f64::NEG_INFINITY);
        assert_eq!(number_raw(&n3), "-Infinity");
        let n4 = number_from_f64_py(1.5);
        assert_eq!(number_raw(&n4), "1.5");
    }

    #[test]
    fn f64_coercion_markers_dump_passthrough_and_pydantic() {
        let finite = Value::Number(number_from_f64_py(30.0));
        assert_eq!(dump(&finite), "30.0");
        for (f, token) in [
            (f64::NAN, "NaN"),
            (f64::INFINITY, "Infinity"),
            (f64::NEG_INFINITY, "-Infinity"),
        ] {
            let v = Value::Object(
                [("timeout".to_string(), Value::Number(number_from_f64_py(f)))]
                    .into_iter()
                    .collect(),
            );
            assert_eq!(dump(&v), format!(r#"{{"timeout":{token}}}"#));
            // Pydantic flavor keeps non-finite → null; finite untouched.
            assert_eq!(dump_pydantic(&v).unwrap(), r#"{"timeout":null}"#);
        }
        let big = Value::Number(number_from_token("100000000000000000000").unwrap());
        assert_eq!(dump(&big), "100000000000000000000");
        assert_eq!(dump_pydantic(&big).unwrap(), "100000000000000000000");
    }


    /// Verify arbitrary-precision integer division rounding matches Python `repr(a / b)`.
    fn div_repr(a: &str, b: &str) -> String {
        let pa = Big::parse_signed_digits(a).unwrap();
        let pb = Big::parse_signed_digits(b).unwrap();
        match big_div_round_f64(&pa, &pb) {
            Ok(f) => py_repr_f64(f),
            Err(e) => format!("Err({:?})", e),
        }
    }

    #[test]
    fn big_parse_and_format() {
        let p = Big::parse_signed_digits;
        assert_eq!(p("100000000000000000000").unwrap().to_decimal_string(), "100000000000000000000");
        assert_eq!(
            p("123456789012345678901234567890").unwrap().to_decimal_string(),
            "123456789012345678901234567890"
        );
        assert_eq!(p("-100000000000000000000").unwrap().to_decimal_string(), "-100000000000000000000");
        assert_eq!(p("+7").unwrap().to_decimal_string(), "7");
        assert_eq!(p("-0").unwrap().to_decimal_string(), "0");
        assert_eq!(p("000").unwrap().to_decimal_string(), "0");
        assert_eq!(p("0").unwrap().to_decimal_string(), "0");
        assert!(p("").is_none());
        assert!(p("5.5").is_none());
        assert!(p("0x10").is_none());
        assert!(p("12a").is_none());
        // i64 boundaries (Python ints are unbounded; to_i64 clamps to None).
        assert_eq!(p("9223372036854775807").unwrap().to_i64(), Some(i64::MAX));
        assert_eq!(p("-9223372036854775808").unwrap().to_i64(), Some(i64::MIN));
        assert_eq!(p("9223372036854775808").unwrap().to_i64(), None);
        assert_eq!(p("-9223372036854775809").unwrap().to_i64(), None);
        assert_eq!(p("100000000000000000000").unwrap().to_i64(), None);
        assert_eq!(Big::from_i64(-5).to_decimal_string(), "-5");
        assert_eq!(Big::zero().to_decimal_string(), "0");
    }

    #[test]
    fn big_from_f64_trunc_matches_python_int() {
        assert_eq!(Big::from_f64_trunc(1e30).unwrap().to_decimal_string(), "1000000000000000019884624838656");
        assert_eq!(Big::from_f64_trunc(-1e30).unwrap().to_decimal_string(), "-1000000000000000019884624838656");
        assert_eq!(Big::from_f64_trunc(5.9).unwrap().to_decimal_string(), "5");
        assert_eq!(Big::from_f64_trunc(-5.9).unwrap().to_decimal_string(), "-5");
        assert_eq!(Big::from_f64_trunc(0.5).unwrap().to_decimal_string(), "0");
        assert_eq!(Big::from_f64_trunc(-0.0).unwrap().to_decimal_string(), "0");
        assert_eq!(Big::from_f64_trunc(1e15).unwrap().to_decimal_string(), "1000000000000000");
        assert_eq!(Big::from_f64_trunc(18446744073709551616.0).unwrap().to_decimal_string(), "18446744073709551616");
        assert_eq!(Big::from_f64_trunc(9007199254740993.0).unwrap().to_decimal_string(), "9007199254740992");
        assert_eq!(Big::from_f64_trunc(f64::NAN), None);
        assert_eq!(Big::from_f64_trunc(f64::INFINITY), None);
    }

    #[test]
    fn big_div_single_rounding() {
        // Every expected string is the byte-exact Python 3.14 output
        // computed, not transcribed.
        let pow2 = |e: u32| {
            let mut b = Big::from_u64(1);
            b.shl_bits(e);
            b.to_decimal_string()
        };
        assert_eq!(pow2(10), "1024"); // sanity of the helper itself
        let p66 = pow2(66);
        let p1074 = pow2(1074); // smallest subnormal grid unit
        let p1075 = pow2(1075);
        let p1076 = pow2(1076);
        assert_eq!(div_repr("1", "3"), "0.3333333333333333");
        assert_eq!(div_repr("2", "3"), "0.6666666666666666");
        assert_eq!(div_repr("7", "1"), "7.0");
        assert_eq!(div_repr("2", "5"), "0.4");
        assert_eq!(div_repr("-1", "2"), "-0.5");
        assert_eq!(div_repr("1", "1000000000000000"), "1e-15");
        assert_eq!(div_repr("1", "100000000000000000000000"), "1e-23");
        assert_eq!(div_repr("1", "1000000000000000000000000000000"), "1e-30");
        let e158 = format!("1{}", "0".repeat(158));
        assert_eq!(div_repr("1", &e158), "1e-158");
        assert_eq!(div_repr("3", &e158), "3e-158");
        assert_eq!(div_repr(&e158, &e158), "1.0");
        assert_eq!(div_repr("1", "9007199254740992"), "1.1102230246251565e-16");
        assert_eq!(div_repr("1", "9007199254740993"), "1.1102230246251564e-16");
        assert_eq!(div_repr("1", "9007199274740993"), "1.1102230221599661e-16");
        assert_eq!(div_repr("9007199254740992", "9007199254740993"), "0.9999999999999999");
        assert_eq!(div_repr("100000000000000000000", "1000000000000000000001"), "0.1");
        assert_eq!(div_repr("1000000000000000000001", "100000000000000000000"), "10.0");
        assert_eq!(div_repr("1", "18446744073709551616"), "5.421010862427522e-20");
        assert_eq!(div_repr("1", "18446744073709551617"), "5.421010862427522e-20");
        assert_eq!(div_repr("4294967296", "18446744073709551616"), "2.3283064365386963e-10");
        assert_eq!(div_repr("1", "123456789012345678901234567890"), "8.1000000729e-30");
        assert_eq!(div_repr("100000000000000000000000", "2"), "5e+22");
        assert_eq!(div_repr("5", &p66), "6.776263578034403e-20");
        assert_eq!(div_repr("3", &p66), "4.0657581468206416e-20");
        assert_eq!(div_repr("1", "1000000000000000019884624838656"), "9.999999999999999e-31");
        assert_eq!(div_repr("1", &p1074), "5e-324");
        assert_eq!(div_repr("1", &p1075), "0.0");
        assert_eq!(div_repr("3", &p1075), "1e-323");
        // (2^53-1)/2^1075 = (2^52-0.5)U tie → up; (2^54-1)/2^1076 =
        // (2^52-0.25)U → up; (2^53-2)/2^1075 = (2^52-1)U exact;
        // (2^53+1)/2^1075 = (2^52+0.5)U tie → even; (2^53+2)/2^1075 → +1U.
        assert_eq!(div_repr("9007199254740991", &p1075), "2.2250738585072014e-308");
        assert_eq!(div_repr("18014398509481983", &p1076), "2.2250738585072014e-308");
        assert_eq!(div_repr("9007199254740990", &p1075), "2.225073858507201e-308");
        assert_eq!(div_repr("9007199254740993", &p1075), "2.2250738585072014e-308");
        assert_eq!(div_repr("9007199254740994", &p1075), "2.225073858507202e-308");
        assert_eq!(div_repr("9007199254740993", "1"), "9007199254740992.0");
        assert_eq!(div_repr("9007199254740993", "2"), "4503599627370496.0");
        let max_float = "179769313486231570814527423731704356798070567525844996598917476803157260780028538760589558632766878171540458953514382464234321326889464182768467546703537516986049910576551282076245490090389328944075868508455133942304583236903222948165808559332123348274797826204144723168738177180919299881250404026184124858368".to_string();
        let max_float_minus_1 = format!("{}7", &max_float[..max_float.len() - 1]);
        assert_eq!(div_repr(&max_float, "1"), "1.7976931348623157e+308");
        assert_eq!(div_repr(&max_float_minus_1, "1"), "1.7976931348623157e+308");
        let mid = "179769313486231580793728971405303415079934132710037826936173778980444968292764750946649017977587207096330286416692887910946555547851940402630657488671505820681908902000708383676273854845817711531764475730270069855571366959622842914819860834936475292719074168444365510704342711559699508093042880177904174497792".to_string();
        let mid_minus_1 = format!("{}1", &mid[..mid.len() - 1]);
        assert_eq!(div_repr(&mid, "1"), "Err(Overflow)");
        assert_eq!(div_repr(&mid_minus_1, "1"), "1.7976931348623157e+308");
        assert_eq!(div_repr(&format!("1{}", "0".repeat(308)), "1"), "1e+308");
        assert_eq!(div_repr(&format!("1{}", "0".repeat(400)), "1"), "Err(Overflow)");
        assert_eq!(div_repr("-1", &format!("1{}", "0".repeat(400))), "-0.0");
        assert_eq!(div_repr("-1", &format!("1{}", "0".repeat(320))), "-1e-320");
        assert_eq!(div_repr("1", &format!("1{}", "0".repeat(320))), "1e-320");
        assert_eq!(div_repr("0", "5"), "0.0");
    }


    fn err_text(doc: &str) -> String {
        match parse(doc) {
            Ok(_) => panic!("expected parse error: {doc:?}"),
            Err(e) => decode_error_text(&e, doc),
        }
    }

    #[test]
    fn decode_text_expecting_property_name() {
        assert_eq!(
            err_text("{"),
            "Expecting property name enclosed in double quotes: line 1 column 2 (char 1)"
        );
        assert_eq!(
            err_text("{'a':1}"),
            "Expecting property name enclosed in double quotes: line 1 column 2 (char 1)"
        );
        assert_eq!(
            err_text("{a:1}"),
            "Expecting property name enclosed in double quotes: line 1 column 2 (char 1)"
        );
        assert_eq!(
            err_text("{5:1}"),
            "Expecting property name enclosed in double quotes: line 1 column 2 (char 1)"
        );
        // EOF after a comma inside an object is a property-name error.
        assert_eq!(
            err_text("{\"a\":1,"),
            "Expecting property name enclosed in double quotes: line 1 column 8 (char 7)"
        );
        assert_eq!(
            err_text("{\"a\":1,,}"),
            "Expecting property name enclosed in double quotes: line 1 column 8 (char 7)"
        );
    }

    #[test]
    fn decode_text_expecting_delimiters() {
        assert_eq!(
            err_text("{\"a\""),
            "Expecting ':' delimiter: line 1 column 5 (char 4)"
        );
        assert_eq!(
            err_text("{\"a\" 1}"),
            "Expecting ':' delimiter: line 1 column 6 (char 5)"
        );
        assert_eq!(
            err_text("[{\"a\""),
            "Expecting ':' delimiter: line 1 column 6 (char 5)"
        );
        assert_eq!(
            err_text("{\"a\":1"),
            "Expecting ',' delimiter: line 1 column 7 (char 6)"
        );
        assert_eq!(
            err_text("{\"a\":01}"),
            "Expecting ',' delimiter: line 1 column 7 (char 6)"
        );
        assert_eq!(
            err_text("[1 2]"),
            "Expecting ',' delimiter: line 1 column 4 (char 3)"
        );
        assert_eq!(
            err_text("[1,2"),
            "Expecting ',' delimiter: line 1 column 5 (char 4)"
        );
        assert_eq!(
            err_text("[1,2}"),
            "Expecting ',' delimiter: line 1 column 5 (char 4)"
        );
        assert_eq!(
            err_text("[NaNx]"),
            "Expecting ',' delimiter: line 1 column 5 (char 4)"
        );
        assert_eq!(
            err_text("[trueX]"),
            "Expecting ',' delimiter: line 1 column 6 (char 5)"
        );
    }

    #[test]
    fn decode_text_trailing_comma_314() {
        assert_eq!(
            err_text("{\"a\":1,}"),
            "Illegal trailing comma before end of object: line 1 column 7 (char 6)"
        );
        assert_eq!(
            err_text("{\"a\":1 , }"),
            "Illegal trailing comma before end of object: line 1 column 8 (char 7)"
        );
        assert_eq!(
            err_text("[1,]"),
            "Illegal trailing comma before end of array: line 1 column 3 (char 2)"
        );
        assert_eq!(
            err_text("[[1,],2]"),
            "Illegal trailing comma before end of array: line 1 column 4 (char 3)"
        );
    }

    #[test]
    fn decode_text_expecting_value_positions() {
        assert_eq!(err_text(""), "Expecting value: line 1 column 1 (char 0)");
        assert_eq!(err_text("not json"), "Expecting value: line 1 column 1 (char 0)");
        assert_eq!(err_text("-"), "Expecting value: line 1 column 1 (char 0)");
        assert_eq!(err_text("-NaN"), "Expecting value: line 1 column 1 (char 0)");
        assert_eq!(err_text(".5"), "Expecting value: line 1 column 1 (char 0)");
        assert_eq!(err_text("+1"), "Expecting value: line 1 column 1 (char 0)");
        assert_eq!(err_text("["), "Expecting value: line 1 column 2 (char 1)");
        assert_eq!(err_text("[,"), "Expecting value: line 1 column 2 (char 1)");
        assert_eq!(err_text("[nul]"), "Expecting value: line 1 column 2 (char 1)");
        assert_eq!(err_text("[1,"), "Expecting value: line 1 column 4 (char 3)");
        assert_eq!(err_text("[1,,]"), "Expecting value: line 1 column 4 (char 3)");
        assert_eq!(err_text("{\"a\":"), "Expecting value: line 1 column 6 (char 5)");
        assert_eq!(err_text("{\"a\": }"), "Expecting value: line 1 column 7 (char 6)");
        assert_eq!(err_text("{\"a\":@}"), "Expecting value: line 1 column 6 (char 5)");
        assert_eq!(err_text("{\"a\"::1}"), "Expecting value: line 1 column 6 (char 5)");
        assert_eq!(err_text("{\"a\":{\"b\": }}"), "Expecting value: line 1 column 12 (char 11)");
        // StopIteration propagates out of nested containers to the doc end.
        assert_eq!(err_text("{\"a\": [["), "Expecting value: line 1 column 9 (char 8)");
    }

    #[test]
    fn decode_text_extra_data() {
        assert_eq!(err_text("{\"a\":1} extra"), "Extra data: line 1 column 9 (char 8)");
        assert_eq!(err_text("{\"a\":1}}"), "Extra data: line 1 column 8 (char 7)");
        assert_eq!(err_text("[]]"), "Extra data: line 1 column 3 (char 2)");
        assert_eq!(err_text("1 2"), "Extra data: line 1 column 3 (char 2)");
        assert_eq!(err_text("01"), "Extra data: line 1 column 2 (char 1)");
        // Backtracking: `1e` parses as the int 1, the `e` is extra data.
        assert_eq!(err_text("1e"), "Extra data: line 1 column 2 (char 1)");
        assert_eq!(err_text("1e+"), "Extra data: line 1 column 2 (char 1)");
        assert_eq!(err_text("1."), "Extra data: line 1 column 2 (char 1)");
        assert_eq!(err_text("Infinity,"), "Extra data: line 1 column 9 (char 8)");
        assert_eq!(err_text("NaNx"), "Extra data: line 1 column 4 (char 3)");
        assert_eq!(err_text("[1e]"), "Expecting ',' delimiter: line 1 column 3 (char 2)");
        assert_eq!(err_text("[1.]"), "Expecting ',' delimiter: line 1 column 3 (char 2)");
    }

    #[test]
    fn decode_text_string_errors() {
        assert_eq!(
            err_text("\"unterminated"),
            "Unterminated string starting at: line 1 column 1 (char 0)"
        );
        // Trailing backslash is unterminated, not a bad escape.
        assert_eq!(
            err_text("\"abc\\"),
            "Unterminated string starting at: line 1 column 1 (char 0)"
        );
        assert_eq!(
            err_text("{\n\"a\":\"abc"),
            "Unterminated string starting at: line 2 column 5 (char 6)"
        );
        assert_eq!(
            err_text("\"bad\\q\""),
            "Invalid \\escape: line 1 column 5 (char 4)"
        );
        assert_eq!(
            err_text("\"\\u12\""),
            "Invalid \\uXXXX escape: line 1 column 3 (char 2)"
        );
        assert_eq!(
            err_text("\"\\u12g4\""),
            "Invalid \\uXXXX escape: line 1 column 3 (char 2)"
        );
        assert_eq!(
            err_text("\"\\u\""),
            "Invalid \\uXXXX escape: line 1 column 3 (char 2)"
        );
        // Report error position at the second escape when a high surrogate is followed by bad hex.
        assert_eq!(
            err_text("\"\\ud800\\uxy12\""),
            "Invalid \\uXXXX escape: line 1 column 9 (char 8)"
        );
        assert_eq!(
            err_text("\"a\tb\""),
            "Invalid control character at: line 1 column 3 (char 2)"
        );
        assert_eq!(
            err_text("{\"multi\nline key\":\"v\"}"),
            "Invalid control character at: line 1 column 8 (char 7)"
        );
    }

    #[test]
    fn decode_text_multibyte_and_tabs_are_one_column() {
        // Each of \u00e4 and the CJK chars counts as one char/column.
        assert_eq!(
            err_text("{\"\u{e4}\":\u{e9}"),
            "Expecting value: line 1 column 6 (char 5)"
        );
        assert_eq!(
            err_text("{\"\u{65e5}\u{672c}\":x}"),
            "Expecting value: line 1 column 7 (char 6)"
        );
        // Tab counts one column (no tab expansion).
        assert_eq!(
            err_text("{\n\t\"a\": @"),
            "Expecting value: line 2 column 7 (char 8)"
        );
        // \r is a whitespace char and counts one column (9 - rfind(\n)=2 -> 7).
        assert_eq!(
            err_text("{\r\n \"a\": @"),
            "Expecting value: line 2 column 7 (char 9)"
        );
        // Multi-line: column resets per line, char keeps counting.
        assert_eq!(
            err_text("{\n \"a\":\n}"),
            "Expecting value: line 3 column 1 (char 8)"
        );
        assert_eq!(
            err_text("{\n  \"a\": @"),
            "Expecting value: line 2 column 8 (char 9)"
        );
        // Whitespace-only doc: value error at the very end.
        assert_eq!(
            err_text("   \n  "),
            "Expecting value: line 2 column 3 (char 6)"
        );
    }

    #[test]
    fn decode_text_bom() {
        assert_eq!(
            err_text("\u{feff}{}"),
            "Unexpected UTF-8 BOM (decode using utf-8-sig): line 1 column 1 (char 0)"
        );
        // BOM is only special at position 0; after whitespace it is junk.
        assert_eq!(
            err_text(" \u{feff}{}"),
            "Expecting value: line 1 column 2 (char 1)"
        );
    }

    #[test]
    fn decode_text_accepted_shapes_stay_accepted() {
        for ok in [
            "\"\\ud800\\udc00\"",
            "\"\\ud800\"",
            "\"ok\\\\fine\"",
            "{\"a\":NaN}",
            "[-Infinity]",
            "[NaN]",
        ] {
            assert!(parse(ok).is_ok(), "expected accept: {ok:?}");
        }
    }

    #[test]
    fn big_div_zero_division() {
        let one = Big::from_i64(1);
        assert_eq!(big_div_round_f64(&one, &Big::zero()), Err(BigDivError::ZeroDivision));
        assert_eq!(big_div_round_f64(&Big::zero(), &one), Ok(0.0));
    }


    #[test]
    fn surrogateescape_decode_cases() {
        assert_eq!(surrogateescape_decode(b"{\"A\": 1}"), "{\"A\": 1}");
        assert_eq!(surrogateescape_decode("héllo 中文".as_bytes()), "héllo 中文");
        assert_eq!(
            surrogateescape_decode(b"\xff\xfe{\"A\": 1}"),
            "\u{0}udcff\u{0}udcfe{\"A\": 1}"
        );
        assert_eq!(surrogateescape_decode(b"\xe9"), "\u{0}udce9");
        assert_eq!(surrogateescape_decode(b"\xc3"), "\u{0}udcc3");
        // Byte-wise re-sync (CPython utf-8 + surrogateescape): truncated
        // sequences emit one marker per byte, continuation bytes re-scanned.
        assert_eq!(surrogateescape_decode(b"\xf0\x9f"), "\u{0}udcf0\u{0}udc9f");
        assert_eq!(surrogateescape_decode(b"\xe9\xa1a"), "\u{0}udce9\u{0}udca1a");
        assert_eq!(surrogateescape_decode(b"\xc0\x80"), "\u{0}udcc0\u{0}udc80");
        assert_eq!(
            surrogateescape_decode(b"\xf4\x90\x80\x80"),
            "\u{0}udcf4\u{0}udc90\u{0}udc80\u{0}udc80"
        );
        assert_eq!(
            surrogateescape_decode(b"\xe6\x97\xa5\xff\xb1"),
            "\u{65e5}\u{0}udcff\u{0}udcb1"
        );
        // Encoded surrogates / overlongs are invalid byte-wise.
        assert_eq!(
            surrogateescape_decode(b"\xed\xa0\x80"),
            "\u{0}udced\u{0}udca0\u{0}udc80"
        );
        assert_eq!(surrogateescape_decode(b"\x80"), "\u{0}udc80");
    }

    #[test]
    fn surrogateescape_encode_round_trip() {
        for raw in [
            b"\xff\xfe{\"A\": 1}".as_slice(),
            b"\xe9".as_slice(),
            b"\xc3".as_slice(),
            b"\xf0\x9f".as_slice(),
            b"\xe6\x97\xa5\xff\xb1".as_slice(),
        ] {
            assert_eq!(surrogateescape_encode(&surrogateescape_decode(raw)), raw);
        }
        // A real U+0000 (doubled-NUL storage) fsencodes to one 0x00 byte.
        let s = String::from("\u{0}\u{0}");
        assert_eq!(surrogateescape_encode(&s), b"\x00");
    }

    #[test]
    fn unicode_encode_error_text_cases() {
        let s = surrogateescape_decode(b"\xe9");
        let spot = find_surrogate_mark(&s).unwrap();
        assert_eq!(spot.first, 0);
        assert_eq!(spot.run_len, 1);
        assert_eq!(spot.cp, 0xDCE9);
        assert_eq!(
            unicode_encode_error_text(spot),
            "'utf-8' codec can't encode character '\\udce9' in position 0: surrogates not allowed"
        );
        let s2 = surrogateescape_decode(b"\xff\xfe{\"A\": 1}");
        let spot2 = find_surrogate_mark(&s2).unwrap();
        assert_eq!(spot2.run_len, 2);
        assert_eq!(
            unicode_encode_error_text(spot2),
            "'utf-8' codec can't encode characters in position 0-1: surrogates not allowed"
        );
        let s3 = surrogateescape_decode(b"{\"A\": 1}\xff\xfe");
        let spot3 = find_surrogate_mark(&s3).unwrap();
        assert_eq!(
            unicode_encode_error_text(spot3),
            "'utf-8' codec can't encode characters in position 8-9: surrogates not allowed"
        );
        let s4 = surrogateescape_decode(b"{\"A\": \"\xff\", \"B\": 1}");
        let spot4 = find_surrogate_mark(&s4).unwrap();
        assert_eq!(
            unicode_encode_error_text(spot4),
            "'utf-8' codec can't encode character '\\udcff' in position 7: surrogates not allowed"
        );
        let s5 = surrogateescape_decode(b"\xffA\xfeB");
        let spot5 = find_surrogate_mark(&s5).unwrap();
        assert_eq!(spot5.run_len, 1);
        assert_eq!(spot5.first, 0);
        let s6 = surrogateescape_decode(b"{\"openai\": {}}\xe9");
        let spot6 = find_surrogate_mark(&s6).unwrap();
        assert_eq!(
            unicode_encode_error_text(spot6),
            "'utf-8' codec can't encode character '\\udce9' in position 14: surrogates not allowed"
        );
        let s7 = surrogateescape_decode(b"@feature\xff");
        let spot7 = find_surrogate_mark(&s7).unwrap();
        assert_eq!(spot7.first, 8);
    }

    #[test]
    fn backslashreplace_stderr_cases() {
        assert_eq!(
            backslashreplace_stderr("Unexpected character: \u{0}udcff "),
            "Unexpected character: \\udcff "
        );
        // Doubled NUL (real U+0000) encodes fine → one raw NUL byte.
        assert_eq!(backslashreplace_stderr("a\u{0}\u{0}b"), "a\u{0}b");
        // Marker-free text unchanged.
        assert_eq!(backslashreplace_stderr("plain"), "plain");
    }

    #[test]
    fn parse_argv_text_raw_marker_roundtrip() {
        let doc_text = format!("{{\"a\": \"{}\"}}", surrogateescape_decode(b"\xff"));
        let v = parse_argv_text(&doc_text).unwrap();
        assert_eq!(dump(&v), "{\"a\":\"\u{0}udcff\"}");
        // Escape-produced and argv-produced markers are the same storage form.
        let v2 = p(r#"{"a": "\udcff"}"#);
        assert_eq!(dump(&v), dump(&v2));
        // Marker outside a string → Expecting value at the marker's char pos.
        let bad = surrogateescape_decode(b"\xff");
        let err = parse_argv_text(&bad).unwrap_err();
        assert_eq!(err.kind, PyJsonErrKind::ExpectingValue);
        assert_eq!(decode_error_text(&err, &bad), "Expecting value: line 1 column 1 (char 0)");
        let ed = surrogateescape_decode(b"5\xff");
        let err2 = parse_argv_text(&ed).unwrap_err();
        assert_eq!(err2.kind, PyJsonErrKind::ExtraData);
        assert_eq!(
            decode_error_text(&err2, &ed),
            "Extra data: line 1 column 2 (char 1)"
        );
        let txt = format!("{{\"a\": \"{}\" bad}}", surrogateescape_decode(b"\xff"));
        let err3 = parse_argv_text(&txt).unwrap_err();
        assert_eq!(err3.kind, PyJsonErrKind::ExpectingComma);
        assert_eq!(
            decode_error_text(&err3, &txt),
            "Expecting ',' delimiter: line 1 column 11 (char 10)"
        );
    }

    #[test]
    fn parse_keeps_strict_raw_nul_reject() {
        let err = parse("{\"a\": \"\u{0}udcff\"}").unwrap_err();
        assert_eq!(err.kind, PyJsonErrKind::InvalidControlChar);
        assert_eq!(
            decode_error_text(&err, "{\"a\": \"\u{0}udcff\"}"),
            "Invalid control character at: line 1 column 8 (char 7)"
        );
    }
}
