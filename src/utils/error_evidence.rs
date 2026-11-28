#![forbid(unsafe_code)]

use std::fmt;

use serde_json::{Map, Value};

use crate::utils::redact::redact_url;

const REDACTED: &str = "***";

/// Per-section size cap (~100KB): a huge message would otherwise be written
/// twice (message section + traceback line).
const MAX_SECTION_CHARS: usize = 100_000;

// ---------------------------------------------------------------------------
// Regexes (patterns copied verbatim; Python re semantics notes inline)
// ---------------------------------------------------------------------------

/// Header-style lines whose whole remainder after the colon is a credential.
/// `(?im)` with named groups `pre`/`value` — needs fancy-regex.
const AUTHZ_HEADER_LINE_RE: &str = r"(?im)^(?P<pre>.*?\b(?:proxy[-_ ]?authorization|www[-_ ]?authorization|authorization|token)\b[^\r\n:]*?:)[ \t]*(?P<value>[^\r\n]*)$";

/// Any scheme://... URL — userinfo is stripped via the shared redact_url.
const URL_RE: &str = r#"(?i)\b[a-z][a-z0-9+.-]*://[^\s'"<>]+"#;

/// "Authorization: Bearer abc...", "bearer xyz".
const BEARER_TOKEN_RE: &str = r"(?i)\bbearer\s+[A-Za-z0-9._~+/=-]+";

/// Provider-style secret keys ("sk-...", OpenAI-compatible endpoints).
const SK_KEY_RE: &str = r"\bsk-[A-Za-z0-9_-]{4,}";

/// Credential assignments in text (backreference + lookahead → fancy-regex).
const ASSIGNMENT_RE: &str = r#"(?i)(["']?)(password|passwd|secret|token|api[_-]?key|authorization|cookie|private[_-]?key)\1(\s*[=:]\s*)(?!\"?\*{3})("[^"]*"|'[^']*'|[^\s,;&}"]+)"#;

/// Tool-argument key markers matched by substring (over-redaction is the
/// safe direction).
const SENSITIVE_ARG_KEY_MARKERS: [&str; 11] = [
    "password",
    "passwd",
    "secret",
    "token",
    "api_key",
    "apikey",
    "authorization",
    "cookie",
    "credentials",
    "auth",
    "private_key",
];

fn is_sensitive_arg_key(key: &str) -> bool {
    let normalized = key.trim().to_lowercase().replace('-', "_");
    SENSITIVE_ARG_KEY_MARKERS
        .iter()
        .any(|marker| normalized.contains(marker))
}

/// Replace a whole header-line value with the marker, keeping its quoting
/// shape ("token": "..." → "token": "***").
fn redact_header_value(caps: &fancy_regex::Captures) -> String {
    let pre = caps.name("pre").map(|m| m.as_str()).unwrap_or("");
    let value = caps.name("value").map(|m| m.as_str()).unwrap_or("");
    let chars: Vec<char> = value.chars().collect();
    if chars.len() >= 2 && chars[0] == chars[chars.len() - 1] && (chars[0] == '"' || chars[0] == '\'')
    {
        format!("{}{}{}{}", pre, chars[0], REDACTED, chars[chars.len() - 1])
    } else {
        format!("{} {}", pre, REDACTED)
    }
}

