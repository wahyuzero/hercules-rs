#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/orchestrator/suites.py` — named test suites:
//! YAML-defined groups of feature files with dependencies.
//!
//! Suite config lives in `.hercules/suites.yaml`:
//!
//! ```yaml
//! smoke:
//!   description: Quick smoke checks
//!   tests: [tests/test_features/smoke]
//!   retry: 1
//!   max_parallel: 2
//! regression:
//!   tests: [tests/test_features/regression]
//!   depends_on: [smoke]
//!   env: {FOO: bar}
//!   shared_state: true
//! ```
//!
//! Ported 1:1 (deterministic surface): suite YAML loading + validation
//! ([`load_suites`]), path anchoring ([`resolve_config_path`], shared with
//! the scheduler for its `config`/`state_file` entries), dependency-first
//! resolution ([`resolve_suite`], cycles raise, directories expand to sorted
//! direct `*.feature` children, plan-based suites compile their
//! `test_plan.json` through `intelligence::test_plan` into a temporary
//! feature file), up-front validation ([`check_suite_config`]), compiled-plan
//! cleanup ([`cleanup_compiled_plans`]), the shared-state JSONL appender
//! ([`append_suite_state`]), testcase-level totals ([`totals_from_results`])
//! and the `hercules-suite` argparse CLI surface ([`main`]).
//!
//! EXCLUDED (live-service surface, documented honestly): the async run
//! execution — `_execute_features` (sequential/parallel scenario runs through
//! run_manager subprocesses), `run_suite`'s execution phase, and
//! `_warn_junit_result_disagreements`' execution-time role. `main()` therefore
//! performs argument parsing + `check_suite_config` (the full deterministic
//! prefix, same messages and exit codes) and then reports the excluded
//! execution with the usage/config exit code 2 and an explicit stderr line.
//!
//! YAML note: upstream uses `yaml.safe_load`. No yaml crate is available, so
//! this module carries a private recursive-descent parser for the YAML subset
//! suites files use (documented in [`yaml`]): block mappings (arbitrary
//! nesting), block sequences, flow sequences/mappings (with unquoted keys —
//! `env: {FOO: bar}`), single/double-quoted scalars, YAML 1.1 booleans /
//! null / ints (decimal, hex, octal) / floats, comments. Duplicate keys: last
//! one wins (same as `yaml.safe_load`). Unsupported YAML (anchors, tags,
//! block scalars, multi-document streams, tabs in indentation) raises class
//! `"YAMLError"` like upstream.
//!
//! `fcntl.flock` (POSIX append lock in [`append_suite_state`]) has no safe
//! std API; appends use `O_APPEND`-style append writes (single-process
//! interleaving of one small line is atomic on POSIX; cross-process locking
//! is a documented divergence).

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::{Map, Value};

use crate::intelligence::pycompat::{py_abspath, py_repr_str};
use crate::orchestrator::run_manager::{keep_workspaces_enabled, FeatureResult};
use crate::{log_info, log_warn};

// ---------------------------------------------------------------------------
// Upstream constants (verbatim)
// ---------------------------------------------------------------------------

pub const DEFAULT_SUITES_PATH: &str = ".hercules/suites.yaml";
pub const SHARED_STATE_ENV_VAR: &str = "HERCULES_SUITE_STATE_FILE";
pub const SUITE_STATE_FILENAME: &str = "suite_state.json";
pub const VALID_SUITE_KEYS: [&str; 10] = [
    "description",
    "tests",
    "plan",
    "tags",
    "retry",
    "depends_on",
    "env",
    "shared_state",
    "max_parallel",
    "skip_on_dependency_failure",
];


/// Errors surfaced by this module. `class()` carries the upstream exception
/// class name (`"FileNotFoundError"`, `"ValueError"`, `"YAMLError"`,
/// `"OSError"`). The suites CLI catches exactly these classes for its
/// "configuration error" handler (one stderr line, exit 2).
#[derive(Debug, Clone)]
pub struct SuitesError {
    class: String,
    message: String,
}

impl SuitesError {
    pub fn new(class: &str, message: impl Into<String>) -> Self {
        SuitesError {
            class: class.to_string(),
            message: message.into(),
        }
    }

    /// Python `FileNotFoundError` (missing suites file).
    pub fn file_not_found(message: impl Into<String>) -> Self {
        SuitesError::new("FileNotFoundError", message)
    }

    /// Python `ValueError` (invalid suite shapes / unknown suites / cycles).
    pub fn value_error(message: impl Into<String>) -> Self {
        SuitesError::new("ValueError", message)
    }

