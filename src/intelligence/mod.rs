#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/intelligence/*` — the test-intelligence layer.
//!
//! Modules:
//! - [`normalized_prd`] — pydantic `NormalizedPRD` / `PRDRequirement` models
//!   (`normalized_prd.py`).
//! - [`test_plan`] — `PlanStep` / `TestCase` / `TestPlan` models, deterministic
//!   Gherkin compilation and the LLM-pluggable plan generation path
//!   (`test_plan.py`).
//! - [`coverage`] — requirement coverage matrix, markdown report and plan
//!   filtering (`coverage.py`).
//! - [`prd_parser`] — pure text parsing layers of the PRD ingestion pipeline
//!   (`prd_parser.py`): defensive LLM-JSON parsing, HTML tag stripping, entity
//!   decoding, chunking, title dedupe. The httpx URL fetch, PDF/DOCX/zip
//!   extraction and the live-LLM orchestration are transport-excluded (see the
//!   module docs).
//!
//! This module also hosts [`HerculesError`] and the [`pycompat`] Python
//! semantics helpers shared across modules.

pub mod coverage;
pub mod llm_helper;
pub mod normalized_prd;
pub mod openapi_importer;
pub mod prd_parser;
pub mod test_plan;

pub use coverage::{coverage_matrix, filter_plan_by_test_ids, format_coverage_markdown};
pub use normalized_prd::{
    prd_from_json, prd_to_json, prd_validate, NormalizedPRD, PRDRequirement,
};
pub use openapi_importer::{
    build_prompt, generate_api_tests, generate_feature_text, main_entry, read_spec, summarize_spec,
};
pub use prd_parser::{parse_json_array, parse_json_object, strip_code_fences};
pub use test_plan::{
    plan_from_json, plan_to_json, plan_validate, compile_plan_to_gherkin, generate_test_plan,
    normalize_case, planner_default_llm_note, PlannerLlm, PlanStep, TestCase, TestPlan,
};

use std::fmt;

use serde_json::Value;

/// One collected pydantic v2 validation error (dotted loc, message, type tag
/// and the offending input), rendered exactly like pydantic-core 2.14.
#[derive(Debug, Clone)]
pub struct PydanticError {
    pub loc: Vec<String>,
    pub msg: String,
    pub type_tag: String,
    pub input: Value,
}

/// Python `repr()` of the error input with pydantic-core's display truncation
/// (empirically matched against pydantic 2.14.2): when the repr is longer
/// than 52 characters it is rendered as `repr[:25] + "..." + repr[-24:]`.
pub fn pydantic_input_repr(v: &Value) -> String {
    let repr = pycompat::py_repr(v);
    let len = pycompat::py_char_len(&repr);
    if len > 52 {
        format!(
            "{}...{}",
            pycompat::py_slice_chars(&repr, 0, 25),
            pycompat::py_slice_chars(&repr, len - 24, len)
        )
    } else {
        repr
    }
}

/// `input_type=` field: the Python type name of the offending input.
pub fn pydantic_input_type(v: &Value) -> &'static str {
    pycompat::py_type_name(v)
}

/// Build one pydantic error row.
pub fn pydantic_error(loc: Vec<String>, msg: &str, type_tag: &str, input: &Value) -> PydanticError {
    PydanticError {
        loc,
        msg: msg.to_string(),
        type_tag: type_tag.to_string(),
        input: input.clone(),
    }
}

/// `Field required` (`type=missing`) — the shown input is the parent dict.
pub fn pd_missing(loc: Vec<String>, parent: &Value) -> PydanticError {
    pydantic_error(loc, "Field required", "missing", parent)
}

/// `Input should be a valid string` (`type=string_type`).
pub fn pd_string_type(loc: Vec<String>, input: &Value) -> PydanticError {
    pydantic_error(loc, "Input should be a valid string", "string_type", input)
}

/// `Input should be a valid list` (`type=list_type`).
pub fn pd_list_type(loc: Vec<String>, input: &Value) -> PydanticError {
    pydantic_error(loc, "Input should be a valid list", "list_type", input)
}