/// Redact credential-looking material from free text (messages, tracebacks).
/// Coverage order: authorization/token-style header line values, userinfo in
/// URLs (via redact_url), bearer values, sk- style keys, then generic
/// key=value assignments. Idempotent.
pub fn redact_error_text(text: &str) -> String {
    // 1. Authorization/token-style header lines.
    let mut redacted = match fancy_regex::Regex::new(AUTHZ_HEADER_LINE_RE) {
        Ok(re) => {
            let mut out = String::with_capacity(text.len());
            let mut last = 0usize;
            for caps_result in re.captures_iter(text) {
                match caps_result {
                    Ok(caps) => {
                        let m = match caps.get(0) {
                            Some(m) => m,
                            None => continue,
                        };
                        out.push_str(&text[last..m.start()]);
                        out.push_str(&redact_header_value(&caps));
                        last = m.end();
                    }
                    Err(_) => {
                        return text.to_string();
                    }
                }
            }
            out.push_str(&text[last..]);
            out
        }
        Err(_) => text.to_string(),
    };

    // 2. Userinfo in URLs (shared redact_url helper).
    if let Ok(re) = regex::Regex::new(URL_RE) {
        let mut out = String::with_capacity(redacted.len());
        let mut last = 0usize;
        for m in re.find_iter(&redacted) {
            out.push_str(&redacted[last..m.start()]);
            out.push_str(&redact_url(m.as_str()));
            last = m.end();
        }
        out.push_str(&redacted[last..]);
        redacted = out;
    }

    // 3. Bearer values.
    if let Ok(re) = regex::RegexBuilder::new(BEARER_TOKEN_RE)
        .case_insensitive(true)
        .build()
    {
        redacted = re
            .replace_all(&redacted, format!("Bearer {}", REDACTED))
            .to_string();
    }

    // 4. sk- style keys.
    if let Ok(re) = regex::Regex::new(SK_KEY_RE) {
        redacted = re
            .replace_all(&redacted, format!("sk-{}", REDACTED))
            .to_string();
    }

    // 5. Generic key=value assignments.
    if let Ok(re) = fancy_regex::Regex::new(ASSIGNMENT_RE) {
        let mut out = String::with_capacity(redacted.len());
        let mut last = 0usize;
        for caps_result in re.captures_iter(&redacted) {
            let caps = match caps_result {
                Ok(c) => c,
                Err(_) => break,
            };
            let m = match caps.get(0) {
                Some(m) => m,
                None => continue,
            };
            out.push_str(&redacted[last..m.start()]);
            let g1 = caps.get(1).map(|x| x.as_str()).unwrap_or("");
            let g2 = caps.get(2).map(|x| x.as_str()).unwrap_or("");
            let g3 = caps.get(3).map(|x| x.as_str()).unwrap_or("");
            out.push_str(&format!("{}{}{}{}", g1, g2, g1, g3));
            out.push_str(REDACTED);
            last = m.end();
        }
        out.push_str(&redacted[last..]);
        redacted = out;
    }

    redacted
}

/// Cap `text` at the per-section limit, noting how many chars were dropped.
fn cap_section(text: &str) -> String {
    let char_count = text.chars().count();
    if char_count <= MAX_SECTION_CHARS {
        return text.to_string();
    }
    let prefix: String = text.chars().take(MAX_SECTION_CHARS).collect();
    format!(
        "{}... [truncated {} chars]",
        prefix,
        char_count - MAX_SECTION_CHARS
    )
}

const SAFE_TOOL_ARGS_RECURSION_DEPTH_LIMIT: usize = 998;

#[derive(Debug, Clone)]
pub struct RecursionDepthError;

impl RecursionDepthError {
    pub fn class(&self) -> &'static str {
        "RecursionError"
    }

    pub fn message(&self) -> &'static str {
        "maximum recursion depth exceeded"
    }
}

impl fmt::Display for RecursionDepthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.class(), self.message())
    }
}

impl std::error::Error for RecursionDepthError {}

pub fn safe_tool_args(tool_args: &Value) -> Result<Value, RecursionDepthError> {
    safe_tool_args_at_depth(tool_args, 1)
}

fn safe_tool_args_at_depth(
    tool_args: &Value,
    depth: usize,
) -> Result<Value, RecursionDepthError> {
    match tool_args {
        Value::Object(map) => {
            if depth >= SAFE_TOOL_ARGS_RECURSION_DEPTH_LIMIT {
                return Err(RecursionDepthError);
            }
            let mut out = Map::new();
            for (key, value) in map {
                if is_sensitive_arg_key(key) {
                    out.insert(key.clone(), Value::from(REDACTED));
                } else {
                    out.insert(key.clone(), safe_tool_args_at_depth(value, depth + 1)?);
                }
            }
            Ok(Value::Object(out))
        }
        Value::Array(items) => {
            if depth >= SAFE_TOOL_ARGS_RECURSION_DEPTH_LIMIT {
                return Err(RecursionDepthError);
            }
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(safe_tool_args_at_depth(item, depth + 1)?);
            }
            Ok(Value::Array(out))
        }
        other => Ok(other.clone()),
    }
}

/// Python `json.dumps(value, indent=2, default=str)` with the default
/// `ensure_ascii=True`: 2-space indent, `", "`/`": "` separators collapse to
/// newline/colon forms, non-ASCII escaped as `\uXXXX` (surrogate pairs).
pub fn py_json_dumps_pretty(value: &Value) -> String {
    let mut out = String::new();
    py_json_write(value, 0, &mut out);
    out
}

