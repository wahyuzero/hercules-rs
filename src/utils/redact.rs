#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/utils/redact.py` — shared redaction helpers
//! for log output and log artifacts.
//!
//! Single home for the userinfo-URL strip and the header / post-data secret
//! redaction, so every logger that writes credentials into files or
//! artifacts uses the same implementation. The `urllib.parse` primitives
//! (`urlsplit`, `urlunsplit`) come from the sibling [`crate::utils::url_guard`]
//! port; `unquote_plus`/`parse_qsl`/`urlencode` are ported here locally with
//! CPython semantics (percent-decoding with `errors="replace"`, `+` → space,
//! `quote_plus` encoding for `urlencode`).
//!
//! Documented adaptations:
//! - `redact_url`'s urlsplit rejection cases (`Invalid IPv6 URL`, invalid
//!   port) raise upstream `ValueError` → the fallback path; identical here.
//!   The NFKC netloc check is approximated (see url_guard module docs).
//! - `json.dumps(..., ensure_ascii=False)` maps to `serde_json::to_string`
//!   (keeping non-ASCII characters unescaped).
//! - `scrub_secret_values` sorts by character length descending (Python
//!   `len` counts code points, not UTF-8 bytes); Python's set order for
//!   equal-length values is arbitrary, this port is deterministic.

use serde_json::{Map, Value};

use crate::utils::model_utils::python_repr_str;
use crate::utils::url_guard::{urlsplit, urlunsplit};

// ---------------------------------------------------------------------------
// Text-level URL mapping (linear scan)
// ---------------------------------------------------------------------------

/// Fallback userinfo strip for URLs that urlsplit rejects: everything from
/// `//` up to and including the next `@` (before any `/`, `@`) is dropped.
const USERINFO_RE: &str = r"//[^/@\s]*@";

/// The one "URL embedded in free text" pattern: the `://` and the URL body
/// up to a delimiter; the scheme before it is found by a bounded backwards
/// scan (not by the regex), avoiding quadratic backtracking.
const URL_IN_TEXT_RE: &str = r#"://[^\s'"<>]+"#;

const SCHEME_CHARS: &str =
    "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+.-";
const MAX_SCHEME_LEN: usize = 32;

/// Replace every `scheme://body` URL embedded in `text` with `rewrite(url)`;
/// linear in len(text).
fn map_urls_in_text(text: &str, rewrite: impl Fn(&str) -> String) -> String {
    let re = match regex::Regex::new(URL_IN_TEXT_RE) {
        Ok(re) => re,
        Err(_) => return text.to_string(),
    };
    let mut pieces: Vec<&str> = Vec::new();
    let mut redacted: Vec<String> = Vec::new();
    let mut cursor = 0usize;
    for m in re.find_iter(text) {
        let scheme_end = m.start();
        let mut begin = scheme_end;
        let floor = cursor.max(scheme_end.saturating_sub(MAX_SCHEME_LEN));
        let bytes = text.as_bytes();
        while begin > floor && SCHEME_CHARS.contains(bytes[begin - 1] as char) {
            begin -= 1;
        }
        // A scheme starts with a letter.
        while begin < scheme_end && !bytes[begin].is_ascii_alphabetic() {
            begin += 1;
        }
        if begin == scheme_end {
            continue;
        }
        pieces.push(&text[cursor..begin]);
        let rewritten = rewrite(&text[begin..m.end()]);
        redacted.push(rewritten);
        cursor = m.end();
    }
    pieces.push(&text[cursor..]);
    let mut out = String::with_capacity(text.len());
    for (i, piece) in pieces.iter().enumerate() {
        out.push_str(piece);
        if let Some(r) = redacted.get(i) {
            out.push_str(r);
        }
    }
    out
}

/// `redact_url(url)` — strip userinfo and redact sensitive query values from
/// a URL; never raises.
pub fn redact_url(url: &str) -> String {
    if url.is_empty() {
        return url.to_string();
    }
    let parsed = match urlsplit(url) {
        Ok(p) => p,
        Err(_) => return redact_url_fallback(url),
    };
    let redacted_query = redact_query(&parsed.query);
    let redacted_path = redact_path(&parsed.path);
    let redacted_fragment = redact_fragment(&parsed.fragment);
    if parsed.username().is_none()
        && parsed.password().is_none()
        && redacted_query == parsed.query
        && redacted_path == parsed.path
        && redacted_fragment == parsed.fragment
    {
        return url.to_string();
    }
    let host = parsed.hostname().unwrap_or_default();
    let port = match parsed.port() {
        Ok(p) => p,
        Err(_) => None,
    };
    // IPv6 literal needs brackets back.
    let mut netloc = if host.contains(':') {
        format!("[{}]", host)
    } else {
        host.clone()
    };
    if let Some(p) = port {
        netloc = format!("{}:{}", netloc, p);
    }
    urlunsplit(&parsed.scheme, Some(&netloc), &redacted_path, &redacted_query, &redacted_fragment)
}