/// `Input should be a valid dictionary` (`type=dict_type`).
pub fn pd_dict_type(loc: Vec<String>, input: &Value) -> PydanticError {
    pydantic_error(loc, "Input should be a valid dictionary", "dict_type", input)
}

/// `Input should be a valid dictionary or instance of {model}`
/// (`type=model_type`).
pub fn pd_model_type(loc: Vec<String>, input: &Value, model: &str) -> PydanticError {
    pydantic_error(
        loc,
        &format!("Input should be a valid dictionary or instance of {}", model),
        "model_type",
        input,
    )
}

/// `Input should be 'a', 'b' or 'c'` (`type=literal_error`) — pydantic-core's
/// expected-literal rendering (comma separated, `or` before the last item).
pub fn pd_literal(loc: Vec<String>, input: &Value, expected: &[&str]) -> PydanticError {
    let quoted: Vec<String> = expected.iter().map(|e| format!("'{}'", e)).collect();
    let pretty = match quoted.len() {
        0 => String::new(),
        1 => quoted[0].clone(),
        n => format!(
            "{} or {}",
            quoted[..n - 1].join(", "),
            quoted[n - 1].clone()
        ),
    };
    pydantic_error(
        loc,
        &format!("Input should be {}", pretty),
        "literal_error",
        input,
    )
}

/// `List should have at least {min} item(s) after validation, not {n}`
/// (`type=too_short`).
pub fn pd_too_short(loc: Vec<String>, input: &Value, min_length: i64, actual: i64) -> PydanticError {
    pydantic_error(
        loc,
        &format!(
            "List should have at least {} item{} after validation, not {}",
            min_length,
            if min_length == 1 { "" } else { "s" },
            actual
        ),
        "too_short",
        input,
    )
}

/// Append one path segment to a dotted loc.
pub fn loc_with(loc: &[String], seg: &str) -> Vec<String> {
    let mut out = loc.to_vec();
    out.push(seg.to_string());
    out
}

#[derive(Debug, Clone)]
pub struct HerculesError {
    class: String,
    message: String,
}

impl HerculesError {
    pub fn new(class: &str, message: impl Into<String>) -> Self {
        HerculesError {
            class: class.to_string(),
            message: message.into(),
        }
    }

    /// pydantic `ValidationError` (class string `ValidationError`).
    pub fn validation_error(message: impl Into<String>) -> Self {
        HerculesError::new("ValidationError", message)
    }

    /// Python `ValueError`.
    pub fn value_error(message: impl Into<String>) -> Self {
        HerculesError::new("ValueError", message)
    }

    /// Python `FileNotFoundError`.
    pub fn file_not_found(message: impl Into<String>) -> Self {
        HerculesError::new("FileNotFoundError", message)
    }

    /// Python `AttributeError` (e.g. calling `.get` on a non-dict).
    pub fn attribute_error(message: impl Into<String>) -> Self {
        HerculesError::new("AttributeError", message)
    }

    /// pydantic v2 `ValidationError` rendered byte-exactly like pydantic-core
    /// 2.14 `str(exc)`:
    ///
    /// ```text
    /// {n} validation error{s} for {Model}
    /// {dotted.loc}
    ///   {message} [type={tag}, input_value={truncated repr}, input_type={python type}]
    ///     For further information visit https://errors.pydantic.dev/2.14/v/{tag}
    /// ```
    ///
    /// Blocks are separated by newlines without a trailing newline, omitting
    /// empty `loc` lines for root-level errors.
    pub fn pydantic_validation_error(model: &str, errors: Vec<PydanticError>) -> Self {
        let n = errors.len();
        let mut body = format!(
            "{} validation error{} for {}",
            n,
            if n == 1 { "" } else { "s" },
            model
        );
        for error in errors {
            body.push('\n');
            if !error.loc.is_empty() {
                body.push_str(&error.loc.join("."));
                body.push('\n');
            }
            body.push_str(&format!(
                "  {} [type={}, input_value={}, input_type={}]\n    For further information visit https://errors.pydantic.dev/2.14/v/{}",
                error.msg,
                error.type_tag,
                pydantic_input_repr(&error.input),
                pydantic_input_type(&error.input),
                error.type_tag
            ));
        }
        HerculesError::new("ValidationError", body)
    }