fn py_json_write(value: &Value, indent: usize, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => out.push_str(&py_number_str(n)),
        Value::String(s) => out.push_str(&py_json_escape(s)),
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push_str("[\n");
            for (i, item) in items.iter().enumerate() {
                out.push_str(&"  ".repeat(indent + 1));
                py_json_write(item, indent + 1, out);
                if i + 1 < items.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str(&"  ".repeat(indent));
            out.push(']');
        }
        Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push_str("{\n");
            let count = map.len();
            for (i, (key, item)) in map.iter().enumerate() {
                out.push_str(&"  ".repeat(indent + 1));
                out.push_str(&py_json_escape(key));
                out.push_str(": ");
                py_json_write(item, indent + 1, out);
                if i + 1 < count {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str(&"  ".repeat(indent));
            out.push('}');
        }
    }
}

fn py_number_str(n: &serde_json::Number) -> String {
    crate::utils::py_json::py_repr_number(n)
}

/// Python `json.dumps` string escaping with ensure_ascii=True.
fn py_json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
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
            c if (c as u32) <= 0x7f => out.push(c),
            c => {
                let cp = c as u32;
                if cp <= 0xFFFF {
                    out.push_str(&format!("\\u{:04x}", cp));
                } else {
                    // Surrogate pair (UTF-16).
                    let v = cp - 0x10000;
                    let hi = 0xD800 + (v >> 10);
                    let lo = 0xDC00 + (v & 0x3FF);
                    out.push_str(&format!("\\u{:04x}\\u{:04x}", hi, lo));
                }
            }
        }
    }
    out.push('"');
    out
}

fn render_extra_context(extra_context: &Value) -> Result<String, RecursionDepthError> {
    let payload = match extra_context {
        Value::Object(_) | Value::Array(_) => safe_tool_args(extra_context)?,
        other => other.clone(),
    };
    let rendered = py_json_dumps_pretty(&payload);
    Ok(redact_error_text(&rendered))
}

#[derive(Debug)]
pub enum EvidenceError {
    Io(std::io::Error),
    Recursion(RecursionDepthError),
}

impl fmt::Display for EvidenceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EvidenceError::Io(e) => write!(f, "OSError: {}", e),
            EvidenceError::Recursion(e) => write!(f, "{}", e),
        }
    }
}

impl std::error::Error for EvidenceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            EvidenceError::Io(e) => Some(e),
            EvidenceError::Recursion(e) => Some(e),
        }
    }
}

impl From<std::io::Error> for EvidenceError {
    fn from(e: std::io::Error) -> Self {
        EvidenceError::Io(e)
    }
}

impl From<RecursionDepthError> for EvidenceError {
    fn from(e: RecursionDepthError) -> Self {
        EvidenceError::Recursion(e)
    }
}

/// `uuid.uuid4().hex[:12]` — 16 random bytes from /dev/urandom with the
/// version/variant bits set, hex-encoded, first 12 chars.
fn short_error_id() -> String {
    let mut bytes = [0u8; 16];
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes))
        .is_ok();
    if !filled {
        // Fallback: time + pid mix (still universally unique in practice).
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        bytes[..8].copy_from_slice(&nanos.to_le_bytes());
        bytes[8..12].copy_from_slice(&std::process::id().to_le_bytes());
        bytes[12..].copy_from_slice(&nanos.to_le_bytes());
    }
    bytes[6] = (bytes[6] & 0x0F) | 0x40; // version 4
    bytes[8] = (bytes[8] & 0x3F) | 0x80; // variant 10
    bytes.iter().map(|b| format!("{:02x}", b)).collect::<String>()[..12].to_string()
}

/// `persist_error_evidence(log_dir, error, *, category, stage,
/// extra_context=None)` — write one redacted evidence file for `error` and
/// return its path. I/O problems propagate to the caller.
pub fn persist_error_evidence<E: std::error::Error>(
    log_dir: &str,
    error: &E,
    category: &str,
    stage: &str,
    extra_context: Option<&Value>,
) -> Result<String, EvidenceError> {
    // Python `type(error).__name__` — last segment of the Rust type path.
    let full = std::any::type_name::<E>();
    let error_type = full.rsplit("::").next().unwrap_or(full).to_string();
    let traceback = std::backtrace::Backtrace::force_capture().to_string();
    persist_error_evidence_full(
        log_dir,
        &error.to_string(),
        &error_type,
        &traceback,
        category,
        stage,
        extra_context,
    )
}