    /// Python `yaml.YAMLError` (unparsable YAML).
    pub fn yaml_error(message: impl Into<String>) -> Self {
        SuitesError::new("YAMLError", message)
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

impl std::fmt::Display for SuitesError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

impl std::error::Error for SuitesError {}

// ---------------------------------------------------------------------------
// Private YAML subset parser (yaml.safe_load for suites files)
// ---------------------------------------------------------------------------

mod yaml {
    use super::SuitesError;
    use serde_json::{Map, Value};

    pub fn safe_load(text: &str) -> Result<Value, SuitesError> {
        let mut lines = BlockLines::new(text)?;
        if lines.is_empty() {
            return Ok(Value::Null);
        }
        // Plain scalar document (no ':' separator, no '- ' entries): pyyaml
        // folds the lines into one scalar, which load_suites then rejects as
        // "must be a mapping" — reproduce that shape instead of erroring.
        let (first, _) = lines.peek_line().unwrap_or_default();
        let looks_like_mapping = split_key(first.trim_start(), 0).is_ok();
        let looks_like_sequence = first.trim_start().starts_with("- ") || first.trim_start() == "-";
        let value = if !looks_like_mapping && !looks_like_sequence {
            let folded: Vec<String> = Vec::new();
            let mut folded = folded;
            while let Some((line, _)) = lines.pop_line() {
                folded.push(line.trim().to_string());
            }
            scalar_value(&folded.join(" "))?
        } else {
            parse_block(&mut lines, indent_of(&first)?)?
        };
        if let Some((rest, lineno)) = lines.peek_line() {
            if !rest.trim().is_empty() {
                return Err(yaml_error(lineno, &format!("could not find expected ':' in '{}'", rest.trim())));
            }
        }
        Ok(value)
    }

    fn yaml_error(lineno: usize, message: &str) -> SuitesError {
        SuitesError::yaml_error(format!("{} (line {})", message, lineno))
    }

    struct BlockLines {
        lines: Vec<(String, usize)>,
    }

    impl BlockLines {
        fn new(text: &str) -> Result<Self, SuitesError> {
            let mut lines = Vec::new();
            for (idx, raw) in text.split('\n').enumerate() {
                let line_no = idx + 1;
                let stripped = strip_comment(raw);
                // Tabs in indentation are illegal in YAML: the whitespace run
                // before the first content character must not contain a tab
                // (pyyaml: "found character '\t' that cannot start any token").
                let indent_chars: String = stripped
                    .chars()
                    .take_while(|c| *c == ' ' || *c == '\t')
                    .collect();
                let has_content = stripped[indent_chars.len()..]
                    .chars()
                    .any(|c| !c.is_whitespace());
                if has_content && indent_chars.contains('\t') {
                    return Err(yaml_error(
                        line_no,
                        "found character '\\t' that cannot start any token",
                    ));
                }
                let trimmed = stripped.trim_end().to_string();
                if trimmed.trim().is_empty() {
                    continue; // blank / comment-only lines are dropped
                }
                lines.push((trimmed, line_no));
            }
            Ok(BlockLines { lines })
        }

        fn is_empty(&self) -> bool {
            self.lines.is_empty()
        }

        fn peek_line(&self) -> Option<(String, usize)> {
            self.lines.first().cloned()
        }

        fn pop_line(&mut self) -> Option<(String, usize)> {
            if self.lines.is_empty() {
                None
            } else {
                Some(self.lines.remove(0))
            }
        }
    }

    /// Strip a ` #` comment outside quotes (full-line comments too).
    fn strip_comment(line: &str) -> String {
        let chars: Vec<char> = line.chars().collect();
        let mut in_single = false;
        let mut in_double = false;
        let mut out = String::with_capacity(line.len());
        let mut i = 0usize;
        while i < chars.len() {
            let c = chars[i];
            if in_double {
                if c == '\\' && i + 1 < chars.len() {
                    out.push(c);
                    out.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
                if c == '"' {
                    in_double = false;
                }
                out.push(c);
            } else if in_single {
                if c == '\'' {
                    in_single = false;
                }
                out.push(c);
            } else if c == '"' {
                in_double = true;
                out.push(c);
            } else if c == '\'' {
                in_single = true;
                out.push(c);
            } else if c == '#' && (i == 0 || chars[i - 1].is_whitespace()) {
                break;
            } else {
                out.push(c);
            }
            i += 1;
        }
        out
    }

    fn indent_of(line: &str) -> Result<usize, SuitesError> {
        Ok(line.len() - line.trim_start_matches(' ').len())
    }

    /// Parse a block node at the given indentation level.
    fn parse_block(lines: &mut BlockLines, indent: usize) -> Result<Value, SuitesError> {
        let (first, lineno) = lines.peek_line().ok_or_else(|| yaml_error(0, "unexpected end of stream"))?;
        let first_indent = indent_of(&first)?;
        if first_indent < indent {
            return Err(yail_error(&first, lineno));
        }
        if first.trim_start().starts_with("- ") || first.trim_start() == "-" {
            parse_block_sequence(lines, first_indent)
        } else {
            parse_block_mapping(lines, first_indent)
        }
    }

    fn yail_error(_line: &str, lineno: usize) -> SuitesError {
        yaml_error(lineno, "could not find expected ':'")
    }

    fn parse_block_sequence(lines: &mut BlockLines, indent: usize) -> Result<Value, SuitesError> {
        let mut items: Vec<Value> = Vec::new();
        while let Some((line, lineno)) = lines.peek_line() {
            let line_indent = indent_of(&line)?;
            if line_indent < indent {
                break;
            }
            if line_indent > indent {
                return Err(yaml_error(lineno, "bad indentation of a sequence entry"));
            }
            let body = line.trim_start()[1..].trim_start().to_string();
            let line_no = lineno;
            let _ = lines.pop_line();
            if body.is_empty() {
                // Nested block on following lines.
                let next_indent = lines.peek_line().map(|(l, _)| indent_of(&l)).transpose()?.unwrap_or(0);
                if next_indent > indent {
                    items.push(parse_block(lines, next_indent)?);
                } else {
                    items.push(Value::Null);
                }
                continue;
            }
            items.push(parse_flow_scalar_or_collection(&body, line_no)?);
        }
        Ok(Value::Array(items))
    }

    fn parse_block_mapping(lines: &mut BlockLines, indent: usize) -> Result<Value, SuitesError> {
        let mut map = Map::new();
        while let Some((line, lineno)) = lines.peek_line() {
            let line_indent = indent_of(&line)?;
            if line_indent < indent {
                break;
            }
            if line_indent > indent {
                return Err(yaml_error(lineno, "mapping values are not allowed here"));
            }
            let line_no = lineno;
            let _ = lines.pop_line();
            let body = line.trim_start().to_string();
            let (key, rest) = split_key(&body, line_no)?;
            if let Some(inline) = rest {
                map.insert(key, parse_flow_scalar_or_collection(&inline, line_no)?);
            } else {
                // Value on following lines (nested block) or empty (null).
                let next = lines.peek_line();
                match next {
                    None => {
                        map.insert(key, Value::Null);
                    }
                    Some((next_line, _)) => {
                        let next_indent = indent_of(&next_line)?;
                        if next_indent > line_indent {
                            let value = parse_block(lines, next_indent)?;
                            map.insert(key, value);
                        } else if next_indent == line_indent
                            && next_line.trim_start().starts_with("- ")
                        {
                            // Sequence at the same indent belongs to this key.
                            let value = parse_block_sequence(lines, next_indent)?;
                            map.insert(key, value);
                        } else {
                            map.insert(key, Value::Null);
                        }
                    }
                };
            }
        }
        Ok(Value::Object(map))
    }

    /// Split `key: value` respecting quoted keys; returns (key, Some(value))
    /// or (key, None) when the colon is absent (nested block value).
    fn split_key(line: &str, lineno: usize) -> Result<(String, Option<String>), SuitesError> {
        let chars: Vec<char> = line.chars().collect();
        let mut i = 0usize;
        if chars.is_empty() {
            return Err(yaml_error(lineno, "empty key"));
        }
        let key: String;
        if chars[0] == '"' || chars[0] == '\'' {
            let quote = chars[0];
            i = 1;
            let mut acc = String::new();
            while i < chars.len() && chars[i] != quote {
                if quote == '"' && chars[i] == '\\' && i + 1 < chars.len() {
                    acc.push_str(&unescape_double_char(chars[i + 1]));
                    i += 2;
                    continue;
                }
                acc.push(chars[i]);
                i += 1;
            }
            if i >= chars.len() {
                return Err(yaml_error(lineno, "found unexpected end of stream (unterminated key)"));
            }
            i += 1; // closing quote
            key = acc;
        } else {
            while i < chars.len() && chars[i] != ':' {
                i += 1;
            }
            if i == chars.len() {
                return Err(yail_error(line, lineno));
            }
            key = chars[..i].iter().collect::<String>().trim().to_string();
        }
        // A ':' must be followed by space or EOL to be a mapping separator.
        if i < chars.len() {
            if chars[i] != ':' {
                return Err(yail_error(line, lineno));
            }
            if i + 1 < chars.len() && chars[i + 1] != ' ' {
                return Err(yail_error(line, lineno));
            }
            let rest: String = chars[i + 1..].iter().collect::<String>().trim().to_string();
            if rest.is_empty() {
                Ok((key, None))
            } else {
                Ok((key, Some(rest)))
            }
        } else {
            Ok((key, None))
        }
    }

    /// Parse an inline value: flow collection when it starts with `[`/`{`,
    /// otherwise a (possibly quoted) scalar.
    fn parse_flow_scalar_or_collection(text: &str, lineno: usize) -> Result<Value, SuitesError> {
        let trimmed = text.trim();
        if trimmed.starts_with('[') {
            let (value, rest) = parse_flow_value(trimmed, lineno)?;
            if !rest.trim().is_empty() {
                return Err(yaml_error(lineno, "did not find expected ',' or ']'"));
            }
            return Ok(value);
        }
        if trimmed.starts_with('{') {
            let (value, rest) = parse_flow_value(trimmed, lineno)?;
            if !rest.trim().is_empty() {
                return Err(yaml_error(lineno, "did not find expected ',' or '}'"));
            }
            return Ok(value);
        }
        parse_scalar(trimmed)
    }

    /// Recursive flow parser (`[a, b]`, `{k: v, k2: [1, 2]}`), unquoted keys
    /// and scalars supported.
    fn parse_flow_value(text: &str, lineno: usize) -> Result<(Value, &str), SuitesError> {
        let bytes: Vec<char> = text.chars().collect();
        let mut pos = 0usize;
        let value = parse_flow_recursive(&bytes, &mut pos, lineno)?;
        // Map the char position back to a byte offset for the remainder.
        let consumed: usize = bytes[..pos].iter().map(|c| c.len_utf8()).sum();
        Ok((value, &text[consumed..]))
    }

    fn skip_ws(bytes: &[char], pos: &mut usize) {
        while *pos < bytes.len() && bytes[*pos].is_whitespace() {
            *pos += 1;
        }
    }

    fn parse_flow_recursive(bytes: &[char], pos: &mut usize, lineno: usize) -> Result<Value, SuitesError> {
        skip_ws(bytes, pos);
        if *pos >= bytes.len() {
            return Err(yaml_error(lineno, "unexpected end of flow collection"));
        }
        match bytes[*pos] {
            '[' => {
                *pos += 1;
                let mut items = Vec::new();
                loop {
                    skip_ws(bytes, pos);
                    if *pos < bytes.len() && bytes[*pos] == ']' {
                        *pos += 1;
                        return Ok(Value::Array(items));
                    }
                    let item = parse_flow_recursive(bytes, pos, lineno)?;
                    items.push(item);
                    skip_ws(bytes, pos);
                    match bytes.get(*pos) {
                        Some(',') => {
                            *pos += 1;
                        }
                        Some(']') => {
                            *pos += 1;
                            return Ok(Value::Array(items));
                        }
                        _ => {
                            return Err(yaml_error(
                                lineno,
                                "did not find expected ',' or ']'",
                            ))
                        }
                    }
                }
            }
            '{' => {
                *pos += 1;
                let mut map = Map::new();
                loop {
                    skip_ws(bytes, pos);
                    if *pos < bytes.len() && bytes[*pos] == '}' {
                        *pos += 1;
                        return Ok(Value::Object(map));
                    }
                    // Key: quoted or plain up to ':'.
                    let key = if bytes[*pos] == '"' || bytes[*pos] == '\'' {
                        let quote = bytes[*pos];
                        *pos += 1;
                        let mut acc = String::new();
                        while *pos < bytes.len() && bytes[*pos] != quote {
                            if quote == '"' && bytes[*pos] == '\\' && *pos + 1 < bytes.len() {
                                acc.push_str(&unescape_double_char(bytes[*pos + 1]));
                                *pos += 2;
                                continue;
                            }
                            acc.push(bytes[*pos]);
                            *pos += 1;
                        }
                        if *pos >= bytes.len() {
                            return Err(yaml_error(lineno, "unterminated flow key"));
                        }
                        *pos += 1;
                        acc
                    } else {
                        let start = *pos;
                        while *pos < bytes.len() && bytes[*pos] != ':' && bytes[*pos] != ',' && bytes[*pos] != '}' {
                            *pos += 1;
                        }
                        bytes[start..*pos].iter().collect::<String>().trim().to_string()
                    };
                    skip_ws(bytes, pos);
                    if bytes.get(*pos) != Some(&':') {
                        return Err(yaml_error(lineno, "did not find expected ':' in flow mapping"));
                    }
                    *pos += 1;
                    let value = parse_flow_recursive(bytes, pos, lineno)?;
                    map.insert(key, value);
                    skip_ws(bytes, pos);
                    match bytes.get(*pos) {
                        Some(',') => {
                            *pos += 1;
                        }
                        Some('}') => {
                            *pos += 1;
                            return Ok(Value::Object(map));
                        }
                        _ => {
                            return Err(yaml_error(
                                lineno,
                                "did not find expected ',' or '}'",
                            ))
                        }
                    }
                }
            }
            '"' | '\'' => {
                let quote = bytes[*pos];
                *pos += 1;
                let mut acc = String::new();
                while *pos < bytes.len() && bytes[*pos] != quote {
                    if quote == '"' && bytes[*pos] == '\\' && *pos + 1 < bytes.len() {
                        acc.push_str(&unescape_double_char(bytes[*pos + 1]));
                        *pos += 2;
                        continue;
                    }
                    // YAML single-quote escaping: '' -> '
                    if quote == '\'' && bytes[*pos] == '\'' && bytes.get(*pos + 1) == Some(&'\'') {
                        acc.push('\'');
                        *pos += 2;
                        continue;
                    }
                    acc.push(bytes[*pos]);
                    *pos += 1;
                }
                if *pos >= bytes.len() {
                    return Err(yaml_error(lineno, "found unexpected end of stream"));
                }
                *pos += 1;
                Ok(Value::from(acc))
            }
            _ => {
                // Plain scalar: up to a delimiter (',' ']' '}' or end).
                let start = *pos;
                while *pos < bytes.len()
                    && bytes[*pos] != ','
                    && bytes[*pos] != ']'
                    && bytes[*pos] != '}'
                {
                    *pos += 1;
                }
                let raw: String = bytes[start..*pos].iter().collect::<String>().trim().to_string();
                scalar_value(&raw)
            }
        }
    }

    fn unescape_double_char(c: char) -> String {
        match c {
            'n' => "\n".to_string(),
            't' => "\t".to_string(),
            'r' => "\r".to_string(),
            '0' => "\0".to_string(),
            '\\' => "\\".to_string(),
            '"' => "\"".to_string(),
            other => other.to_string(),
        }
    }

    /// Parse a standalone scalar (quoted or plain YAML 1.1 resolver).
    fn parse_scalar(trimmed: &str) -> Result<Value, SuitesError> {
        let chars: Vec<char> = trimmed.chars().collect();
        if !chars.is_empty() && (chars[0] == '"' || chars[0] == '\'') {
            let quote = chars[0];
            let mut acc = String::new();
            let mut i = 1usize;
            while i < chars.len() && chars[i] != quote {
                if quote == '"' && chars[i] == '\\' && i + 1 < chars.len() {
                    acc.push_str(&unescape_double_char(chars[i + 1]));
                    i += 2;
                    continue;
                }
                if quote == '\'' && chars[i] == '\'' && i + 1 < chars.len() && chars[i + 1] == '\'' {
                    acc.push('\'');
                    i += 2;
                    continue;
                }
                acc.push(chars[i]);
                i += 1;
            }
            if i >= chars.len() {
                return Err(SuitesError::yaml_error("found unexpected end of stream (unterminated quoted scalar)"));
            }
            return Ok(Value::from(acc));
        }
        scalar_value(trimmed)
    }

    /// YAML 1.1 resolver subset: booleans, null, ints (dec/hex/oct), floats.
    fn scalar_value(raw: &str) -> Result<Value, SuitesError> {
        if raw.is_empty() {
            return Ok(Value::Null);
        }
        let lowered = raw.to_ascii_lowercase();
        match lowered.as_str() {
            "true" | "yes" | "on" => return Ok(Value::Bool(true)),
            "false" | "no" | "off" => return Ok(Value::Bool(false)),
            "null" | "~" | "" => return Ok(Value::Null),
            ".inf" | ".inf+" | "+.inf" => {
                return Ok(Value::Number(crate::utils::py_json::number_from_f64_py(f64::INFINITY)))
            }
            ".inf-" | "-.inf" => {
                return Ok(Value::Number(crate::utils::py_json::number_from_f64_py(
                    f64::NEG_INFINITY,
                )))
            }
            ".nan" => return Ok(Value::Number(crate::utils::py_json::number_from_f64_py(f64::NAN))),
            _ => {}
        }
        if let Some(v) = yaml_int(raw) {
            return Ok(Value::from(v));
        }
        if let Some(v) = yaml_float(raw) {
            return Ok(Value::Number(crate::utils::py_json::number_from_f64_py(v)));
        }
        Ok(Value::from(raw.to_string()))
    }

    fn yaml_int(raw: &str) -> Option<i64> {
        let t = raw.trim();
        let (neg, body) = match t.strip_prefix('-') {
            Some(b) => (true, b),
            None => (false, t.strip_prefix('+').unwrap_or(t)),
        };
        let value = if let Some(hex) = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
            i64::from_str_radix(hex, 16).ok()?
        } else if let Some(oct) = body.strip_prefix("0o").or_else(|| body.strip_prefix("0O")) {
            i64::from_str_radix(oct, 8).ok()?
        } else {
            if body.is_empty() || !body.bytes().all(|b| b.is_ascii_digit() || b == b'_') {
                return None;
            }
            let cleaned: String = body.chars().filter(|c| *c != '_').collect();
            cleaned.parse::<i64>().ok()?
        };
        Some(if neg { -value } else { value })
    }

    fn yaml_float(raw: &str) -> Option<f64> {
        let t = raw.trim();
        if t.is_empty() {
            return None;
        }
        // Plain decimal float with optional exponent (underscores allowed).
        let cleaned: String = t.chars().filter(|c| *c != '_').collect();
        let body = cleaned
            .strip_prefix('+')
            .or_else(|| cleaned.strip_prefix('-'))
            .unwrap_or(&cleaned);
        let has_digit = body.chars().any(|c| c.is_ascii_digit());
        let chars_ok = body
            .chars()
            .all(|c| c.is_ascii_digit() || c == '.' || c == 'e' || c == 'E' || c == '+' || c == '-');
        if !has_digit || !chars_ok {
            return None;
        }
        // Reject strings like "--1", "1.2.3" by attempting a strict parse.
        cleaned.parse::<f64>().ok()
    }
}

// ---------------------------------------------------------------------------
// Name sanitization + config path resolution
// ---------------------------------------------------------------------------

/// Filesystem-safe suite/run directory name (upstream `_sanitize_name`):
/// runs of characters outside `A-Za-z0-9._-` collapse to `_`, leading and
/// trailing `_` are stripped, empty becomes "suite".
fn sanitize_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut last_was_replaced = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
            out.push(c);
            last_was_replaced = false;
        } else {
            if !last_was_replaced {
                out.push('_');
                last_was_replaced = true;
            }
        }
    }
    let stripped = out.trim_matches('_').to_string();
    if stripped.is_empty() {
        "suite".to_string()
    } else {
        stripped
    }
}