    /// The upstream exception class name.
    pub fn class(&self) -> &str {
        &self.class
    }

    /// The upstream exception message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for HerculesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

impl std::error::Error for HerculesError {}

/// Re-exported error type shared across intelligence and healing modules.
pub mod pycompat {
    use serde_json::{Map, Value};

    /// Python `str.isspace()`-style whitespace (superset of Rust
    /// `char::is_whitespace`: also U+001C..U+001F, like CPython).
    pub fn is_py_whitespace(c: char) -> bool {
        c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
    }

    /// Python `str.strip()` (no args).
    pub fn py_trim(s: &str) -> &str {
        s.trim_matches(is_py_whitespace)
    }

    /// Python `str.rstrip()` (no args).
    pub fn py_trim_end(s: &str) -> &str {
        s.trim_end_matches(is_py_whitespace)
    }

    /// Python `str.split()` (no args): split on whitespace runs, drop empties.
    pub fn py_split_ws(s: &str) -> Vec<&str> {
        s.split(is_py_whitespace).filter(|p| !p.is_empty()).collect()
    }

    /// Python `" ".join(s.split())`.
    pub fn py_join_ws(s: &str) -> String {
        py_split_ws(s).join(" ")
    }

    /// Python `str.splitlines()`: line boundaries are `\n`, `\r\n`, `\r`,
    /// `\v`, `\f`, `\x1c`, `\x1d`, `\x1e`, `\x85`, `\u2028`, `\u2029`.
    /// Terminators are not kept; `""` yields no lines.
    pub fn py_splitlines(s: &str) -> Vec<String> {
        let mut lines = Vec::new();
        let mut current = String::new();
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            let is_boundary = match c {
                '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}'
                | '\u{2028}' | '\u{2029}' => true,
                _ => false,
            };
            if is_boundary {
                // \r\n is a single boundary.
                if c == '\r' && chars.peek() == Some(&'\n') {
                    chars.next();
                }
                lines.push(std::mem::take(&mut current));
            } else {
                current.push(c);
            }
        }
        if !current.is_empty() {
            lines.push(current);
        }
        lines
    }

    /// Python `str.casefold()` for the characters whose casefold differs from
    /// `lowercase()` (Latin ligatures, German sharp s, final sigma, micro
    /// sign, ...). Exotic scripts fall back to `to_lowercase` (documented
    /// approximation; PRD titles are Latin/Greek in practice).
    pub fn py_casefold(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for c in s.chars() {
            match c {
                'ß' | 'ẞ' => out.push_str("ss"),
                'ﬀ' => out.push_str("ff"),
                'ﬁ' => out.push_str("fi"),
                'ﬂ' => out.push_str("fl"),
                'ﬃ' => out.push_str("ffi"),
                'ﬄ' => out.push_str("ffl"),
                'ﬅ' => out.push_str("ft"),
                'ﬆ' => out.push_str("st"),
                'ς' | 'ϲ' => out.push('σ'),
                'µ' => out.push('μ'),
                'ŉ' => out.push_str("\u{2bc}n"),
                other => out.extend(other.to_lowercase()),
            }
        }
        out
    }

    /// Python `len(str)` — character count.
    pub fn py_char_len(s: &str) -> usize {
        s.chars().count()
    }

    /// Python `s[start:end]` over character indices (clamped, no negatives).
    pub fn py_slice_chars(s: &str, start: usize, end: usize) -> String {
        let start = start.min(py_char_len(s));
        let end = end.max(start);
        s.chars().skip(start).take(end - start).collect()
    }