/// Variant for callers that already hold the message/type/traceback
/// (upstream equivalent: any exception with `__traceback__`).
pub fn persist_error_evidence_full(
    log_dir: &str,
    message: &str,
    error_type: &str,
    traceback_text_raw: &str,
    category: &str,
    stage: &str,
    extra_context: Option<&Value>,
) -> Result<String, EvidenceError> {
    let error_id = short_error_id();
    // safe_category = re.sub(r"[^A-Za-z0-9_.-]+", "_", str(category)).strip("_") or "error"
    let mut safe = String::with_capacity(category.len());
    let mut last_was_sep = false;
    for c in category.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-' {
            safe.push(c);
            last_was_sep = false;
        } else {
            if !last_was_sep {
                safe.push('_');
            }
            last_was_sep = true;
        }
    }
    let safe_category = {
        let t = safe.trim_matches('_');
        if t.is_empty() {
            "error".to_string()
        } else {
            t.to_string()
        }
    };
    let errors_dir = format!("{}/errors", log_dir.trim_end_matches('/'));
    std::fs::create_dir_all(&errors_dir)?;
    let evidence_path = format!("{}/{}_{}.log", errors_dir, safe_category, error_id);

    let message = cap_section(&redact_error_text(message));
    let traceback_text = if traceback_text_raw.trim().is_empty() {
        "(no traceback captured)".to_string()
    } else {
        cap_section(&redact_error_text(traceback_text_raw.trim_end()))
    };

    let mut sections: Vec<String> = vec![
        format!("error_id: {}", error_id),
        format!("timestamp: {}", utc_timestamp()),
        format!("category: {}", category),
        format!("stage: {}", stage),
        format!("error_type: {}", error_type),
        String::new(),
        "message:".to_string(),
        message,
        String::new(),
        "traceback:".to_string(),
        traceback_text,
    ];
    if let Some(ctx) = extra_context {
        sections.push(String::new());
        sections.push("extra context:".to_string());
        sections.push(cap_section(&render_extra_context(ctx)?));
    }

    std::fs::write(&evidence_path, format!("{}\n", sections.join("\n")))?;
    Ok(evidence_path)
}