/// Anchor a configured path: absolute as-is, else config dir, else cwd
/// (upstream `resolve_config_path`; shared with the scheduler for its
/// `config`/`state_file` entries).
///
/// Paths that exist nowhere are returned cwd-relative so downstream code can
/// raise a precise error naming the missing path.
pub fn resolve_config_path(entry: &str, config_dir: &str) -> String {
    if entry.starts_with('/') {
        return entry.to_string();
    }
    let anchored = crate::intelligence::pycompat::py_normpath(&format!(
        "{}/{}",
        config_dir.trim_end_matches('/'),
        entry
    ));
    if Path::new(&anchored).exists() {
        return py_abspath(&anchored);
    }
    if Path::new(entry).exists() {
        return py_abspath(entry);
    }
    entry.to_string()
}

// ---------------------------------------------------------------------------
// Suite normalization / validation (upstream _validate_str_list + _normalize_suite)
// ---------------------------------------------------------------------------

/// `isinstance(value, str)` / `isinstance(value, list of str)` helpers.
fn value_is_str_list(value: &Value) -> bool {
    value
        .as_array()
        .map(|arr| arr.iter().all(|item| item.is_string()))
        .unwrap_or(false)
}

fn validate_str_list(value: &Value, field: &str, suite: &str) -> Result<Vec<String>, SuitesError> {
    let list: Vec<Value> = match value {
        Value::String(s) => vec![Value::from(s.clone())],
        Value::Array(items) => items.clone(),
        _ => {
            return Err(SuitesError::value_error(format!(
                "Suite '{}': '{}' must be a string or a list of strings, got: {}",
                suite,
                field,
                crate::intelligence::pycompat::py_repr(value)
            )))
        }
    };
    if !value_is_str_list(&Value::Array(list.clone())) {
        return Err(SuitesError::value_error(format!(
            "Suite '{}': '{}' must be a string or a list of strings, got: {}",
            suite,
            field,
            crate::intelligence::pycompat::py_repr(value)
        )));
    }
    Ok(list
        .into_iter()
        .map(|item| item.as_str().unwrap_or_default().to_string())
        .collect())
}

/// One normalized suite config (upstream `_normalize_suite`'s returned dict).
#[derive(Debug, Clone)]
pub struct SuiteConfig {
    pub description: Option<String>,
    /// Anchored tests entries (resolved through `resolve_config_path`).
    pub tests: Option<Vec<String>>,
    /// Anchored plan path (ignored upstream when `tests` is also set).
    pub plan: Option<String>,
    pub tags: Option<Vec<String>>,
    pub retry: i64,
    pub depends_on: Vec<String>,
    /// `env` values are stringified like upstream (`{key: str(value)}`).
    pub env: Vec<(String, String)>,
    pub shared_state: bool,
    pub max_parallel: i64,
    pub skip_on_dependency_failure: bool,
}

impl SuiteConfig {
    /// JSON shape matching the normalized upstream dict (used by tests and
    /// summaries).
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        if let Some(description) = &self.description {
            obj.insert("description".to_string(), Value::from(description.clone()));
        }
        if let Some(tests) = &self.tests {
            obj.insert("tests".to_string(), Value::from(tests.clone()));
        }
        if let Some(plan) = &self.plan {
            obj.insert("plan".to_string(), Value::from(plan.clone()));
        }
        if let Some(tags) = &self.tags {
            obj.insert("tags".to_string(), Value::from(tags.clone()));
        }
        obj.insert("retry".to_string(), Value::from(self.retry));
        obj.insert("depends_on".to_string(), Value::from(self.depends_on.clone()));
        let mut env = Map::new();
        for (key, value) in &self.env {
            env.insert(key.clone(), Value::from(value.clone()));
        }
        obj.insert("env".to_string(), Value::Object(env));
        obj.insert("shared_state".to_string(), Value::from(self.shared_state));
        obj.insert("max_parallel".to_string(), Value::from(self.max_parallel));
        obj.insert(
            "skip_on_dependency_failure".to_string(),
            Value::from(self.skip_on_dependency_failure),
        );
        Value::Object(obj)
    }
}