/// `redact_webhook_url(url)` — log-safe form: `scheme://host[:port]` plus a
/// masked path; never raises. Userinfo, path segments, query and fragment
/// are dropped; a non-empty path becomes `/[REDACTED]`.
pub fn redact_webhook_url(url: &str) -> String {
    if url.is_empty() {
        return url.to_string();
    }
    // try/except Exception → "[unparsable-url]"
    let inner = || -> Result<String, ()> {
        let parsed = urlsplit(url.trim()).map_err(|_| ())?;
        let host = parsed.hostname().unwrap_or_default();
        if parsed.scheme.is_empty() || host.is_empty() {
            return Err(());
        }
        let mut netloc = if host.contains(':') {
            format!("[{}]", host)
        } else {
            host.clone()
        };
        if let Ok(Some(p)) = parsed.port() {
            netloc = format!("{}:{}", netloc, p);
        }
        let path = if !parsed.path.trim_matches('/').is_empty() {
            format!("/{}", REDACTED_PLACEHOLDER)
        } else {
            String::new()
        };
        Ok(format!("{}://{}{}", parsed.scheme, netloc, path))
    };
    inner().unwrap_or_else(|_| "[unparsable-url]".to_string())
}

/// `redact_webhook_text(text, url="")` — mask every URL inside `text` with
/// `redact_webhook_url`; the exact `url` is replaced first so URLs the regex
/// would cut short cannot leak either. Never raises.
pub fn redact_webhook_text(text: &str, url: &str) -> String {
    let mut out = text.to_string();
    if !url.is_empty() {
        out = out.replace(url, &redact_webhook_url(url));
    }
    map_urls_in_text(&out, redact_webhook_url)
}

// ---------------------------------------------------------------------------
// Query / path / fragment redaction
// ---------------------------------------------------------------------------

/// Query parameter names whose values must never reach log output.
pub const REDACTED_QUERY_PARAM_NAMES: [&str; 22] = [
    "token",
    "access_token",
    "api_key",
    "apikey",
    "key",
    "secret",
    "password",
    "passwd",
    "pwd",
    "sig",
    "signature",
    "auth",
    "jwt",
    "access_key",
    "accesskey",
    "session",
    "sessionid",
    "session_id",
    "sid",
    "x-amz-signature",
    "x-amz-credential",
    "x-amz-security-token",
];

/// Name suffixes that mark signed-URL / key parameters.
const SENSITIVE_QUERY_NAME_SUFFIXES: [&str; 7] =
    ["signature", "_sig", "-sig", "_key", "-key", "_session", "-session"];

/// Well-known non-secret `*_key` names kept readable in logs.
const BENIGN_KEY_QUERY_NAMES: [&str; 12] = [
    "sort_key",
    "sort-key",
    "order_key",
    "order-key",
    "primary_key",
    "primary-key",
    "foreign_key",
    "foreign-key",
    "partition_key",
    "partition-key",
    "cache_key",
    "cache-key",
];

fn is_sensitive_query_name(name: &str) -> bool {
    let lowered = name.to_lowercase().trim().to_string();
    if BENIGN_KEY_QUERY_NAMES.contains(&lowered.as_str()) {
        return false;
    }
    REDACTED_QUERY_PARAM_NAMES.contains(&lowered.as_str())
        || SENSITIVE_QUERY_NAME_SUFFIXES
            .iter()
            .any(|s| lowered.ends_with(s))
        || is_sensitive_name(&lowered)
}

/// `unquote_plus` — replace `+` with space and decode `%XX` sequences as
/// UTF-8 with `errors="replace"`; invalid escapes stay literal.
pub(crate) fn unquote_plus(s: &str) -> String {
    let plus_fixed = s.replace('+', " ");
    if !plus_fixed.contains('%') {
        return plus_fixed;
    }
    let chars: Vec<char> = plus_fixed.chars().collect();
    let mut out = String::with_capacity(plus_fixed.len());
    let mut pending: Vec<u8> = Vec::new();
    let flush = |pending: &mut Vec<u8>, out: &mut String| {
        if !pending.is_empty() {
            out.push_str(&String::from_utf8_lossy(pending));
            pending.clear();
        }
    };
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '%' && i + 2 < chars.len() {
            let h = chars[i + 1];
            let l = chars[i + 2];
            if let (Some(hv), Some(lv)) = (h.to_digit(16), l.to_digit(16)) {
                pending.push((hv * 16 + lv) as u8);
                i += 3;
                continue;
            }
        }
        flush(&mut pending, &mut out);
        out.push(chars[i]);
        i += 1;
    }
    flush(&mut pending, &mut out);
    out
}