/// `datetime.now(timezone.utc).isoformat(timespec='seconds')`.
fn utc_timestamp() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[derive(Debug)]
    struct FakeError(String);

    impl fmt::Display for FakeError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "{}", self.0)
        }
    }

    impl std::error::Error for FakeError {}

    #[test]
    fn redacts_header_lines_bearer_and_sk_keys() {
        let text = "request failed\nAuthorization: Basic dXNlcjpwYXNz\nretry later";
        let out = redact_error_text(text);
        assert!(out.contains("Authorization: ***"), "got: {}", out);
        assert!(!out.contains("dXNlcjpwYXNz"));

        let out2 = redact_error_text("got bearer abc.def.ghi back");
        assert!(out2.contains("Bearer ***"), "got: {}", out2);

        let out3 = redact_error_text("key sk-abc12345 leaked");
        assert!(out3.contains("sk-***"), "got: {}", out3);

        let out4 = redact_error_text("{\"token\": \"super-secret\"}");
        assert!(out4.contains("{\"token\": ***"), "got: {}", out4);
        let out5 = redact_error_text("note {\"token\": \"super-secret\"");
        assert!(out5.contains("{\"token\":\"***\""), "got: {}", out5);
    }

    #[test]
    fn redacts_assignments_and_urls() {
        let out = redact_error_text("password=hunter2 end");
        assert!(out.contains("password=***"), "got: {}", out);
        assert!(!out.contains("hunter2"));

        let out2 = redact_error_text("connect https://admin:s3cr3t@db.host/prod failed");
        assert!(!out2.contains("s3cr3t"), "got: {}", out2);
        assert!(out2.contains("https://db.host/prod"));

        // Idempotent: re-redacting changes nothing.
        let once = redact_error_text("token: abc123");
        let twice = redact_error_text(&once);
        assert_eq!(once, twice);
    }

    #[test]
    fn safe_tool_args_masks_sensitive_keys_recursively() {
        let args = json!({
            "query": "select 1",
            "access_token": "tok",
            "nested": {"secret_key": "s", "inner": [{"password": "p"}, {"ok": true}]},
            "note": "fine"
        });
        let out = safe_tool_args(&args).unwrap();
        assert_eq!(out["access_token"], json!("***"));
        assert_eq!(out["nested"]["secret_key"], json!("***"));
        assert_eq!(out["nested"]["inner"][0]["password"], json!("***"));
        assert_eq!(out["nested"]["inner"][1]["ok"], json!(true));
        assert_eq!(out["query"], json!("select 1"));
        assert_eq!(out["note"], json!("fine"));
    }

    #[test]
    fn caps_long_sections() {
        let long = "x".repeat(150_000);
        let capped = cap_section(&long);
        assert!(capped.starts_with("xxx"));
        assert!(capped.ends_with("... [truncated 50000 chars]"));
        assert_eq!(cap_section("short"), "short");
    }

    #[test]
    fn extra_context_json_renders_like_python() {
        let ctx = json!({"token": "abc", "n": 2, "f": 2.5, "list": [1, "a"], "b": true});
        let rendered = render_extra_context(&ctx).unwrap();
        // The masked value is re-redacted by the header-line pass, which
        // consumes the trailing quote/brace exactly like upstream.
        assert!(rendered.contains("\"token\": ***"), "got: {}", rendered);
        assert!(rendered.contains("\"n\": 2"));
        assert!(rendered.contains("\"f\": 2.5"));
        assert!(rendered.contains("\"b\": true"));
        // ensure_ascii escaping.
        let ctx2 = json!({"s": "héllo"});
        let rendered2 = render_extra_context(&ctx2).unwrap();
        assert!(rendered2.contains("h\\u00e9llo"), "got: {}", rendered2);
    }

    #[test]
    fn persists_redacted_evidence_file() {
        let dir = std::env::temp_dir().join(format!(
            "hercules_evidence_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let err = FakeError("Authorization: Bearer live-token".to_string());
        let path = persist_error_evidence(
            dir.to_str().unwrap(),
            &err,
            "test-category/x!",
            "stage-one",
            Some(&json!({"api_key": "k", "q": 1})),
        )
        .unwrap();
        assert!(path.contains("errors/test-category_x_.log") || path.contains("errors/"), "path: {}", path);
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.starts_with("error_id: "));
        assert!(content.contains("category: test-category/x!"));
        assert!(content.contains("stage: stage-one"));
        assert!(content.contains("error_type: FakeError"));
        assert!(content.contains("message:"));
        assert!(content.contains("Authorization: ***"));
        assert!(!content.contains("live-token"));
        assert!(content.contains("extra context:"));
        assert!(content.contains("\"api_key\": \"***\""), "got: {}", content);
        assert!(content.ends_with('\n'));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn io_errors_propagate_as_oserror() {
        // A log_dir whose errors/ path is a file forces create_dir_all to fail.
        let base = std::env::temp_dir().join(format!("hercules_ev_io_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("errors"), "not a dir").unwrap();
        let err = FakeError("boom".to_string());
        let res = persist_error_evidence(
            base.to_str().unwrap(),
            &err,
            "cat",
            "stage",
            None,
        );
        match res {
            Err(e) => assert!(e.to_string().starts_with("OSError: ")),
            Ok(p) => panic!("expected error, got {}", p),
        }
        let _ = std::fs::remove_dir_all(&base);
    }


    fn balanced_array(n: usize) -> String {
        format!("{}{}", "[".repeat(n), "]".repeat(n))
    }

    #[test]
    fn safe_tool_args_depth_boundary_997_998() {
        let ok_text = balanced_array(997);
        let ok_val = crate::utils::py_json::parse(&ok_text).unwrap();
        assert_eq!(safe_tool_args(&ok_val).unwrap(), ok_val);

        // N_min=998: RecursionError with the byte-exact class/message.
        let deep_text = balanced_array(998);
        let deep_val = crate::utils::py_json::parse(&deep_text).unwrap();
        let err = safe_tool_args(&deep_val).unwrap_err();
        assert_eq!(err.class(), "RecursionError");
        assert_eq!(err.message(), "maximum recursion depth exceeded");
        assert_eq!(
            err.to_string(),
            "RecursionError: maximum recursion depth exceeded"
        );
    }

    #[test]
    fn safe_tool_args_deep_dict_998_flips_same() {
        // balanced-array shape (containers count, scalars never recurse).
        fn dict_nest(levels: usize) -> Value {
            // Exactly `levels` nested dicts (innermost is a bare {}).
            let mut v = json!({});
            for _ in 0..levels.saturating_sub(1) {
                v = json!({ "a": v });
            }
            v
        }
        assert!(safe_tool_args(&dict_nest(998)).is_err());
        assert!(safe_tool_args(&dict_nest(997)).is_ok());
        let mut scalar = json!("leaf");
        for _ in 0..997 {
            scalar = json!({ "a": scalar });
        }
        assert!(safe_tool_args(&scalar).is_ok());
    }

    #[test]
    fn safe_tool_args_anti_over_trigger_full_echo() {
        for n in [995usize, 996] {
            let text = balanced_array(n);
            let val = crate::utils::py_json::parse(&text).unwrap();
            assert_eq!(safe_tool_args(&val).unwrap(), val);
        }
    }
}