/// `isinstance(retry, int) and not isinstance(retry, bool)` — JSON bools are
/// ints in Python? No: Python bool is a subclass of int, so True IS an int
/// instance; upstream explicitly rejects bools. serde_json distinguishes
/// Bool from Number natively.
fn value_is_int(value: &Value) -> bool {
    value.is_i64() || value.is_u64()
}

/// Validate one suite entry and fill defaults; raises clear ValueErrors
/// (upstream `_normalize_suite`).
fn normalize_suite(name: &str, cfg: &Value, config_dir: &str) -> Result<SuiteConfig, SuitesError> {
    let cfg = match cfg {
        Value::Object(map) => map,
        other => {
            return Err(SuitesError::value_error(format!(
                "Suite '{}' must be a mapping with at least one of 'tests' or 'plan', got: {}",
                name,
                crate::intelligence::pycompat::py_type_name(other)
            )))
        }
    };

    let unknown: Vec<String> = cfg
        .keys()
        .filter(|key| !VALID_SUITE_KEYS.contains(&key.as_str()))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        let mut sorted_unknown = unknown;
        sorted_unknown.sort();
        log_warn!(
            "Suite '{}' has unknown keys (ignored): {}",
            name,
            sorted_unknown.join(", ")
        );
    }

    let tests_value = cfg.get("tests");
    let plan_value = cfg.get("plan");
    if tests_value.is_none() && plan_value.is_none() {
        return Err(SuitesError::value_error(format!(
            "Suite '{}' must define 'tests' (list of .feature files or directories) and/or 'plan' (path to test_plan.json).",
            name
        )));
    }
    if tests_value.is_some() && plan_value.is_some() {
        log_warn!("Suite '{}' defines both tests and plan; plan is ignored", name);
    }

    let mut normalized = SuiteConfig {
        description: None,
        tests: None,
        plan: None,
        tags: None,
        retry: 0,
        depends_on: Vec::new(),
        env: Vec::new(),
        shared_state: false,
        max_parallel: 1,
        skip_on_dependency_failure: true,
    };

    if let Some(description) = cfg.get("description") {
        if !description.is_string() {
            return Err(SuitesError::value_error(format!(
                "Suite '{}': 'description' must be a string.",
                name
            )));
        }
        normalized.description = Some(description.as_str().unwrap_or_default().to_string());
    }
    if let Some(tests) = tests_value {
        let entries = validate_str_list(tests, "tests", name)?;
        normalized.tests = Some(
            entries
                .iter()
                .map(|entry| resolve_config_path(entry, config_dir))
                .collect(),
        );
    }
    if let Some(plan) = plan_value {
        if !plan.is_string() {
            return Err(SuitesError::value_error(format!(
                "Suite '{}': 'plan' must be a path string to a test_plan.json file.",
                name
            )));
        }
        normalized.plan = Some(resolve_config_path(plan.as_str().unwrap_or_default(), config_dir));
    }
    if let Some(tags) = cfg.get("tags") {
        normalized.tags = Some(validate_str_list(tags, "tags", name)?);
    }

    let retry = cfg.get("retry").cloned().unwrap_or(Value::from(0));
    if !value_is_int(&retry) || retry.is_boolean() || retry.as_i64().unwrap_or_default() < 0 {
        return Err(SuitesError::value_error(format!(
            "Suite '{}': 'retry' must be a non-negative integer, got: {}",
            name,
            crate::intelligence::pycompat::py_repr(&retry)
        )));
    }
    normalized.retry = retry.as_i64().unwrap_or(0);

    let depends_on = match cfg.get("depends_on") {
        // `cfg.get("depends_on") or []` — falsy values collapse to [].
        None | Some(Value::Null) => Value::Array(Vec::new()),
        Some(Value::Array(items)) if items.is_empty() => Value::Array(Vec::new()),
        Some(value) => value.clone(),
    };
    normalized.depends_on = validate_str_list(&depends_on, "depends_on", name)?;

    let env = cfg.get("env").cloned().unwrap_or(Value::Object(Map::new()));
    match &env {
        Value::Null | Value::Object(_) => {}
        _ => {
            return Err(SuitesError::value_error(format!(
                "Suite '{}': 'env' must be a mapping of string keys to values.",
                name
            )))
        }
    }
    if let Value::Object(env_map) = &env {
        for (key, value) in env_map {
            normalized.env.push((key.clone(), crate::intelligence::pycompat::py_str(value)));
        }
    }

    let shared_state = cfg
        .get("shared_state")
        .cloned()
        .unwrap_or(Value::Bool(false));
    if !shared_state.is_boolean() {
        return Err(SuitesError::value_error(format!(
            "Suite '{}': 'shared_state' must be a boolean.",
            name
        )));
    }
    normalized.shared_state = shared_state.as_bool().unwrap_or(false);

    let max_parallel = cfg.get("max_parallel").cloned().unwrap_or(Value::from(1));
    if !value_is_int(&max_parallel)
        || max_parallel.is_boolean()
        || max_parallel.as_i64().unwrap_or_default() < 1
    {
        return Err(SuitesError::value_error(format!(
            "Suite '{}': 'max_parallel' must be a positive integer, got: {}",
            name,
            crate::intelligence::pycompat::py_repr(&max_parallel)
        )));
    }
    normalized.max_parallel = max_parallel.as_i64().unwrap_or(1);

    let skip = cfg
        .get("skip_on_dependency_failure")
        .cloned()
        .unwrap_or(Value::Bool(true));
    if !skip.is_boolean() {
        return Err(SuitesError::value_error(format!(
            "Suite '{}': 'skip_on_dependency_failure' must be a boolean, got: {}",
            name,
            crate::intelligence::pycompat::py_repr(&skip)
        )));
    }
    normalized.skip_on_dependency_failure = skip.as_bool().unwrap_or(true);
    Ok(normalized)
}

/// Load and validate a suites YAML file into `{name: normalized cfg}`
/// (upstream `load_suites`; insertion order preserved).
pub fn load_suites(path: &str) -> Result<Map<String, Value>, SuitesError> {
    if !Path::new(path).is_file() {
        return Err(SuitesError::file_not_found(format!("Suites config not found: {}", path)));
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| {
            let (class, errno, reason): (&str, usize, &str) = match e.kind() {
                std::io::ErrorKind::PermissionDenied => ("PermissionError", 13, "Permission denied"),
                std::io::ErrorKind::IsADirectory => ("IsADirectoryError", 21, "Is a directory"),
                _ => ("OSError", 5, "Input/output error"),
            };
            SuitesError::new(class, format!("[Errno {}] {}: '{}'", errno, reason, path))
        })?;
    let data = yaml::safe_load(&text)?;
    if data.is_null() {
        return Err(SuitesError::value_error(format!(
            "Suites config {} is empty; define at least one suite.",
            path
        )));
    }
    let data_map = match &data {
        Value::Object(map) => map,
        other => {
            return Err(SuitesError::value_error(format!(
                "Suites config {} must be a mapping of suite name to suite config, got: {}",
                path,
                crate::intelligence::pycompat::py_type_name(other)
            )))
        }
    };

    let config_dir = py_dirname(&py_abspath(path));
    let mut out = Map::new();
    for (raw_name, cfg) in data_map {
        let name = raw_name.clone();
        let normalized = normalize_suite(&name, cfg, &config_dir)?;
        out.insert(name, normalized.to_json());
    }
    Ok(out)
}

/// `os.path.dirname` (POSIX).
fn py_dirname(p: &str) -> String {
    match p.rfind('/') {
        Some(idx) if idx == 0 => "/".to_string(),
        Some(idx) => p[..idx].to_string(),
        None => String::new(),
    }
}

// ---------------------------------------------------------------------------
// Plan compilation (upstream _compile_suite_plan via intelligence::test_plan)
// ---------------------------------------------------------------------------

/// Compile a whole test_plan.json into a temporary .feature file
/// (upstream `_compile_suite_plan`). The compilation directory (a
/// `tempfile.mkdtemp` equivalent) is appended to `compiled_dirs` so the
/// caller can remove it once the suite finished (upstream passes `None` to
/// skip tracking; both real call sites track, so the parameter is always a
/// live list here — an untracked caller would discard its own list).
fn compile_suite_plan(name: &str, plan_path: &str, compiled_dirs: &mut Vec<String>) -> Result<String, SuitesError> {
    let plan_value = crate::intelligence::plan_from_json(plan_path).map_err(|exc| {
        // plan_from_json surfaces JSON/pydantic errors verbatim upstream.
        SuitesError::new(exc.class(), exc.message().to_string())
    })?;
    let plan = crate::intelligence::TestPlan::validate(&plan_value).map_err(|exc| {
        SuitesError::new(exc.class(), exc.message().to_string())
    })?;
    let out_dir = mkdtemp(&format!("hercules_suite_{}_", sanitize_name(name)))
        .map_err(|e| SuitesError::new("OSError", e))?;
    compiled_dirs.push(out_dir.clone());
    let out_path = Path::new(&out_dir).join("plan.feature").to_string_lossy().to_string();
    let gherkin = crate::intelligence::compile_plan_to_gherkin(&plan, None);
    std::fs::write(&out_path, gherkin)
        .map_err(|e| SuitesError::new("OSError", format!("{}", e)))?;
    log_info!("Suite '{}': compiled plan {} into {}", name, plan_path, out_path);
    Ok(out_path)
}