/// `quote_plus(s, safe='')` — always-safe `A-Za-z0-9_.-~`, space → `+`.
fn quote_plus(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// `parse_qsl(qs, keep_blank_values=True)` — `&`-separated pairs.
fn parse_qsl(qs: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for name_value in qs.split('&') {
        // `if name_value or strict_parsing` — empty segments are skipped.
        if name_value.is_empty() {
            continue;
        }
        let (name, value) = match name_value.split_once('=') {
            Some((n, v)) => (n, v),
            None => (name_value, ""),
        };
        // keep_blank_values=True: blanks are kept.
        out.push((unquote_plus(name), unquote_plus(value)));
    }
    out
}

/// Redact the value of one raw `name=value` query pair when the name is
/// sensitive.
fn redact_query_pair(pair: &str) -> String {
    if !pair.contains('=') {
        // partition: no separator → return pair unchanged.
        return pair.to_string();
    }
    let (name, _value) = pair.split_once('=').unwrap_or((pair, ""));
    let decoded_name = unquote_plus(name);
    if is_sensitive_query_name(&decoded_name) {
        format!("{}={}", name, REDACTED_PLACEHOLDER)
    } else {
        pair.to_string()
    }
}

/// Redact sensitive query parameter values (`&` and `;` separated); every
/// other character is kept verbatim.
fn redact_query(query: &str) -> String {
    if query.is_empty() {
        return query.to_string();
    }
    // _QUERY_SEPARATOR_RE.split(query) keeps separators at odd indexes.
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    for c in query.chars() {
        if c == '&' || c == ';' {
            parts.push(std::mem::take(&mut current));
            parts.push(c.to_string());
        } else {
            current.push(c);
        }
    }
    parts.push(current);
    parts
        .iter()
        .enumerate()
        .map(|(i, part)| {
            if i % 2 == 0 {
                redact_query_pair(part)
            } else {
                part.clone()
            }
        })
        .collect()
}

/// Redact `;name=value` matrix parameters of every path segment
/// (`/a;token=x/b`).
fn redact_path(path: &str) -> String {
    if !path.contains(';') {
        return path.to_string();
    }
    path.split('/')
        .map(|segment| {
            let mut seg = segment.split(';');
            let head = seg.next().unwrap_or("");
            let mut out = head.to_string();
            for param in seg {
                out.push(';');
                out.push_str(&redact_query_pair(param));
            }
            out
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Redact `#access_token=...` style (OAuth implicit flow) and
/// `#/route?token=...` fragments.
fn redact_fragment(fragment: &str) -> String {
    if fragment.is_empty() || !fragment.contains('=') {
        return fragment.to_string();
    }
    match fragment.split_once('?') {
        Some((head, query)) => format!("{}?{}", head, redact_query(query)),
        None => redact_query(fragment),
    }
}

/// Best-effort userinfo strip for unparsable URLs; never returns credentials.
fn redact_url_fallback(url: &str) -> String {
    let re = regex::Regex::new(USERINFO_RE).ok();
    let redacted = match re {
        Some(re) => re.replace_all(url, "//").to_string(),
        None => {
            // If even the regex strip fails: scheme-only placeholder.
            match url.split_once("://") {
                None => return "[unparsable-url]".to_string(),
                Some((scheme, _)) => return format!("{}://[unparsable]", scheme),
            }
        }
    };
    let (body, fragment) = match redacted.split_once('#') {
        Some((b, f)) => (b.to_string(), f.to_string()),
        None => (redacted.clone(), String::new()),
    };
    let has_hash = redacted.contains('#');
    let (head, query) = match body.split_once('?') {
        Some((h, q)) => (h.to_string(), q.to_string()),
        None => (body.clone(), String::new()),
    };
    let has_qmark = body.contains('?');
    let head = redact_path(&head);
    let mut out = head;
    if has_qmark {
        out.push('?');
        out.push_str(&redact_query(&query));
    }
    if has_hash {
        out.push('#');
        out.push_str(&redact_fragment(&fragment));
    }
    out
}

/// `redact_text_urls(text)` — run `redact_url` over every URL embedded in
/// `text` (e.g. an exception message); never raises.
pub fn redact_text_urls(text: &str) -> String {
    map_urls_in_text(text, redact_url)
}

// ---------------------------------------------------------------------------
// Header / post-data redaction
// ---------------------------------------------------------------------------

/// Header keys whose values must never reach the network logs (case-
/// insensitive substrings).
pub const REDACTED_HEADER_PATTERNS: [&str; 8] = [
    "authorization",
    "cookie",
    "proxy-authorization",
    "token",
    "api-key",
    "api_key",
    "apikey",
    "secret",
];

/// Key patterns redacted inside request post data (case-insensitive
/// substrings).
pub const REDACTED_POST_DATA_PATTERNS: [&str; 9] = [
    "password",
    "passwd",
    "pwd",
    "secret",
    "token",
    "authorization",
    "api-key",
    "api_key",
    "apikey",
];

pub const REDACTED_PLACEHOLDER: &str = "[REDACTED]";

/// Parsed JSON bodies are only walked this many levels deep.
pub const POST_DATA_REDACTION_MAX_DEPTH: i64 = 1;

/// The API tool logs walk deeper; the node budget bounds the work.
pub const API_LOG_REDACTION_MAX_DEPTH: i64 = 8;
pub const API_LOG_REDACTION_MAX_NODES: i64 = 10_000;

fn multipart_secret_re() -> Option<regex::Regex> {
    let pattern = format!(
        r#"(name="[^"]*(?:{})[^"]*"[^>\r\n]*\r?\n\r?\n)([^\r\n]*)"#,
        REDACTED_POST_DATA_PATTERNS.join("|")
    );
    regex::RegexBuilder::new(&pattern)
        .case_insensitive(true)
        .build()
        .ok()
}

/// Return headers with sensitive values replaced by "[REDACTED]" (never
/// raises; non-dict headers pass through).
pub fn redact_sensitive_headers(headers: &Value) -> Value {
    let map = match headers {
        Value::Object(m) => m,
        other => return other.clone(),
    };
    let mut out = Map::new();
    for (key, value) in map {
        let key_lower = key.to_lowercase();
        if REDACTED_HEADER_PATTERNS
            .iter()
            .any(|p| key_lower.contains(p))
        {
            out.insert(key.clone(), Value::from(REDACTED_PLACEHOLDER));
        } else {
            out.insert(key.clone(), value.clone());
        }
    }
    Value::Object(out)
}

/// Redact sensitive keys inside a parsed JSON object, walking nested
/// containers up to `max_depth` levels (budget-bounded beyond the constant
/// POST_DATA_REDACTION_MAX_DEPTH, exactly like upstream).
pub fn redact_json_secrets(value: &Value, depth: i64, max_depth: i64, budget: &mut i64) -> Value {
    let map = match value {
        Value::Object(m) => m,
        other => return other.clone(),
    };
    let mut out = Map::new();
    for (key, item) in map {
        let key_lower = key.to_lowercase();
        if REDACTED_POST_DATA_PATTERNS
            .iter()
            .any(|p| key_lower.contains(p))
        {
            out.insert(key.clone(), Value::from(REDACTED_PLACEHOLDER));
        } else if depth < max_depth {
            out.insert(
                key.clone(),
                redact_nested(item, depth + 1, max_depth, budget),
            );
        } else {
            out.insert(key.clone(), item.clone());
        }
    }
    Value::Object(out)
}

/// Descend into a dict/list found at `depth` (lists do not add a level for
/// their dict entries).
fn redact_nested(item: &Value, depth: i64, max_depth: i64, budget: &mut i64) -> Value {
    match item {
        Value::Object(_) => redact_json_secrets(item, depth, max_depth, budget),
        Value::Array(items) => {
            if depth > POST_DATA_REDACTION_MAX_DEPTH {
                if *budget <= 0 {
                    return item.clone();
                }
                *budget -= 1;
            }
            let mut entries = Vec::with_capacity(items.len());
            for entry in items {
                match entry {
                    Value::Object(_) => {
                        entries.push(redact_json_secrets(entry, depth, max_depth, budget))
                    }
                    Value::Array(_) if depth < max_depth => {
                        entries.push(redact_nested(entry, depth + 1, max_depth, budget))
                    }
                    other => entries.push(other.clone()),
                }
            }
            Value::Array(entries)
        }
        other => other.clone(),
    }
}

/// Redact password-like field values in an urlencoded form body.
fn redact_form_data_secrets(post_data: &str) -> String {
    let pairs = parse_qsl(post_data);
    if pairs.is_empty() {
        return post_data.to_string();
    }
    let redacted: Vec<String> = pairs
        .into_iter()
        .map(|(key, value)| {
            let key_lower = key.to_lowercase();
            if REDACTED_POST_DATA_PATTERNS
                .iter()
                .any(|p| key_lower.contains(p))
            {
                format!("{}={}", quote_plus(&key), quote_plus(REDACTED_PLACEHOLDER))
            } else {
                format!("{}={}", quote_plus(&key), quote_plus(&value))
            }
        })
        .collect();
    redacted.join("&")
}

/// Best-effort redaction of secrets inside request post data (never raises).
/// JSON bodies (objects and top-level arrays) have sensitive keys redacted at
/// the top level and `max_depth` nesting levels; urlencoded form bodies have
/// password-like field values redacted; multipart bodies via a single bounded
/// regex pass. Anything else (and any parse failure) is returned untouched.
pub fn redact_post_data(post_data: &str, content_type: &str, max_depth: i64) -> Value {
    if post_data.is_empty() {
        return Value::from(post_data);
    }
    let stripped = post_data.trim_start();
    if stripped.starts_with('{') {
        // json.loads(post_data) — Python acceptance via the py_json layer.
        if let Ok(parsed) = crate::utils::py_json::parse(post_data) {
            if parsed.is_object() {
                let mut budget = API_LOG_REDACTION_MAX_NODES;
                let redacted = redact_json_secrets(&parsed, 0, max_depth, &mut budget);
                // json.dumps(..., ensure_ascii=False): NaN/Infinity tokens and
                // bigint digits verbatim (py_json dump).
                return Value::from(crate::utils::py_json::dump(&redacted));
            }
            return Value::from(post_data);
        }
        return Value::from(post_data);
    }
    if stripped.starts_with('[') {
        if let Ok(parsed) = crate::utils::py_json::parse(post_data) {
            if let Value::Array(items) = &parsed {
                // Top-level array: redact each dict element at depth 0;
                // non-dict elements pass through untouched.
                let mut budget = API_LOG_REDACTION_MAX_NODES;
                let out: Vec<Value> = items
                    .iter()
                    .map(|entry| {
                        if entry.is_object() {
                            redact_json_secrets(entry, 0, max_depth, &mut budget)
                        } else {
                            entry.clone()
                        }
                    })
                    .collect();
                return Value::from(crate::utils::py_json::dump(&Value::Array(out)));
            }
            return Value::from(post_data);
        }
        return Value::from(post_data);
    }
    let content_type_lower = content_type.to_lowercase();
    if content_type_lower.contains("x-www-form-urlencoded") {
        return Value::from(redact_form_data_secrets(post_data));
    }
    if content_type_lower.contains("multipart/form-data") {
        if let Some(re) = multipart_secret_re() {
            return Value::from(
                re.replace_all(post_data, "${1}[REDACTED]").to_string(),
            );
        }
    }
    Value::from(post_data)
}

// ---------------------------------------------------------------------------
// Names and values
// ---------------------------------------------------------------------------

/// Name fragments that mark a variable / JSONPath / field as secret-bearing
/// (the post-data patterns plus a few that only show up in names).
pub const SENSITIVE_NAME_PARTS: [&str; 14] = [
    "password",
    "passwd",
    "pwd",
    "secret",
    "token",
    "authorization",
    "api-key",
    "api_key",
    "apikey",
    "cookie",
    "credential",
    "bearer",
    "private_key",
    "private-key",
];

/// Secret values shorter than this are not scrubbed from free text.
/// Length is counted in characters (code points), matching Python `len`.
pub const MIN_SCRUBBED_SECRET_LENGTH: usize = 3;

/// True when `name` (a variable name, JSONPath, field) suggests it holds a
/// secret.
pub fn is_sensitive_name(name: &str) -> bool {
    let lowered = name.to_lowercase();
    SENSITIVE_NAME_PARTS.iter().any(|part| lowered.contains(part))
}

/// Replace every occurrence of each known secret value inside `text`
/// (longest first).
pub fn scrub_secret_values(text: &str, secret_values: &[String]) -> String {
    // Count characters (Unicode code points) rather than UTF-8 bytes for length sorting.
    let mut values: Vec<&String> = secret_values
        .iter()
        .filter(|v| v.chars().count() >= MIN_SCRUBBED_SECRET_LENGTH)
        .collect();
    // Dedupe preserving first-seen order, then stable-sort by length desc
    // (Python's set order for equal lengths is arbitrary; this is fixed).
    let mut seen: Vec<&String> = Vec::new();
    for v in values.drain(..) {
        if !seen.contains(&v) {
            seen.push(v);
        }
    }
    seen.sort_by_key(|v| std::cmp::Reverse(v.chars().count()));
    let mut out = text.to_string();
    for value in seen {
        out = out.replace(value.as_str(), REDACTED_PLACEHOLDER);
    }
    out
}

/// Recursively redact secrets in a JSON value (infallible):
/// - a `key_hint` (JSONPath, variable name, ...) that is secret-bearing
///   redacts the whole value;
/// - dicts/lists have sensitive keys redacted (same rules as logged request
///   bodies);
/// - strings have known `secret_values` scrubbed and URL credentials/query
///   secrets stripped.
pub fn redact_value(value: &Value, key_hint: &str, secret_values: &[String]) -> Value {
    // Upstream check order matters: None/bool pass through first, then the
    // sensitive key_hint masks ANY value (including numbers), and only then
    // are int/float values passed through untouched ("42" under "password"
    // redacts; "42" under a benign hint survives).
    match value {
        Value::Null | Value::Bool(_) => return value.clone(),
        _ => {}
    }
    if is_sensitive_name(key_hint) {
        return Value::from(REDACTED_PLACEHOLDER);
    }
    if matches!(value, Value::Number(_)) {
        return value.clone();
    }
    match value {
        Value::Object(_) => {
            let mut budget = API_LOG_REDACTION_MAX_NODES;
            let redacted_map = redact_json_secrets(value, 0, POST_DATA_REDACTION_MAX_DEPTH, &mut budget);
            if let Value::Object(map) = &redacted_map {
                let mut out = Map::new();
                for (key, item) in map {
                    out.insert(
                        key.clone(),
                        redact_value(item, key, secret_values),
                    );
                }
                Value::Object(out)
            } else {
                redacted_map
            }
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| redact_value(item, "", secret_values))
                .collect(),
        ),
        Value::String(s) => {
            let text = scrub_secret_values(s, secret_values);
            if text.contains("://") {
                Value::from(redact_text_urls(&text))
            } else {
                Value::from(text)
            }
        }
        other => other.clone(),
    }
}

/// Python `repr(url)` for log messages that quote a URL
/// (helper for sibling modules).
#[allow(dead_code)]
pub(crate) fn py_repr_url(url: &str) -> String {
    python_repr_str(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn redact_url_strips_userinfo_and_sensitive_query() {
        assert_eq!(
            redact_url("https://user:token@host/path?a=1&token=sekret"),
            "https://host/path?a=1&token=[REDACTED]"
        );
        // Non-sensitive query values stay readable.
        assert_eq!(
            redact_url("https://host/path?q=hello"),
            "https://host/path?q=hello"
        );
        // IPv6 host keeps brackets.
        assert_eq!(
            redact_url("http://u:p@[::1]:8080/x"),
            "http://[::1]:8080/x"
        );
    }

    #[test]
    fn redact_url_fallback_for_unparsable() {
        // Bad IPv6 brackets → regex strip fallback.
        assert_eq!(
            redact_url("https://user:pass@[::1/x?token=abc"),
            "https://[::1/x?token=[REDACTED]"
        );
        // Idempotent on already-redacted values.
        let once = redact_url("https://h/p?token=[REDACTED]");
        assert_eq!(redact_url(&once), once);
    }

    #[test]
    fn redact_query_and_matrix_params() {
        assert_eq!(
            redact_path("/a;token=x/b;session=y/c"),
            "/a;token=[REDACTED]/b;session=[REDACTED]/c"
        );
        assert_eq!(
            redact_fragment("access_token=zzz"),
            "access_token=[REDACTED]"
        );
        assert_eq!(
            redact_fragment("/route?token=zzz"),
            "/route?token=[REDACTED]"
        );
    }

    #[test]
    fn redact_webhook_url_masks_path_and_query() {
        assert_eq!(
            redact_webhook_url("https://hooks.example.com/services/T/B/SECRET"),
            "https://hooks.example.com/[REDACTED]"
        );
        assert_eq!(
            redact_webhook_url("https://discord.example/api/webhooks/1/tok?wait=1"),
            "https://discord.example/[REDACTED]"
        );
        assert_eq!(redact_webhook_url("notaurl"), "[unparsable-url]");
        assert_eq!(redact_webhook_url(""), "");
    }

    #[test]
    fn redact_text_urls_and_webhook_text() {
        let msg = "request failed: http://user:pw@host/p?token=abc status 500";
        assert_eq!(
            redact_text_urls(msg),
            "request failed: http://host/p?token=[REDACTED] status 500"
        );
        let msg2 = "connect to https://hooks.x/services/T/B/S failed";
        assert_eq!(
            redact_webhook_text(msg2, ""),
            "connect to https://hooks.x/[REDACTED] failed"
        );
    }

    #[test]
    fn sensitive_names_and_scrubbing() {
        assert!(is_sensitive_name("access_token"));
        assert!(is_sensitive_name("X-Api-Key"));
        assert!(!is_sensitive_name("monitor"));
        let out = scrub_secret_values("login with hunter2 now", &["hunter2".to_string()]);
        assert_eq!(out, "login with [REDACTED] now");
        // Short secrets are not scrubbed.
        assert_eq!(
            scrub_secret_values("ab cd", &["ab".to_string(), "cd".to_string()]),
            "ab cd"
        );
        // Longest first avoids partial overlaps.
        let out2 = scrub_secret_values(
            "key",
            &["longsecretkey".to_string(), "key".to_string()],
        );
        assert_eq!(out2, "[REDACTED]");
    }

    #[test]
    fn scrub_secret_values_min_length_counts_chars() {
        // 2 chars (6 UTF-8 bytes) stays below MIN_SCRUBBED_SECRET_LENGTH and remains untouched.
        assert_eq!(
            scrub_secret_values("unicode 中文🔐", &["中文".to_string()]),
            "unicode 中文🔐"
        );
        // 3 chars (9 bytes) → scrubbed.
        assert_eq!(
            scrub_secret_values("unicode 中文中🔐", &["中文中".to_string()]),
            "unicode [REDACTED]🔐"
        );
        // ASCII boundary: 2 chars kept, 3 chars scrubbed.
        assert_eq!(
            scrub_secret_values("ab cd", &["ab".to_string()]),
            "ab cd"
        );
        assert_eq!(
            scrub_secret_values("abc here", &["abc".to_string()]),
            "[REDACTED] here"
        );
        // '👍' is 1 code point (4 bytes) → not scrubbed; 3 code points →
        // scrubbed.
        assert_eq!(
            scrub_secret_values("emoji 👍 ok", &["👍".to_string()]),
            "emoji 👍 ok"
        );
        assert_eq!(
            scrub_secret_values("emoji 👍👍👍 ok", &["👍👍👍".to_string()]),
            "emoji [REDACTED] ok"
        );
        // Mixed ASCII + multi-byte secrets both count chars.
        assert_eq!(
            scrub_secret_values("abc and 中文中", &["abc".to_string(), "中文中".to_string()]),
            "[REDACTED] and [REDACTED]"
        );
    }

    #[test]
    fn scrub_secret_values_longest_first_by_char_length() {
        // Char-length sort with mixed multi-byte secrets ('abcd' = 4 chars /
        // 4 bytes, '中中中' = 3 chars / 9 bytes). Occurrences are disjoint
        // here, so both end up replaced.
        assert_eq!(
            scrub_secret_values("abcd中中中", &["中中中".to_string(), "abcd".to_string()]),
            "[REDACTED][REDACTED]"
        );
        // Order discriminator: byte-length sort would replace '中中中' (9
        // bytes) first, yielding 'ab[REDACTED]'; Python char-length sort
        // replaces 'ab中中' (4 chars) first, consuming the overlap.
        assert_eq!(
            scrub_secret_values("ab中中中", &["中中中".to_string(), "ab中中".to_string()]),
            "[REDACTED]中"
        );
        // Equal char length: both scrubbed, order between ties is irrelevant.
        assert_eq!(
            scrub_secret_values("aaa bbb", &["bbb".to_string(), "aaa".to_string()]),
            "[REDACTED] [REDACTED]"
        );
        // Multi-occurrence: every occurrence replaced.
        assert_eq!(
            scrub_secret_values("x中文中y中文中z", &["中文中".to_string()]),
            "x[REDACTED]y[REDACTED]z"
        );
    }

    #[test]
    fn redact_json_and_form_post_data() {
        let body = r#"{"user": "u", "password": "p", "meta": {"api_key": "k", "note": "n"}}"#;
        let out = redact_post_data(body, "application/json", POST_DATA_REDACTION_MAX_DEPTH);
        let parsed: Value = crate::utils::py_json::parse(out.as_str().unwrap()).unwrap();
        assert_eq!(parsed["password"], json!("[REDACTED]"));
        // depth 1: the nested api_key is redacted via the nested walk.
        assert_eq!(parsed["meta"]["api_key"], json!("[REDACTED]"));
        assert_eq!(parsed["user"], json!("u"));
        assert_eq!(parsed["meta"]["note"], json!("n"));

        let form = "username=u1&password=secret+pass&keep=1";
        let out2 = redact_post_data(form, "application/x-www-form-urlencoded", 1);
        assert_eq!(out2, json!("username=u1&password=%5BREDACTED%5D&keep=1"));

        // Top-level arrays.
        let arr = r#"[{"token": "t"}, {"ok": 1}]"#;
        let out3 = redact_post_data(arr, "application/json", 1);
        let parsed3: Value = crate::utils::py_json::parse(out3.as_str().unwrap()).unwrap();
        assert_eq!(parsed3[0]["token"], json!("[REDACTED]"));
        assert_eq!(parsed3[1]["ok"], json!(1));

        // Multipart.
        let mp = "--x\r\nContent-Disposition: form-data; name=\"password\"\r\n\r\nhunter2\r\n--x--";
        let out4 = redact_post_data(mp, "multipart/form-data; boundary=x", 1);
        assert!(out4.as_str().unwrap().contains("[REDACTED]"));
        assert!(!out4.as_str().unwrap().contains("hunter2"));
    }

    #[test]
    fn redact_sensitive_headers_masks_keys() {
        let headers = json!({"Authorization": "Bearer abc", "X-Ok": "1", "Set-Cookie": "c=1"});
        let out = redact_sensitive_headers(&headers);
        assert_eq!(out["Authorization"], json!("[REDACTED]"));
        assert_eq!(out["X-Ok"], json!("1"));
        assert_eq!(out["Set-Cookie"], json!("[REDACTED]"));
        // Non-dict passes through.
        assert_eq!(redact_sensitive_headers(&json!(5)), json!(5));
    }

    #[test]
    fn redact_value_rules() {
        let secrets = vec!["topsecret".to_string()];
        assert_eq!(redact_value(&json!(true), "token", &secrets), json!(true));
        assert_eq!(redact_value(&Value::Null, "token", &secrets), Value::Null);
        assert_eq!(redact_value(&json!(5), "", &secrets), json!(5));
        // "monitor" is genuinely benign (see is_sensitive_name tests below);
        // note a hint merely containing "secret" (e.g. "not-a-secret") is
        // sensitive by substring containment upstream.
        assert_eq!(redact_value(&json!(5), "monitor", &secrets), json!(5));
        assert_eq!(
            redact_value(&json!(42), "password", &secrets),
            json!("[REDACTED]")
        );
        assert_eq!(
            redact_value(&json!(1.5), "password", &secrets),
            json!("[REDACTED]")
        );
        assert_eq!(
            redact_value(&json!(-7), "api-key", &secrets),
            json!("[REDACTED]")
        );
        // Sensitive key hint redacts the whole value ("auth" alone is NOT
        // in SENSITIVE_NAME_PARTS upstream; token-bearing names are).
        assert_eq!(
            redact_value(&json!("value"), "access_token", &secrets),
            json!("[REDACTED]")
        );
        assert_eq!(
            redact_value(&json!("value"), "auth_header", &secrets),
            json!("value")
        );
        // Nested dict: sensitive keys redacted, values recursed with hints.
        let out = redact_value(
            &json!({"nested": {"api_key": "k", "plain": "see topsecret here"}, "n": 1}),
            "",
            &secrets,
        );
        assert_eq!(out["nested"]["api_key"], json!("[REDACTED]"));
        assert_eq!(out["nested"]["plain"], json!("see [REDACTED] here"));
        assert_eq!(out["n"], json!(1));
        // Strings get URL credentials stripped.
        assert_eq!(
            redact_value(&json!("https://u:p@h/x"), "", &secrets),
            json!("https://h/x")
        );
    }

    #[test]
    fn unquote_plus_semantics() {
        assert_eq!(unquote_plus("a+b%20c"), "a b c");
        assert_eq!(unquote_plus("100%"), "100%");
        assert_eq!(unquote_plus("a%zz"), "a%zz");
        // Invalid UTF-8 bytes become the replacement char.
        assert_eq!(unquote_plus("%ff"), "\u{fffd}");
    }

    #[test]
    fn url_in_text_requires_a_scheme_and_a_body() {
        // `host:port` / `file:line` / ratio in free text is NOT a URL.
        assert_eq!(
            redact_webhook_text("error at file.txt:100", ""),
            "error at file.txt:100"
        );
        assert_eq!(redact_text_urls("error at file.txt:100"), "error at file.txt:100");
        assert_eq!(redact_text_urls("ratio 3:1 and time 12:30"), "ratio 3:1 and time 12:30");
        assert_eq!(redact_webhook_text("time a:30", ""), "time a:30");
        assert_eq!(redact_webhook_text("RFC:3986 reference", ""), "RFC:3986 reference");
    }

    #[test]
    fn url_in_text_redacts_embedded_urls() {
        // Embedded URL: text-urls keeps the path and masks sensitive query
        // values; webhook-text masks the whole path.
        assert_eq!(
            redact_text_urls("see https://secret.example.com/path?token=abc now"),
            "see https://secret.example.com/path?token=[REDACTED] now"
        );
        assert_eq!(
            redact_webhook_text("see https://secret.example.com/path?token=abc now", ""),
            "see https://secret.example.com/[REDACTED] now"
        );
        // Two URLs in one line; userinfo stripped by redact_url.
        assert_eq!(
            redact_text_urls(
                "go https://a.example.com/p?token=t1 then http://user:pw@b.example.org/q?api_key=k2 end"
            ),
            "go https://a.example.com/p?token=[REDACTED] then http://b.example.org/q?api_key=[REDACTED] end"
        );
        // URL at the very end of the string.
        assert_eq!(
            redact_text_urls("trailing https://end.example.com/x?token=zzz"),
            "trailing https://end.example.com/x?token=[REDACTED]"
        );
        assert_eq!(
            redact_webhook_text("trailing https://end.example.com/x?token=zzz", ""),
            "trailing https://end.example.com/[REDACTED]"
        );
    }

    #[test]
    fn url_in_text_scheme_edges() {
        // Custom scheme: redact_url keeps it verbatim (nothing to strip);
        // webhook-text still masks the path.
        assert_eq!(redact_text_urls("custom x-app://data/123 here"), "custom x-app://data/123 here");
        assert_eq!(
            redact_webhook_text("custom x-app://data/123 here", ""),
            "custom x-app://data/[REDACTED] here"
        );
        // ftp is a recognized scheme; redact_url has nothing to change.
        assert_eq!(
            redact_text_urls("ftp://files.example.com/dir"),
            "ftp://files.example.com/dir"
        );
        assert_eq!(
            redact_webhook_text("ftp://files.example.com/dir", ""),
            "ftp://files.example.com/[REDACTED]"
        );
        // `://` with no scheme before it (and a one-char scheme) stays put.
        assert_eq!(redact_text_urls("orphan ://orphan/run"), "orphan ://orphan/run");
        assert_eq!(redact_webhook_text("orphan ://orphan/run", ""), "orphan ://orphan/run");
        assert_eq!(redact_text_urls("one a://b here"), "one a://b here");
        assert_eq!(redact_webhook_text("one a://b here", ""), "one a://b here");
        // `://` with nothing after it (delimiter follows immediately).
        assert_eq!(redact_text_urls("plain ftp:// no path"), "plain ftp:// no path");
    }
}