    /// Python `str` truthiness / JSON-value truthiness (`bool(v)`).
    pub fn py_truthy(v: &Value) -> bool {
        match v {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    i != 0
                } else if let Some(u) = n.as_u64() {
                    u != 0
                } else {
                    // NaN is truthy in Python; only exact 0.0 is falsy.
                    n.as_f64().map(|f| f != 0.0).unwrap_or(true)
                }
            }
            Value::String(s) => !s.is_empty(),
            Value::Array(a) => !a.is_empty(),
            Value::Object(o) => !o.is_empty(),
        }
    }

    /// Python `repr()` of a float (shortest round-trip, `x.0` for integral
    /// values, exponential form when exp < -4 or >= 16, `e+NN` two digits).
    pub fn py_float_repr(f: f64) -> String {
        if f.is_nan() {
            return "nan".to_string();
        }
        if f.is_infinite() {
            return if f > 0.0 { "inf".to_string() } else { "-inf".to_string() };
        }
        if f == 0.0 {
            return if f.is_sign_negative() { "-0.0".to_string() } else { "0.0".to_string() };
        }
        let neg = f < 0.0;
        // Rust's LowerExp without precision prints the shortest round-trip
        // digit sequence: "d.dddde<exp>".
        let s = format!("{:e}", f.abs());
        let (mant, exp_str) = match s.split_once('e') {
            Some(pair) => pair,
            None => return s,
        };
        let exp: i64 = exp_str.parse().unwrap_or(0);
        let digits: String = mant.chars().filter(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            return s;
        }
        let body = render_fixed_or_exp(&digits, exp);
        if neg {
            format!("-{}", body)
        } else {
            body
        }
    }

    fn render_fixed_or_exp(digits: &str, exp: i64) -> String {
        if exp < -4 || exp >= 16 {
            // Exponential: d[.ddd]e[+/-]NN (at least two exponent digits).
            let (first, rest) = digits.split_at(1);
            let frac = if rest.is_empty() { "0" } else { rest };
            let sign = if exp >= 0 { '+' } else { '-' };
            format!("{}.{}e{}{:02}", first, frac, sign, exp.abs())
        } else if exp >= 0 {
            let point = (exp as usize) + 1;
            if point >= digits.len() {
                let mut int_part = digits.to_string();
                for _ in digits.len()..point {
                    int_part.push('0');
                }
                format!("{}.0", int_part)
            } else {
                format!("{}.{}", &digits[..point], &digits[point..])
            }
        } else {
            let zeros = "0".repeat((-exp - 1) as usize);
            format!("0.{}{}", zeros, digits)
        }
    }

    /// Python `str()` of a JSON value (dict/list use `repr()` of elements).
    pub fn py_str(v: &Value) -> String {
        match v {
            Value::String(s) => s.clone(),
            other => py_repr(other),
        }
    }

    /// Python `repr()` of a JSON value.
    pub fn py_repr(v: &Value) -> String {
        match v {
            Value::Null => "None".to_string(),
            Value::Bool(true) => "True".to_string(),
            Value::Bool(false) => "False".to_string(),
            // bigints digit-for-digit, NaN/Infinity markers as nan/inf/-inf.
            Value::Number(n) => crate::utils::py_json::py_repr_number(n),
            Value::String(s) => py_repr_str(s),
            Value::Array(a) => {
                let items: Vec<String> = a.iter().map(py_repr).collect();
                format!("[{}]", items.join(", "))
            }
            Value::Object(o) => {
                let items: Vec<String> = o
                    .iter()
                    .map(|(k, val)| format!("{}: {}", py_repr_str(k), py_repr(val)))
                    .collect();
                format!("{{{}}}", items.join(", "))
            }
        }
    }

    /// Python `repr()` of a `str` (prefers single quotes, escapes like CPython).
    pub fn py_repr_str(s: &str) -> String {
        let use_double = s.contains('\'') && !s.contains('"');
        let (q, escaped_quote) = if use_double { ('"', "\"") } else { ('\'', "\\'") };
        let mut out = String::with_capacity(s.len() + 2);
        out.push(q);
        for c in s.chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if c as u32 == q as u32 => out.push_str(escaped_quote),
                c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                    out.push_str(&format!("\\x{:02x}", c as u32));
                }
                c => out.push(c),
            }
        }
        out.push(q);
        out
    }

    /// Python `round(x, ndigits)` — correctly-rounded half-to-even on the
    /// exact binary value (like CPython's `_Py_dg_dtoa` path), returning a
    /// float. `ndigits` must be >= 0.
    pub fn python_round(x: f64, ndigits: usize) -> f64 {
        if !x.is_finite() || x == 0.0 {
            return x;
        }
        let neg = x < 0.0;
        // The exact decimal expansion of any finite f64 terminates within
        // ~1074 fractional digits; 1100 printed digits are therefore exact
        // (no double rounding) for every finite double.
        let exact = format!("{:.1100}", x.abs());
        let (int_part, frac_part) = match exact.split_once('.') {
            Some(pair) => pair,
            None => (exact.as_str(), ""),
        };
        let frac: Vec<u8> = frac_part.bytes().map(|b| b - b'0').collect();

        let keep = ndigits;
        let mut kept: Vec<u8> = Vec::with_capacity(keep);
        for i in 0..keep {
            kept.push(*frac.get(i).unwrap_or(&0));
        }
        let rest = &frac[keep.min(frac.len())..];

        let mut round_up = false;
        if !rest.is_empty() {
            if rest[0] > 5 {
                round_up = true;
            } else if rest[0] == 5 {
                let beyond = rest[1..].iter().any(|&d| d != 0);
                if beyond {
                    round_up = true;
                } else {
                    // Exactly one half: round to even.
                    let last_kept = if keep > 0 {
                        kept[keep - 1]
                    } else {
                        int_part
                            .bytes()
                            .last()
                            .map(|b| b - b'0')
                            .unwrap_or(0)
                    };
                    round_up = last_kept % 2 == 1;
                }
            }
        }

        let int_digits: Vec<u8> = int_part.bytes().map(|b| b - b'0').collect();
        let mut out_int = int_digits.clone();
        let mut out_frac = kept.clone();
        if round_up {
            let mut i = out_frac.len();
            let mut carry = 1u8;
            while i > 0 && carry == 1 {
                i -= 1;
                let sum = out_frac[i] + 1;
                if sum == 10 {
                    out_frac[i] = 0;
                } else {
                    out_frac[i] = sum;
                    carry = 0;
                }
            }
            if carry == 1 {
                let mut j = out_int.len();
                loop {
                    if j == 0 {
                        out_int.insert(0, 1);
                        break;
                    }
                    j -= 1;
                    let sum = out_int[j] + 1;
                    if sum == 10 {
                        out_int[j] = 0;
                    } else {
                        out_int[j] = sum;
                        break;
                    }
                }
            }
        }

        let int_str: String = out_int.iter().map(|d| (b'0' + d) as char).collect();
        let rounded = if keep > 0 {
            let frac_str: String = out_frac.iter().map(|d| (b'0' + d) as char).collect();
            format!("{}.{}", int_str, frac_str)
        } else {
            int_str
        };
        let value: f64 = rounded.parse().unwrap_or(0.0);
        if neg {
            -value
        } else {
            value
        }
    }

    /// Python `"%g"` / `f"{x:g}"` — 6 significant digits, trailing zeros
    /// stripped, exponential when exp < -4 or >= 6.
    pub fn format_g(x: f64) -> String {
        if x.is_nan() {
            return "nan".to_string();
        }
        if x.is_infinite() {
            return if x > 0.0 { "inf".to_string() } else { "-inf".to_string() };
        }
        if x == 0.0 {
            return if x.is_sign_negative() { "-0".to_string() } else { "0".to_string() };
        }
        let neg = x < 0.0;
        let s = format!("{:.5e}", x.abs()); // 6 significant digits
        let (mant, exp_str) = match s.split_once('e') {
            Some(pair) => pair,
            None => return s,
        };
        let exp: i64 = exp_str.parse().unwrap_or(0);
        let digits: String = mant.chars().filter(|c| c.is_ascii_digit()).collect();
        // Strip trailing zeros (like %g).
        let digits = digits.trim_end_matches('0').to_string();
        let digits = if digits.is_empty() { "0".to_string() } else { digits };
        let body = if exp < -4 || exp >= 6 {
            let (first, rest) = digits.split_at(1.min(digits.len()));
            let sign = if exp >= 0 { '+' } else { '-' };
            if rest.is_empty() {
                format!("{}e{}{:02}", first, sign, exp.abs())
            } else {
                format!("{}.{}e{}{:02}", first, rest, sign, exp.abs())
            }
        } else if exp >= 0 {
            let point = (exp as usize) + 1;
            if point >= digits.len() {
                let mut int_part = digits.clone();
                for _ in digits.len()..point {
                    int_part.push('0');
                }
                int_part
            } else {
                format!("{}.{}", &digits[..point], &digits[point..])
            }
        } else {
            let zeros = "0".repeat((-exp - 1) as usize);
            format!("0.{}{}", zeros, digits)
        };
        if neg {
            format!("-{}", body)
        } else {
            body
        }
    }

    /// Python `json.dumps` of a JSON value with `indent`, `sort_keys` and
    /// `ensure_ascii` control. Compact separators match CPython defaults
    /// (`", "` / `": "`); floats use Python `repr` formatting.
    pub fn py_json_dumps(v: &Value, indent: Option<usize>, sort_keys: bool, ensure_ascii: bool) -> String {
        let mut out = String::new();
        dumps_value(v, indent, 0, sort_keys, ensure_ascii, &mut out);
        out
    }

    fn dumps_value(
        v: &Value,
        indent: Option<usize>,
        depth: usize,
        sort_keys: bool,
        ensure_ascii: bool,
        out: &mut String,
    ) {
        match v {
            Value::Null => out.push_str("null"),
            Value::Bool(true) => out.push_str("true"),
            Value::Bool(false) => out.push_str("false"),
            // json.dumps writes the stored number token verbatim
            Value::Number(n) => {
                out.push_str(crate::utils::py_json::number_raw(n));
            }
            Value::String(s) => out.push_str(&json_quote_str(s, ensure_ascii)),
            Value::Array(a) => {
                if a.is_empty() {
                    out.push_str("[]");
                    return;
                }
                out.push('[');
                for (i, item) in a.iter().enumerate() {
                    if i > 0 {
                        // CPython json.dumps: indent=None → separator ", ";
                        // indent=N → "," + newline+indent (pushed below).
                        out.push_str(if indent.is_some() { "," } else { ", " });
                    }
                    push_indent(out, indent, depth + 1);
                    dumps_value(item, indent, depth + 1, sort_keys, ensure_ascii, out);
                }
                push_indent(out, indent, depth);
                out.push(']');
            }
            Value::Object(o) => {
                if o.is_empty() {
                    out.push_str("{}");
                    return;
                }
                out.push('{');
                let entries: Vec<(&String, &Value)> = if sort_keys {
                    let mut keys: Vec<&String> = o.keys().collect();
                    keys.sort();
                    keys.into_iter().map(|k| (k, &o[k])).collect()
                } else {
                    o.iter().collect()
                };
                for (i, (k, val)) in entries.iter().enumerate() {
                    if i > 0 {
                        // CPython default separators: ", " without indent.
                        out.push_str(if indent.is_some() { "," } else { ", " });
                    }
                    push_indent(out, indent, depth + 1);
                    out.push_str(&json_quote_str(k, ensure_ascii));
                    out.push_str(if indent.is_some() { ": " } else { ": " });
                    dumps_value(val, indent, depth + 1, sort_keys, ensure_ascii, out);
                }
                push_indent(out, indent, depth);
                out.push('}');
            }
        }
    }

    fn push_indent(out: &mut String, indent: Option<usize>, depth: usize) {
        if let Some(width) = indent {
            out.push('\n');
            for _ in 0..width * depth {
                out.push(' ');
            }
        }
    }

    /// JSON-quote a string (Python `json.dumps` escaping rules).
    pub fn json_quote_str(s: &str, ensure_ascii: bool) -> String {
        let mut out = String::with_capacity(s.len() + 2);
        out.push('"');
        for c in s.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\u{8}' => out.push_str("\\b"),
                '\u{c}' => out.push_str("\\f"),
                c if (c as u32) < 0x20 => {
                    out.push_str(&format!("\\u{:04x}", c as u32));
                }
                c if ensure_ascii && (c as u32) > 0x7e => {
                    push_escaped_char(&mut out, c);
                }
                c => out.push(c),
            }
        }
        out.push('"');
        out
    }

    fn push_escaped_char(out: &mut String, c: char) {
        let cp = c as u32;
        if cp > 0xffff {
            // Surrogate pair, like CPython.
            let v = cp - 0x10000;
            let hi = 0xd800 + (v >> 10);
            let lo = 0xdc00 + (v & 0x3ff);
            out.push_str(&format!("\\u{:04x}\\u{:04x}", hi, lo));
        } else {
            out.push_str(&format!("\\u{:04x}", cp));
        }
    }

    /// Python `json.dumps(s)` of a bare string (used for the single-quote
    /// repair pass in `prd_parser`).
    pub fn py_json_dumps_str(s: &str) -> String {
        json_quote_str(s, true)
    }

    /// Python `str.format(template, **named)` restricted to named fields with
    /// `{{` / `}}` escapes. Unknown field names are left literal (our prompts
    /// only use known names).
    pub fn py_format(template: &str, args: &[(&str, &str)]) -> String {
        let mut out = String::with_capacity(template.len());
        let chars: Vec<char> = template.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if c == '{' {
                if i + 1 < chars.len() && chars[i + 1] == '{' {
                    out.push('{');
                    i += 2;
                    continue;
                }
                // Find the matching '}'.
                let mut j = i + 1;
                let mut name = String::new();
                let mut closed = false;
                while j < chars.len() {
                    if chars[j] == '}' {
                        closed = true;
                        break;
                    }
                    name.push(chars[j]);
                    j += 1;
                }
                if closed {
                    if let Some((_, value)) = args.iter().find(|(k, _)| *k == name) {
                        out.push_str(value);
                    } else {
                        out.push('{');
                        out.push_str(&name);
                        out.push('}');
                    }
                    i = j + 1;
                } else {
                    out.push('{');
                    i += 1;
                }
            } else if c == '}' && i + 1 < chars.len() && chars[i + 1] == '}' {
                out.push('}');
                i += 2;
            } else {
                out.push(c);
                i += 1;
            }
        }
        out
    }

    /// Python `int(value)` coercion for JSON values (used by the selector
    /// store's `_coerce_entry`): floats truncate toward zero, strings parse
    /// (whitespace/underscores tolerated like `int()`), `None`/containers → 0.
    pub fn py_int_coerce(v: &Value) -> i64 {
        match v {
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    i
                } else if let Some(u) = n.as_u64() {
                    u.min(i64::MAX as u64) as i64
                } else {
                    match n.as_f64() {
                        Some(f) if f.is_finite() => {
                            // Python int() truncates toward zero.
                            if f >= 9.223_372_036_854_776e18 {
                                i64::MAX
                            } else if f <= -9.223_372_036_854_776e18 {
                                i64::MIN
                            } else {
                                f.trunc() as i64
                            }
                        }
                        _ => 0, // int(nan)/int(inf) raise in Python -> coerced to 0 here
                    }
                }
            }
            Value::Bool(b) => {
                if *b {
                    1
                } else {
                    0
                }
            }
            Value::String(s) => parse_py_int(s),
            _ => 0,
        }
    }

    fn parse_py_int(s: &str) -> i64 {
        let t = py_trim(s);
        if t.is_empty() {
            return 0;
        }
        let (neg, rest) = match t.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, t.strip_prefix('+').unwrap_or(t)),
        };
        if rest.is_empty() {
            return 0;
        }
        let bytes = rest.as_bytes();
        let mut ok = bytes[0].is_ascii_digit();
        let mut prev_underscore = false;
        for (i, b) in bytes.iter().enumerate() {
            match b {
                b'_' => {
                    // Underscores must sit between digits (Python int() rule).
                    if prev_underscore
                        || i == 0
                        || i + 1 == bytes.len()
                        || !bytes[i - 1].is_ascii_digit()
                        || !bytes[i + 1].is_ascii_digit()
                    {
                        ok = false;
                        break;
                    }
                    prev_underscore = true;
                }
                b'0'..=b'9' => prev_underscore = false,
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            return 0;
        }
        let cleaned: String = rest.chars().filter(|c| *c != '_').collect();
        match cleaned.parse::<i64>() {
            Ok(v) => {
                if neg {
                    -v
                } else {
                    v
                }
            }
            Err(_) => {
                // Python would produce an arbitrary-precision int; saturate.
                if neg {
                    i64::MIN
                } else {
                    i64::MAX
                }
            }
        }
    }

    /// Python `os.path.basename` (POSIX): text after the final `/`.
    pub fn py_basename(p: &str) -> &str {
        match p.rfind('/') {
            Some(idx) => &p[idx + 1..],
            None => p,
        }
    }

    /// Python type name of a JSON value (for `AttributeError` messages).
    pub fn py_type_name(v: &Value) -> &'static str {
        match v {
            Value::Null => "NoneType",
            Value::Bool(_) => "bool",
            Value::Number(n) => {
                if n.is_f64() {
                    "float"
                } else {
                    "int"
                }
            }
            Value::String(_) => "str",
            Value::Array(_) => "list",
            Value::Object(_) => "dict",
        }
    }

    /// Python `os.path.splitext(basename)[0]`: strip the last extension unless
    /// the basename starts with a dot (`.bashrc` keeps its full name).
    pub fn py_splitext_stem(basename: &str) -> &str {
        match basename.rfind('.') {
            Some(idx) if idx > 0 => &basename[..idx],
            _ => basename,
        }
    }

    /// Python `os.path.abspath` (POSIX): join cwd for relative paths and
    /// normalize lexically (`.`/`..` collapse, duplicate slashes merge, the
    /// POSIX `//` prefix is preserved). Symlinks are NOT resolved.
    pub fn py_abspath(path: &str) -> String {
        let cwd = std::env::current_dir()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| ".".to_string());
        let joined = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("{}/{}", cwd.trim_end_matches('/'), path)
        };
        py_normpath(&joined)
    }

    /// Python `posixpath.normpath`.
    pub fn py_normpath(path: &str) -> String {
        if path.is_empty() {
            return ".".to_string();
        }
        let mut leading_slashes = 0usize;
        for c in path.chars() {
            if c == '/' {
                leading_slashes += 1;
            } else {
                break;
            }
        }
        let absolute = leading_slashes > 0;
        let double_leading = leading_slashes == 2;

        let mut comps: Vec<&str> = Vec::new();
        for part in path.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    if !comps.is_empty() && comps.last() != Some(&"..") {
                        comps.pop();
                    } else if absolute {
                        // .. at the root stays at the root.
                    } else {
                        comps.push("..");
                    }
                }
                other => comps.push(other),
            }
        }
        let mut out = String::new();
        if absolute {
            if double_leading {
                out.push_str("//");
            } else {
                out.push('/');
            }
        }
        out.push_str(&comps.join("/"));
        if out.is_empty() {
            if absolute {
                "/".to_string()
            } else {
                ".".to_string()
            }
        } else {
            out
        }
    }

    pub fn compact(v: &Value) -> String {
        match v {
            Value::Object(map) => {
                let items: Vec<String> = map
                    .iter()
                    .map(|(k, val)| format!("{}:{}", json_quote_str(k, false), compact(val)))
                    .collect();
                format!("{{{}}}", items.join(","))
            }
            Value::Array(a) => {
                let items: Vec<String> = a.iter().map(compact).collect();
                format!("[{}]", items.join(","))
            }
            Value::String(s) => json_quote_str(s, false),
            Value::Null => "null".to_string(),
            Value::Bool(b) => {
                if *b {
                    "true".to_string()
                } else {
                    "false".to_string()
                }
            }
            Value::Number(n) => n.to_string(),
        }
    }

    pub fn new_map() -> Map<String, Value> {
        Map::new()
    }
}