/// `tempfile.mkdtemp(prefix=...)` — create a unique directory in the system
/// temp dir with 8 random suffix chars from tempfile's alphabet
/// (`a-z0-9_`); never panics.
fn mkdtemp(prefix: &str) -> Result<String, String> {
    let alphabet = "abcdefghijklmnopqrstuvwxyz0123456789_";
    for _ in 0..64 {
        // Exactly 8 random bytes (a read-to-end would never terminate on the
        // infinite /dev/urandom stream). Degraded entropy fallback: nanosecond
        // counter mixes into the suffix.
        let mut bytes = [0u8; 8];
        let random_ok = (|| -> std::io::Result<()> {
            use std::io::Read;
            std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
            Ok(())
        })()
        .is_ok();
        let suffix: String = {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos() ^ (d.as_secs() as u32))
                .unwrap_or(0);
            (0..8)
                .map(|i| {
                    let raw = if random_ok {
                        bytes[i]
                    } else {
                        let shift = (i * 4) % 32;
                        (((nanos >> shift) & 0xF) * 17) as u8
                    };
                    alphabet[(raw as usize) % alphabet.len()..]
                        .chars()
                        .next()
                        .unwrap_or('_')
                        .to_string()
                })
                .collect()
        };
        let candidate = std::env::temp_dir()
            .join(format!("{}{}", prefix, suffix))
            .to_string_lossy()
            .to_string();
        match std::fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(_) => continue, // collision: mkdtemp retries
        }
    }
    Err("could not create temporary directory".to_string())
}

// ---------------------------------------------------------------------------
// Suite validation + resolution
// ---------------------------------------------------------------------------

/// Validate a suite request up front, before anything is executed
/// (upstream `check_suite_config`). Loads the suites YAML and resolves `name`
/// (including `depends_on` suites) the way `run_suite` will, so a missing/
/// unreadable/invalid file, an unknown suite, a dependency cycle or a suite
/// without features fails here.
pub fn check_suite_config(name: &str, path: &str) -> Result<(), SuitesError> {
    let suites = load_suites(path)?;
    if !suites.contains_key(name) {
        let known = sorted_suite_names(&suites).join(", ");
        let known = if known.is_empty() { "(none)".to_string() } else { known };
        return Err(SuitesError::value_error(format!(
            "Unknown suite '{}'. Known suites: {}.",
            name, known
        )));
    }
    let mut compiled_dirs: Vec<String> = Vec::new();
    // finally: cleanup_compiled_plans(compiled_dirs) — runs on every path.
    let result = resolve_suite(name, &suites, &HashSet::new(), &mut compiled_dirs, true, &mut HashMap::new(), None);
    let _ = cleanup_compiled_plans(&compiled_dirs);
    match result {
        Ok(paths) if paths.is_empty() => Err(SuitesError::value_error(format!(
            "Suite '{}' resolved to zero feature files.",
            name
        ))),
        Ok(_) => Ok(()),
        Err(exc) => Err(exc),
    }
}

/// Remove the temporary compiled-plan directories of a finished suite
/// (upstream `cleanup_compiled_plans`). `HERCULES_KEEP_WORKSPACES=1` opts out
/// (same switch as scenario workspace cleanup in run_manager). Never fails.
pub fn cleanup_compiled_plans(compiled_dirs: &[String]) -> Result<(), ()> {
    if keep_workspaces_enabled() {
        return Ok(());
    }
    for path in compiled_dirs {
        let _ = std::fs::remove_dir_all(path);
    }
    Ok(())
}

/// Expand one tests entry: `*.feature` file, or a dir's `*.feature` children
/// (upstream `_expand_entry`).
fn expand_entry(entry: &str) -> Result<Vec<String>, SuitesError> {
    if Path::new(entry).is_dir() {
        let pattern = format!("{}/*.feature", entry.trim_end_matches('/'));
        let mut features = crate::reporting::bundle::glob(&pattern);
        features.sort();
        if features.is_empty() {
            return Err(SuitesError::value_error(format!(
                "Suite tests entry '{}' is a directory containing no .feature files.",
                entry
            )));
        }
        return Ok(features.iter().map(|p| py_abspath(p)).collect());
    }
    if Path::new(entry).is_file() {
        return Ok(vec![py_abspath(entry)]);
    }
    Err(SuitesError::value_error(format!(
        "Suite tests entry not found: {}",
        entry
    )))
}

/// Warn when a dependency suite's retry/env/max_parallel would be ignored
/// (upstream `_warn_ignored_dep_config`).
fn warn_ignored_dep_config(dep: &str, root: &str, suites: &Map<String, Value>) {
    let dep_cfg = match suites.get(dep).and_then(|v| v.as_object()) {
        Some(cfg) => cfg,
        None => return,
    };
    let root_cfg = match suites.get(root).and_then(|v| v.as_object()) {
        Some(cfg) => cfg,
        None => return,
    };
    let differing: Vec<&str> = [("retry", "0"), ("max_parallel", "1"), ("env", "{}")]
        .iter()
        .filter(|(key, default)| {
            let dep_value = dep_cfg.get(*key).cloned().unwrap_or(Value::Null);
            let root_value = root_cfg.get(*key).cloned().unwrap_or(Value::Null);
            let dep_eff = if dep_value.is_null() {
                Value::from(*default)
            } else {
                dep_value
            };
            let root_eff = if root_value.is_null() {
                Value::from(*default)
            } else {
                root_value
            };
            dep_eff != root_eff
        })
        .map(|(key, _)| *key)
        .collect();
    if !differing.is_empty() {
        log_warn!(
            "Dependency suite '{}' config (retry/env/max_parallel) is ignored when folded into '{}' (differs: {})",
            dep,
            root,
            differing.join(", ")
        );
    }
}

/// Resolve a suite (dependency-first) into ordered unique feature paths
/// (upstream `resolve_suite`).
///
/// `depends_on` suites are expanded before the suite's own tests; cycles
/// raise a `ValueError`. Directories expand to their sorted direct
/// `*.feature` children. A suite with no tests but a `plan` compiles the
/// whole test plan into a temporary feature file; when `compiled_dirs` is
/// given, the temporary compilation directories are appended there so the
/// caller can clean them up after the run.
///
/// With `include_dependencies=false` only the suite's own features are
/// returned (no `depends_on` expansion) — the monitor uses this to execute
/// each suite's own features once per cycle. Compiled plan features are
/// memoized per suite name within one top-level call (`memo`), so a diamond
/// dependency through a plan-based suite compiles the plan once.
#[allow(clippy::too_many_arguments)]
pub fn resolve_suite(
    name: &str,
    suites: &Map<String, Value>,
    seen: &HashSet<String>,
    compiled_dirs: &mut Vec<String>,
    include_dependencies: bool,
    memo: &mut HashMap<String, Vec<String>>,
    root: Option<&str>,
) -> Result<Vec<String>, SuitesError> {
    if !suites.contains_key(name) {
        let known = sorted_suite_names(suites).join(", ");
        let known = if known.is_empty() { "(none)".to_string() } else { known };
        return Err(SuitesError::value_error(format!(
            "Unknown suite '{}'. Known suites: {}.",
            name, known
        )));
    }
    if seen.contains(name) {
        // Upstream f-string renders sorted(seen) — a Python LIST repr:
        // ['a', 'b'] (sorted, single-quoted, bracketed).
        let mut chain: Vec<&String> = seen.iter().collect();
        chain.sort();
        let chain: String = chain
            .iter()
            .map(|s| format!("'{}'", s))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(SuitesError::value_error(format!(
            "Dependency cycle detected involving suite '{}' (chain: [{}]).",
            name, chain
        )));
    }
    let mut seen_here = seen.clone();
    seen_here.insert(name.to_string());
    let root_name = root.unwrap_or(name).to_string();

    let cfg = suites.get(name).cloned().unwrap_or(Value::Null);
    let mut paths: Vec<String> = Vec::new();
    if include_dependencies {
        let depends_on: Vec<String> = match cfg.get("depends_on") {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect(),
            _ => Vec::new(),
        };
        for dep in depends_on {
            if suites.contains_key(&dep) {
                warn_ignored_dep_config(&dep, &root_name, suites);
            }
            let dep_paths = resolve_suite(&dep, suites, &seen_here, compiled_dirs, include_dependencies, memo, Some(&root_name))?;
            paths.extend(dep_paths);
        }
    }

    let tests: Vec<String> = match cfg.get("tests") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect(),
        Some(Value::String(s)) => vec![s.clone()],
        _ => Vec::new(),
    };
    let plan = cfg.get("plan").and_then(|v| v.as_str()).map(|s| s.to_string());
    if tests.is_empty() {
        if let Some(plan_path) = plan {
            let compiled = match memo.get(name) {
                Some(hit) => hit.clone(),
                None => {
                    let compiled = vec![compile_suite_plan(name, &plan_path, compiled_dirs)?];
                    memo.insert(name.to_string(), compiled.clone());
                    compiled
                }
            };
            paths.extend(compiled);
        }
    }

    for entry in &tests {
        paths.extend(expand_entry(entry)?);
    }

    // list(dict.fromkeys(paths)) — unique, order-preserving.
    let mut unique = Vec::with_capacity(paths.len());
    let mut seen_paths: HashSet<&String> = HashSet::new();
    for path in &paths {
        if seen_paths.insert(path) {
            unique.push(path.clone());
        }
    }
    Ok(unique)
}

fn sorted_suite_names(suites: &Map<String, Value>) -> Vec<String> {
    let mut names: Vec<String> = suites.keys().cloned().collect();
    names.sort();
    names
}

// ---------------------------------------------------------------------------
// Totals + suite state JSONL
// ---------------------------------------------------------------------------

/// Testcase-level totals: merged XML counts plus runs that produced no junit
/// (upstream `_totals_from_results`).
///
/// Results without a junit XML (crashed/timeout subprocesses) are not
/// represented in the merged file and are added here so failures never vanish.
pub fn totals_from_results(results: &[FeatureResult], merged: &Map<String, Value>) -> Map<String, Value> {
    let mut totals = Map::new();
    for key in ["total", "passed", "failed", "errors"] {
        let value = merged.get(key).and_then(|v| v.as_i64()).unwrap_or(0);
        totals.insert(key.to_string(), Value::from(value));
    }
    for result in results {
        let counted = result
            .junit_xml
            .as_ref()
            .map(|path| Path::new(path).is_file())
            .unwrap_or(false);
        if counted {
            continue; // already counted via the merged XML
        }
        let total = totals.get("total").and_then(|v| v.as_i64()).unwrap_or(0);
        totals.insert("total".to_string(), Value::from(total + 1));
        if result.ok {
            let passed = totals.get("passed").and_then(|v| v.as_i64()).unwrap_or(0);
            totals.insert("passed".to_string(), Value::from(passed + 1));
        } else if result.exit_code.is_none() {
            let errors = totals.get("errors").and_then(|v| v.as_i64()).unwrap_or(0);
            totals.insert("errors".to_string(), Value::from(errors + 1));
        } else {
            let failed = totals.get("failed").and_then(|v| v.as_i64()).unwrap_or(0);
            totals.insert("failed".to_string(), Value::from(failed + 1));
        }
    }
    totals
}

/// Append one JSON record for `suite` to the suite state file
/// (upstream `append_suite_state`).
///
/// The state file (`{workroot}/suite_state.json`) is append-only JSONL: one
/// JSON object per line, so sequential/concurrent suite completions are
/// collected by appending and readers can tail the file. The record is
/// `{"suite": suite, **entry}`. Each append holds an exclusive `fcntl.flock`
/// on POSIX upstream — no safe std equivalent exists, so this port writes one
/// small `O_APPEND`-style line per call (single-process appends are atomic;
/// cross-process locking is the documented divergence). Best-effort telemetry:
/// I/O failures are logged and swallowed, never raised into the suite run.
pub fn append_suite_state(workroot: &str, suite: &str, entry: &Value) {
    let mut record = Map::new();
    record.insert("suite".to_string(), Value::from(suite.to_string()));
    if let Value::Object(fields) = entry {
        for (key, value) in fields {
            record.insert(key.clone(), value.clone());
        }
    }
    // json.dumps(..., default=str): non-JSON values stringify; ours are JSON
    // already. ensure_ascii=True default, compact default separators.
    let line = format!(
        "{}\n",
        crate::intelligence::pycompat::py_json_dumps(&Value::Object(record), None, false, true)
    );
    let path = Path::new(workroot).join(SUITE_STATE_FILENAME).to_string_lossy().to_string();
    let result = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(workroot)?;
        // append=True encoding="utf-8"
        use std::io::Write;
        let mut handle = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
        handle.write_all(line.as_bytes())?;
        handle.flush()?;
        Ok(())
    })();
    if let Err(exc) = result {
        log_warn!(
            "Suite '{}': could not append suite state to {}: {}",
            suite,
            path,
            exc
        );
    }
}

// ---------------------------------------------------------------------------
// CLI surface (upstream main(); execution excluded, documented)
// ---------------------------------------------------------------------------

/// Parsed `hercules-suite` argparse spec.
#[derive(Debug, Clone)]
pub struct SuiteCliArgs {
    pub suite_name: String,
    pub config: String,
    pub max_parallel: Option<i64>,
    pub out_dir: Option<String>,
}

/// One argparse-level failure (usage/parse error) — exits 2 upstream.
#[derive(Debug, Clone)]
pub struct SuiteCliParseError {
    pub message: String,
}

pub fn parse_suite_args(argv: &[String]) -> Result<Option<SuiteCliArgs>, SuiteCliParseError> {
    let mut args = SuiteCliArgs {
        suite_name: String::new(),
        config: DEFAULT_SUITES_PATH.to_string(),
        max_parallel: None,
        out_dir: None,
    };
    let mut positional: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < argv.len() {
        let arg = &argv[i];
        if arg == "-h" || arg == "--help" {
            return Ok(None);
        } else if arg == "--config" {
            i += 1;
            let raw = argv.get(i).ok_or_else(|| SuiteCliParseError {
                message: "argument --config: expected one argument".to_string(),
            })?;
            args.config = raw.clone();
        } else if let Some(rest) = arg.strip_prefix("--config=") {
            args.config = rest.to_string();
        } else if arg == "--max-parallel" {
            i += 1;
            let raw = argv.get(i).ok_or_else(|| SuiteCliParseError {
                message: "argument --max-parallel: expected one argument".to_string(),
            })?;
            args.max_parallel = Some(
                crate::orchestrator::run_manager::parse_py_int_arg(raw, "--max-parallel")
                    .map_err(|message| SuiteCliParseError { message })?,
            );
        } else if let Some(rest) = arg.strip_prefix("--max-parallel=") {
            args.max_parallel = Some(
                crate::orchestrator::run_manager::parse_py_int_arg(rest, "--max-parallel")
                    .map_err(|message| SuiteCliParseError { message })?,
            );
        } else if arg == "--out-dir" {
            i += 1;
            let raw = argv.get(i).ok_or_else(|| SuiteCliParseError {
                message: "argument --out-dir: expected one argument".to_string(),
            })?;
            args.out_dir = Some(raw.clone());
        } else if let Some(rest) = arg.strip_prefix("--out-dir=") {
            args.out_dir = Some(rest.to_string());
        } else if arg.starts_with('-') && arg.len() > 1 {
            return Err(SuiteCliParseError {
                message: format!("unrecognized arguments: {}", arg),
            });
        } else {
            positional.push(arg.clone());
        }
        i += 1;
    }
    if positional.is_empty() {
        return Err(SuiteCliParseError {
            message: "the following arguments are required: suite_name".to_string(),
        });
    }
    if positional.len() > 1 {
        return Err(SuiteCliParseError {
            message: format!("unrecognized arguments: {}", positional[1..].join(" ")),
        });
    }
    args.suite_name = positional[0].clone();
    Ok(Some(args))
}

pub fn main(argv: &[String]) -> i32 {
    const PROG: &str = "hercules-suite";
    const DESCRIPTION: &str = "Run a named test suite from .hercules/suites.yaml.";
    const USAGE: &str =
        "hercules-suite [-h] [--config CONFIG] [--max-parallel MAX_PARALLEL] [--out-dir OUT_DIR] suite_name";
    let args = match parse_suite_args(argv) {
        Ok(Some(args)) => args,
        Ok(None) => {
            print!(
                "usage: {}\n\n{}\n\noptions:\n  -h, --help            show this help message and exit\n",
                USAGE, DESCRIPTION
            );
            return 0;
        }
        Err(err) => {
            eprintln!("{}: error: {}", PROG, err.message);
            return 2;
        }
    };

    // Configuration problems (missing/unreadable/invalid suites file, unknown
    // suite, dependency cycle, empty suite): one clear line, not a traceback.
    if let Err(exc) = check_suite_config(&args.suite_name, &args.config) {
        let flattened = exc.message().split_whitespace().collect::<Vec<_>>().join(" ");
        eprintln!("{}: error: {}", PROG, flattened);
        return 2;
    }

    eprintln!(
        "{}: error: suite execution requires the live agent runtime (excluded surface in this Rust port)",
        PROG
    );
    2
}

// Compute process exit code from a suite summary (0 when `EXIT_CODE_COMPAT=1`, else 1 on failures).
pub fn exit_code_for_summary(summary: &Map<String, Value>) -> i32 {
    if std::env::var("EXIT_CODE_COMPAT").unwrap_or_default() == "1" {
        return 0;
    }
    let failed = summary.get("failed").and_then(|v| v.as_i64()).unwrap_or(0);
    let errors = summary.get("errors").and_then(|v| v.as_i64()).unwrap_or(0);
    if failed > 0 || errors > 0 {
        1
    } else {
        0
    }
}

// repr() helper used in error messages (kept local for readability).
#[allow(dead_code)]
fn py_repr(value: &Value) -> String {
    crate::intelligence::pycompat::py_repr(value)
}

// Keep py_repr_str referenced (upstream ValueError messages use {value!r}).
#[allow(dead_code)]
fn py_repr_s(value: &str) -> String {
    py_repr_str(value)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn tmpdir(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "herc_suites_test_{}_{}_{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    fn write_suites(path: &Path, content: impl AsRef<str>) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content.as_ref().as_bytes()).unwrap();
    }

    #[test]
    fn yaml_subset_parses_suites_shapes() {
        let parsed = yaml::safe_load(
            "smoke:\n  description: Quick smoke checks\n  tests: [tests/a, 'tests/b c']\n  retry: 1\n  max_parallel: 2\nregression:\n  tests:\n    - tests/r1.feature\n    - tests/r2.feature\n  depends_on: [smoke]\n  env: {FOO: bar, BAZ: qux}\n  shared_state: true\n  skip_on_dependency_failure: false\n",
        )
        .unwrap();
        assert_eq!(parsed["smoke"]["description"], json!("Quick smoke checks"));
        assert_eq!(
            parsed["smoke"]["tests"],
            json!(["tests/a", "tests/b c"])
        );
        assert_eq!(parsed["smoke"]["retry"], json!(1));
        assert_eq!(parsed["smoke"]["max_parallel"], json!(2));
        assert_eq!(parsed["regression"]["env"], json!({"FOO": "bar", "BAZ": "qux"}));
        assert_eq!(parsed["regression"]["shared_state"], json!(true));
        assert_eq!(parsed["regression"]["skip_on_dependency_failure"], json!(false));
        // Comments + scalars + nesting.
        let parsed2 = yaml::safe_load(
            "# leading comment\na:\n  b: 1 # trailing\n  c: 'quoted # keep'\n  d: 0x10\n  e: 1.5\n  f: null\n  g:\n    - x\n    - y\n",
        )
        .unwrap();
        assert_eq!(parsed2["a"]["b"], json!(1));
        assert_eq!(parsed2["a"]["c"], json!("quoted # keep"));
        assert_eq!(parsed2["a"]["d"], json!(16));
        assert_eq!(parsed2["a"]["e"], json!(1.5));
        assert!(parsed2["a"]["f"].is_null());
        assert_eq!(parsed2["a"]["g"], json!(["x", "y"]));
        // Empty document -> None.
        assert!(yaml::safe_load("").unwrap().is_null());
        // Error paths.
        let err = yaml::safe_load("a:\n\tb: 1\n").unwrap_err();
        assert_eq!(err.class(), "YAMLError");
        let err2 = yaml::safe_load("- just\n- a sequence\n  nested: broken\n").unwrap_err();
        assert_eq!(err2.class(), "YAMLError");
    }

    #[test]
    fn load_suites_normalizes_and_fills_defaults() {
        let dir = tmpdir("load");
        let path = dir.join("suites.yaml");
        write_suites(
            &path,
            "smoke:\n  description: Quick\n  tests: ['tests/smoke dir']\n  retry: 1\n",
        );
        // The tests entry must exist under the config dir for
        // resolve_config_path to anchor it absolutely (upstream anchors
        // existing paths; paths that exist nowhere are returned as-is).
        std::fs::create_dir_all(dir.join("tests/smoke dir")).unwrap();
        let suites = load_suites(path.to_str().unwrap()).unwrap();
        let smoke = suites.get("smoke").unwrap().as_object().unwrap();
        assert_eq!(smoke.get("description"), Some(&json!("Quick")));
        assert_eq!(smoke.get("retry"), Some(&json!(1)));
        assert_eq!(smoke.get("max_parallel"), Some(&json!(1)));
        assert_eq!(smoke.get("shared_state"), Some(&json!(false)));
        assert_eq!(smoke.get("depends_on"), Some(&json!([])));
        assert_eq!(smoke.get("skip_on_dependency_failure"), Some(&json!(true)));
        // tests anchored to the config dir (absolute).
        let tests = smoke.get("tests").unwrap().as_array().unwrap();
        assert_eq!(tests.len(), 1);
        assert!(tests[0].as_str().unwrap().starts_with("/"));
        // env stringification: numbers become strings.
        let path2 = dir.join("s2.yaml");
        write_suites(&path2, "e:\n  tests: [t.feature]\n  env:\n    TIMEOUT: 30\n");
        let suites2 = load_suites(path2.to_str().unwrap()).unwrap();
        let env = suites2.get("e").unwrap().get("env").unwrap();
        assert_eq!(env, &json!({"TIMEOUT": "30"}));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn load_suites_rejects_invalid_shapes() {
        let dir = tmpdir("reject");
        // Missing file -> FileNotFoundError with the exact upstream message.
        let err = load_suites(dir.join("nope.yaml").to_str().unwrap()).unwrap_err();
        assert_eq!(err.class(), "FileNotFoundError");
        assert_eq!(err.message(), format!("Suites config not found: {}", dir.join("nope.yaml").display()));
        // Empty document.
        let path = dir.join("empty.yaml");
        write_suites(&path, "# only a comment\n");
        let err = load_suites(path.to_str().unwrap()).unwrap_err();
        assert_eq!(err.class(), "ValueError");
        assert!(err.message().contains("is empty; define at least one suite."));
        // Non-mapping root.
        let path = dir.join("list.yaml");
        write_suites(&path, "- a\n- b\n");
        let err = load_suites(path.to_str().unwrap()).unwrap_err();
        assert!(err.message().contains("must be a mapping of suite name to suite config"));
        // Suite without tests/plan.
        let path = dir.join("no_tests.yaml");
        write_suites(&path, "s:\n  description: nothing\n");
        let err = load_suites(path.to_str().unwrap()).unwrap_err();
        assert!(err.message().contains("must define 'tests'"));
        // Negative retry.
        let path = dir.join("bad_retry.yaml");
        write_suites(&path, "s:\n  tests: [x]\n  retry: -1\n");
        let err = load_suites(path.to_str().unwrap()).unwrap_err();
        assert!(err.message().contains("'retry' must be a non-negative integer"));
        // retry as bool (Python bool is an int subclass — explicitly rejected).
        let path = dir.join("bool_retry.yaml");
        write_suites(&path, "s:\n  tests: [x]\n  retry: true\n");
        let err = load_suites(path.to_str().unwrap()).unwrap_err();
        assert!(err.message().contains("'retry' must be a non-negative integer"));
        // Non-boolean shared_state.
        let path = dir.join("bad_state.yaml");
        write_suites(&path, "s:\n  tests: [x]\n  shared_state: yes-please\n");
        let err = load_suites(path.to_str().unwrap()).unwrap_err();
        assert!(err.message().contains("'shared_state' must be a boolean"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sanitize_name_and_resolve_config_path() {
        assert_eq!(sanitize_name("My Suite!"), "My_Suite");
        assert_eq!(sanitize_name("///"), "suite");
        assert_eq!(sanitize_name("__x__"), "x");
        // Absolute stays as-is.
        assert_eq!(resolve_config_path("/abs/plan.json", "/cfg"), "/abs/plan.json");
        // Relative anchors to the config dir when it exists there.
        let dir = tmpdir("anchor");
        std::fs::create_dir_all(dir.join("cfg/inner")).unwrap();
        std::fs::write(dir.join("cfg/inner/plan.json"), b"{}").unwrap();
        let resolved = resolve_config_path("inner/plan.json", dir.join("cfg").to_str().unwrap());
        assert!(resolved.starts_with('/') && resolved.ends_with("inner/plan.json"));
        // Exists nowhere: returned as-is (cwd-relative) for precise errors.
        assert_eq!(resolve_config_path("missing_thing", "/nonexistent"), "missing_thing");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn resolve_suite_dependency_first_order() {
        let dir = tmpdir("resolve");
        let features = dir.join("features");
        std::fs::create_dir_all(&features).unwrap();
        std::fs::write(features.join("b.feature"), b"F").unwrap();
        std::fs::write(features.join("a.feature"), b"F").unwrap();
        std::fs::write(features.join("c.feature"), b"F").unwrap();
        let path = dir.join("suites.yaml");
        let features_dir = features.to_string_lossy().to_string();
        write_suites(
            &path,
            format!(
                "smoke:\n  tests: [{}]\nregression:\n  tests: [{}]\n  depends_on: [smoke]\n",
                features_dir, features_dir
            ),
        );
        let suites = load_suites(path.to_str().unwrap()).unwrap();
        let resolved =
            resolve_suite("regression", &suites, &HashSet::new(), &mut Vec::new(), true, &mut HashMap::new(), None).unwrap();
        // Dependency features first; directories expand sorted; deduped.
        let names: Vec<String> = resolved
            .iter()
            .map(|p| std::path::Path::new(p).file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["a.feature", "b.feature", "c.feature"]);
        // Unknown suite raises with known names.
        let err =
            resolve_suite("nope", &suites, &HashSet::new(), &mut Vec::new(), true, &mut HashMap::new(), None).unwrap_err();
        assert!(err.message().contains("Known suites: regression, smoke"));
        // Cycle detection.
        let path2 = dir.join("cycle.yaml");
        write_suites(&path2, "a:\n  tests: [x.feature]\n  depends_on: [b]\nb:\n  tests: [y.feature]\n  depends_on: [a]\n");
        let suites2 = load_suites(path2.to_str().unwrap()).unwrap();
        let err2 =
            resolve_suite("a", &suites2, &HashSet::new(), &mut Vec::new(), true, &mut HashMap::new(), None).unwrap_err();
        // The cycle is detected on the RE-ENTRY of suite 'a' (seen = {a, b}
        // at that point), exactly like upstream resolve_suite.
        assert!(err2.message().contains("Dependency cycle detected involving suite 'a'"));
        assert!(err2.message().contains("chain: ['a', 'b']"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn resolve_suite_missing_entry_and_empty_dir() {
        let dir = tmpdir("entry");
        let path = dir.join("suites.yaml");
        write_suites(&path, "s:\n  tests: [/definitely/not/here.feature]\n");
        let suites = load_suites(path.to_str().unwrap()).unwrap();
        let err =
            resolve_suite("s", &suites, &HashSet::new(), &mut Vec::new(), true, &mut HashMap::new(), None).unwrap_err();
        assert!(err.message().contains("Suite tests entry not found:"));
        let empty_dir = dir.join("empty_features");
        std::fs::create_dir_all(&empty_dir).unwrap();
        let path2 = dir.join("s2.yaml");
        write_suites(&path2, format!("s:\n  tests: [{}]\n", empty_dir.display()));
        let suites2 = load_suites(path2.to_str().unwrap()).unwrap();
        let err2 =
            resolve_suite("s", &suites2, &HashSet::new(), &mut Vec::new(), true, &mut HashMap::new(), None).unwrap_err();
        assert!(err2.message().contains("is a directory containing no .feature files."));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn resolve_suite_compiles_plan_when_tests_empty() {
        let dir = tmpdir("plan");
        // A minimal valid test plan (intelligence::test_plan schema).
        let plan = dir.join("plan.json");
        std::fs::write(
            &plan,
            json!({
                "name": "Demo plan",
                "requirements": [
                    {
                        "id": "R1",
                        "title": "Login works",
                        "steps": ["open app", "log in"],
                        "acceptance_criteria": ["dashboard visible"],
                        "tags": ["login"]
                    }
                ]
            })
            .to_string(),
        )
        .unwrap();
        let path = dir.join("suites.yaml");
        write_suites(&path, format!("plan_suite:\n  plan: {}\n", plan.display()));
        let suites = load_suites(path.to_str().unwrap()).unwrap();
        let mut compiled_dirs: Vec<String> = Vec::new();
        let resolved = resolve_suite(
            "plan_suite",
            &suites,
            &HashSet::new(),
            &mut compiled_dirs,
            true,
            &mut HashMap::new(),
            None,
        )
        .unwrap();
        assert_eq!(resolved.len(), 1);
        assert!(resolved[0].ends_with("/plan.feature"));
        assert!(std::path::Path::new(&resolved[0]).is_file());
        let feature = std::fs::read_to_string(&resolved[0]).unwrap();
        assert!(feature.contains("Feature:"));
        assert_eq!(compiled_dirs.len(), 1);
        // Diamond memoization: two suites depending on the plan suite compile once.
        // Upstream `_expand_entry` raises ValueError for a missing tests entry,
        // so the scaffolding suites need a real .feature file (absolute path,
        // like check_suite_config_validates_up_front).
        let dummy = dir.join("dummy.feature");
        std::fs::write(&dummy, b"Feature: dummy\n  Scenario: placeholder\n    Given nothing\n").unwrap();
        let path2 = dir.join("diamond.yaml");
        write_suites(
            &path2,
            format!(
                "plan_suite:\n  plan: {}\na:\n  tests: [{}]\n  depends_on: [plan_suite]\nb:\n  tests: [{}]\n  depends_on: [a, plan_suite]\nroot:\n  tests: [{}]\n  depends_on: [a, b]\n",
                plan.display(),
                dummy.display(),
                dummy.display(),
                dummy.display()
            ),
        );
        let suites2 = load_suites(path2.to_str().unwrap()).unwrap();
        let mut compiled2: Vec<String> = Vec::new();
        let mut memo: HashMap<String, Vec<String>> = HashMap::new();
        let resolved2 = resolve_suite(
            "root",
            &suites2,
            &HashSet::new(),
            &mut compiled2,
            true,
            &mut memo,
            None,
        )
        .unwrap();
        let plan_feature_count = resolved2.iter().filter(|p| p.ends_with("plan.feature")).count();
        assert_eq!(plan_feature_count, 1, "plan compiled once via memo");
        assert_eq!(compiled2.len(), 1);
        // Cleanup removes the temp dirs.
        cleanup_compiled_plans(&compiled2).unwrap();
        assert!(!std::path::Path::new(&compiled2[0]).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn check_suite_config_validates_up_front() {
        let dir = tmpdir("check");
        let path = dir.join("suites.yaml");
        let features = dir.join("features");
        std::fs::create_dir_all(&features).unwrap();
        std::fs::write(features.join("a.feature"), b"F").unwrap();
        write_suites(
            &path,
            format!("s:\n  tests: [{}]\ncyclic:\n  depends_on: [cyclic]\n  tests: [{}]\n", features.display(), features.display()),
        );
        check_suite_config("s", path.to_str().unwrap()).unwrap();
        let err = check_suite_config("unknown", path.to_str().unwrap()).unwrap_err();
        assert!(err.message().contains("Unknown suite 'unknown'. Known suites: cyclic, s."));
        let err2 = check_suite_config("cyclic", path.to_str().unwrap()).unwrap_err();
        assert!(err2.message().contains("Dependency cycle detected"));
        // Missing config file.
        let err3 = check_suite_config("s", dir.join("none.yaml").to_str().unwrap()).unwrap_err();
        assert_eq!(err3.class(), "FileNotFoundError");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn totals_from_results_counts_junitless_runs() {
        let dir = tmpdir("totals");
        // The merged fixture already counts result 1 (passed) and result 3
        // (failed); result 1's junit must EXIST so it is skipped like
        // upstream (`if result.junit_xml and os.path.isfile(...): continue`).
        let counted_junit = dir.join("counted_result.xml");
        std::fs::write(&counted_junit, "<testsuite/>").unwrap();
        let merged: Map<String, Value> = serde_json::from_value(json!({
            "total": 2, "passed": 1, "failed": 1, "errors": 0
        }))
        .unwrap();
        let results = vec![
            FeatureResult { ok: true, junit_xml: Some(counted_junit.to_string_lossy().to_string()), ..Default::default() },
            FeatureResult { ok: false, exit_code: None, junit_xml: None, ..Default::default() },
            FeatureResult { ok: false, exit_code: Some(2), junit_xml: None, ..Default::default() },
        ];
        let totals = totals_from_results(&results, &merged);
        // Only the two junitless runs are folded in: 2+2 total, the crashed
        // run (exit None) counts as an error, the failed exit as a failure.
        assert_eq!(totals.get("total"), Some(&json!(4)));
        assert_eq!(totals.get("passed"), Some(&json!(1)));
        assert_eq!(totals.get("failed"), Some(&json!(2)));
        assert_eq!(totals.get("errors"), Some(&json!(1)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn append_suite_state_writes_valid_jsonl_lines() {
        let dir = tmpdir("state");
        let entry: Map<String, Value> = serde_json::from_value(json!({
            "total": 3, "passed": 2, "failed": 1, "errors": 0, "retries_used": 1
        }))
        .unwrap();
        append_suite_state(dir.to_str().unwrap(), "smoke", &Value::Object(entry));
        let content = std::fs::read_to_string(dir.join(SUITE_STATE_FILENAME)).unwrap();
        let line = content.trim_end();
        let parsed: Value = crate::utils::py_json::parse(line).unwrap();
        assert_eq!(parsed["suite"], json!("smoke"));
        assert_eq!(parsed["total"], json!(3));
        assert_eq!(parsed["retries_used"], json!(1));
        // Second append produces a second line.
        let entry2: Map<String, Value> = serde_json::from_value(json!({"total": 1, "passed": 1, "failed": 0, "errors": 0, "retries_used": 0})).unwrap();
        append_suite_state(dir.to_str().unwrap(), "other", &Value::Object(entry2));
        let content2 = std::fs::read_to_string(dir.join(SUITE_STATE_FILENAME)).unwrap();
        assert_eq!(content2.lines().count(), 2);
        // Unwritable workroot is swallowed (best-effort telemetry).
        append_suite_state("/proc/definitely/not/writable", "x", &json!({"total": 1}));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cli_args_parse_and_error_shapes() {
        let args = parse_suite_args(&[
            "smoke".to_string(),
            "--config".to_string(),
            "/tmp/s.yaml".to_string(),
            "--max-parallel".to_string(),
            "4".to_string(),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(args.suite_name, "smoke");
        assert_eq!(args.config, "/tmp/s.yaml");
        assert_eq!(args.max_parallel, Some(4));
        assert!(args.out_dir.is_none());
        // Default config.
        let d = parse_suite_args(&["smoke".to_string()]).unwrap().unwrap();
        assert_eq!(d.config, DEFAULT_SUITES_PATH);
        assert!(d.max_parallel.is_none());
        // Help.
        assert!(parse_suite_args(&["--help".to_string()]).unwrap().is_none());
        // Errors.
        assert!(parse_suite_args(&[]).is_err());
        assert!(parse_suite_args(&["--bogus".to_string()]).is_err());
        assert!(parse_suite_args(&["--config".to_string()]).is_err());
    }

    #[test]
    fn cli_main_clean_config_errors() {
        let dir = tmpdir("cli");
        // Missing config -> exit 2, one clean stderr line.
        let code = main(&[
            "smoke".to_string(),
            "--config".to_string(),
            dir.join("none.yaml").to_string_lossy().to_string(),
        ]);
        assert_eq!(code, 2);
        // Invalid YAML -> exit 2 (not a traceback).
        let path = dir.join("broken.yaml");
        std::fs::write(&path, "a:\n\tbroken\n").unwrap();
        let code2 = main(&["smoke".to_string(), "--config".to_string(), path.to_string_lossy().to_string()]);
        assert_eq!(code2, 2);
        // Unknown suite -> exit 2.
        let path2 = dir.join("ok.yaml");
        std::fs::write(&path2, "s:\n  tests: [/nowhere]\n").unwrap();
        let code3 = main(&["nope".to_string(), "--config".to_string(), path2.to_string_lossy().to_string()]);
        assert_eq!(code3, 2);
        // Valid config: run execution is the documented exclusion -> exit 2
        // with the explicit stderr note (never a fake success).
        let path3 = dir.join("good.yaml");
        let features = dir.join("features");
        std::fs::create_dir_all(&features).unwrap();
        std::fs::write(features.join("a.feature"), b"F").unwrap();
        std::fs::write(&path3, format!("s:\n  tests: [{}]\n", features.display())).unwrap();
        let code4 = main(&["s".to_string(), "--config".to_string(), path3.to_string_lossy().to_string()]);
        assert_eq!(code4, 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn exit_code_for_summary_and_dep_config_warning() {
        let mut summary: Map<String, Value> = Map::new();
        summary.insert("failed".to_string(), json!(1));
        summary.insert("errors".to_string(), json!(0));
        assert_eq!(exit_code_for_summary(&summary), 1);
        summary.insert("failed".to_string(), json!(0));
        assert_eq!(exit_code_for_summary(&summary), 0);
        std::env::set_var("EXIT_CODE_COMPAT", "1");
        assert_eq!(exit_code_for_summary(&summary), 0);
        std::env::remove_var("EXIT_CODE_COMPAT");

        let mut suites = Map::new();
        suites.insert(
            "dep".to_string(),
            json!({"tests": ["a.feature"], "retry": 2, "max_parallel": 3}),
        );
        suites.insert("root".to_string(), json!({"tests": ["b.feature"], "retry": 0, "max_parallel": 1}));
        warn_ignored_dep_config("dep", "root", &suites);
        // Matching config stays quiet (no assertion — log-only behavior).
        suites.insert("dep2".to_string(), json!({"tests": ["a.feature"]}));
        warn_ignored_dep_config("dep2", "root", &suites);
    }
}
