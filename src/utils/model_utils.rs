#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/utils/model_utils.py`.
//!
//! Normalizes LLM token-limit parameters per model family. The upstream
//! config dict is a Python `Dict[str, Any]`; here it is
//! `serde_json::Map<String, Value>` (crate enables `preserve_order`, so key
//! insertion order matches Python dict order, which `json.dumps` and the
//! upstream logging rely on).
//!
//! Documented adaptations:
//! - `llm_config=None` is represented as `None`; a non-object config is not
//!   representable in this signature (upstream `dict(config or {})` would
//!   raise `TypeError` for non-mappings).
//! - `logger.warning/info` calls map to the crate log macros (stderr).
//! - Python `True == 1` equality for the `temperature` default check is
//!   preserved (`Value::Bool(true)` counts as the default temperature).

use serde_json::{Map, Value};

use crate::utils::py_json;

/// Upstream `_is_gpt5_model`: `re.match(r"^gpt-5", model_name)` — anchored at
/// the start of the string, not a full match.
fn is_gpt5_model(model_name: &str) -> bool {
    model_name.starts_with("gpt-5")
}

fn is_default_temperature(value: &Value) -> bool {
    // Python: `params["temperature"] not in (None, 1, 1.0)`. The None case is
    // unreachable here because null values were already filtered out, leaving
    // the `1`/`1.0` comparison. `True == 1` in Python, hence the Bool branch.
    match value {
        Value::Number(n) => n.as_f64() == Some(1.0),
        Value::Bool(true) => true,
        _ => false,
    }
}

/// `adapt_llm_params_for_model(model_name, llm_config)` — returns the
/// normalized parameter dict (Python dict semantics: insertion order kept,
/// `model` key set last).
pub fn adapt_llm_params_for_model(
    model_name: &str,
    llm_config: Option<&Map<String, Value>>,
) -> Map<String, Value> {
    // params = dict(llm_config or {})
    let mut params: Map<String, Value> = match llm_config {
        Some(cfg) => cfg.clone(),
        None => Map::new(),
    };
    // params.pop("cache_seed", None)
    params.remove("cache_seed");
    // Drop None values, preserving dict order.
    let keys: Vec<String> = params.keys().cloned().collect();
    for key in keys {
        if params.get(&key) == Some(&Value::Null) {
            params.remove(&key);
        }
    }

    if is_gpt5_model(model_name) {
        // GPT-5 and newer models use max_completion_tokens
        if params.contains_key("max_tokens") && !params.contains_key("max_completion_tokens") {
            let value = params.remove("max_tokens").unwrap_or(Value::Null);
            params.insert("max_completion_tokens".to_string(), value);
            crate::log_warn!(
                "Deprecated param 'max_tokens' supplied for {}; auto-translating to 'max_completion_tokens'.",
                model_name
            );
        }
        // Remove/ignore temperature for GPT-5 (only default is supported by API)
        if params.contains_key("temperature") {
            if let Some(temp) = params.get("temperature") {
                if !is_default_temperature(temp) {
                    crate::log_warn!(
                        "Model {} ignores non-default temperature={}; removing to use API default (1).",
                        model_name,
                        crate::utils::model_utils::python_display(temp)
                    );
                }
            }
            params.remove("temperature");
        }
        // Set default if neither is present
        if !params.contains_key("max_completion_tokens") {
            params.insert("max_completion_tokens".to_string(), Value::from(4096));
        }
    } else if model_name.starts_with("claude") || model_name.starts_with("anthropic") {
        if params.contains_key("max_tokens_to_sample") {
            let legacy_value = params.remove("max_tokens_to_sample").unwrap_or(Value::Null);
            if params.contains_key("max_tokens") {
                crate::log_warn!(
                    "Ignoring deprecated param 'max_tokens_to_sample' for {} because 'max_tokens' is also set.",
                    model_name
                );
            } else {
                params.insert("max_tokens".to_string(), legacy_value);
                crate::log_warn!(
                    "Deprecated param 'max_tokens_to_sample' supplied for {}; translating to 'max_tokens'.",
                    model_name
                );
            }
        }
        if params.contains_key("max_completion_tokens") && !params.contains_key("max_tokens") {
            let value = params.remove("max_completion_tokens").unwrap_or(Value::Null);
            params.insert("max_tokens".to_string(), value);
            crate::log_info!(
                "Converting 'max_completion_tokens' to 'max_tokens' for {} model.",
                model_name
            );
        }
        if !params.contains_key("max_tokens") {
            params.insert("max_tokens".to_string(), Value::from(4096));
        }
    } else {
        // Other models use max_tokens.
        // If max_completion_tokens is present, convert it back to max_tokens
        if params.contains_key("max_completion_tokens") && !params.contains_key("max_tokens") {
            let value = params.remove("max_completion_tokens").unwrap_or(Value::Null);
            params.insert("max_tokens".to_string(), value);
            crate::log_info!(
                "Converting 'max_completion_tokens' to 'max_tokens' for {} model.",
                model_name
            );
        }
        // Set default if neither is present
        if !params.contains_key("max_tokens") {
            params.insert("max_tokens".to_string(), Value::from(4096));
        }
    }

    // Strip OpenAI o-series only params for non o-series models
    let o_series_only_params = ["reasoning_effort", "reasoning_summary"];
    // is_o_series = bool(re.match(r"^o[0-9]", model_name or ""))
    let is_o_series = model_name.chars().next() == Some('o')
        && model_name.chars().nth(1).map(|c| c.is_ascii_digit()) == Some(true);
    if !is_o_series {
        for p in o_series_only_params {
            if params.contains_key(p) {
                crate::log_info!(
                    "Removing o-series param '{}' for non-o-series model {}.",
                    p,
                    model_name
                );
                params.remove(p);
            }
        }
    }

    params.insert("model".to_string(), Value::from(model_name));
    params
}

/// Python `str()` rendering of a JSON value used in log messages
/// (`temperature=%s`) and f-string interpolation: strings stay raw,
/// everything else uses the Python `repr` shape via [`python_repr`].
pub fn python_display(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => python_repr(other),
    }
}

/// Python `repr()` of a JSON value (dict/list/scalars), as `str(dict)` /
/// f-string interpolation produce it upstream: `{'a': 1, 'b': 'x'}`,
/// `['a', 2]`, `True`, `None`, `2.5`. Shared with other utils modules.
pub fn python_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => python_repr_number(n),
        Value::String(s) => python_repr_str(s),
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(python_repr).collect();
            format!("[{}]", inner.join(", "))
        }
        Value::Object(map) => {
            let inner: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{}: {}", python_repr_str(k), python_repr(v)))
                .collect();
            format!("{{{}}}", inner.join(", "))
        }
    }
}

pub(crate) fn python_repr_number(n: &serde_json::Number) -> String {
    crate::utils::py_json::py_repr_number(n)
}

fn is_printable_char(c: char) -> bool {
    let cp = c as u32;
    match cp {
        // Cc — control characters (C0 + DEL + C1).
        0x00..=0x1F | 0x7F..=0x9F => false,
        // Zs — space separators except ASCII space.
        0xA0 | 0x1680 | 0x2000..=0x200A | 0x202F | 0x205F | 0x3000 => false,
        // Zl / Zp — line/paragraph separators.
        0x2028 | 0x2029 => false,
        // Cf — format characters.
        0xAD
        | 0x600..=0x605
        | 0x61C
        | 0x6DD
        | 0x70F
        | 0x890..=0x891
        | 0x8E2
        | 0x180E
        | 0x200B..=0x200F
        | 0x202A..=0x202E
        | 0x2060..=0x2064
        | 0x2066..=0x206F
        | 0xFEFF
        | 0xFFF9..=0xFFFB
        | 0x110BD
        | 0x110CD
        | 0x13430..=0x1343F
        | 0x1BCA0..=0x1BCA3
        | 0x1D173..=0x1D17A
        | 0xE0001
        | 0xE0020..=0xE007F => false,
        // Co — private use.
        0xE000..=0xF8FF | 0xF0000..=0xFFFFD | 0x100000..=0x10FFFD => false,
        _ => true,
    }
}

/// Format a string with Python `repr()` quoting and standard escape sequences.
pub fn python_repr_str(s: &str) -> String {
    let has_single = s.contains('\'');
    let has_double = s.contains('"');
    let quote = if has_single && !has_double { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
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
            if let Some(cp) = py_json::is_marker_at(&chars, i) {
                out.push_str(&format!("\\u{:04x}", cp));
                i += 6;
                continue;
            }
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
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            // Non-printable non-ASCII: \xNN below 0x100, \uXXXX below
            // 0x10000, \UXXXXXXXX otherwise (lowercase hex, CPython shapes).
            c if !is_printable_char(c) => {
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn obj(pairs: &[(&str, Value)]) -> Map<String, Value> {
        let mut m = Map::new();
        for (k, v) in pairs {
            m.insert((*k).to_string(), v.clone());
        }
        m
    }

    // selection, the named escapes, and isprintable-based \xNN/\uXXXX escapes.
    #[test]
    fn python_repr_str_quote_and_escapes() {
        assert_eq!(python_repr_str("garbage"), "'garbage'");
        assert_eq!(python_repr_str("it's"), "\"it's\"");
        assert_eq!(python_repr_str("a\nb"), "'a\\nb'");
        assert_eq!(python_repr_str("a\\b"), "'a\\\\b'");
        assert_eq!(python_repr_str("\tstep\n"), "'\\tstep\\n'");
        assert_eq!(python_repr_str("it\"s"), "'it\"s'");
        assert_eq!(python_repr_str("both' and \""), "'both\\' and \"'");
        // Non-printable non-ASCII: \xNN / \uXXXX, lowercase hex.
        assert_eq!(python_repr_str("a\u{85}b"), "'a\\x85b'"); // NEL (Cc)
        assert_eq!(python_repr_str("a\u{a0}b"), "'a\\xa0b'"); // NBSP (Zs)
        assert_eq!(python_repr_str("a\u{2028}b"), "'a\\u2028b'"); // LS (Zl)
        assert_eq!(python_repr_str("a\u{2029}b"), "'a\\u2029b'"); // PS (Zp)
        assert_eq!(python_repr_str("a\u{200b}b"), "'a\\u200bb'"); // ZWSP (Cf)
        assert_eq!(python_repr_str("a\u{ad}b"), "'a\\xadb'"); // soft hyphen (Cf)
        assert_eq!(python_repr_str("a\u{1}b"), "'a\\x01b'");
        assert_eq!(python_repr_str("a\u{7f}b"), "'a\\x7fb'");
        assert_eq!(python_repr_str("a\u{80}b"), "'a\\x80b'"); // C1 control
        assert_eq!(python_repr_str("a\u{e000}b"), "'a\\ue000b'"); // private use
        // Printable non-ASCII stays raw.
        assert_eq!(python_repr_str("écaf"), "'écaf'");
        assert_eq!(python_repr_str("a😀b"), "'a😀b'");
        assert_eq!(python_repr_str("a b"), "'a b'"); // ASCII space printable
    }

    #[test]
    fn gpt5_converts_max_tokens_and_drops_temperature() {
        let cfg = obj(&[
            ("max_tokens", json!(100)),
            ("temperature", json!(0.7)),
            ("cache_seed", json!(42)),
        ]);
        let out = adapt_llm_params_for_model("gpt-5-2025-08-07", Some(&cfg));
        assert!(!out.contains_key("max_tokens"));
        assert!(!out.contains_key("temperature"));
        assert!(!out.contains_key("cache_seed"));
        assert_eq!(out.get("max_completion_tokens"), Some(&json!(100)));
        assert_eq!(out.get("model"), Some(&json!("gpt-5-2025-08-07")));
        // Key order: max_completion_tokens replaced max_tokens in place, model appended.
        let keys: Vec<&String> = out.keys().collect();
        assert_eq!(keys, vec!["max_completion_tokens", "model"]);
    }

    #[test]
    fn gpt5_sets_default_completion_tokens_and_keeps_default_temperature() {
        let cfg = obj(&[("temperature", json!(1.0))]);
        let out = adapt_llm_params_for_model("gpt-5-mini", Some(&cfg));
        assert!(!out.contains_key("temperature"));
        assert_eq!(out.get("max_completion_tokens"), Some(&json!(4096)));

        let out2 = adapt_llm_params_for_model("gpt-5", None);
        assert_eq!(out2.get("max_completion_tokens"), Some(&json!(4096)));
    }

    #[test]
    fn claude_translates_legacy_sample_param() {
        let cfg = obj(&[("max_tokens_to_sample", json!(2048))]);
        let out = adapt_llm_params_for_model("claude-3-5-sonnet", Some(&cfg));
        assert!(!out.contains_key("max_tokens_to_sample"));
        assert_eq!(out.get("max_tokens"), Some(&json!(2048)));

        // max_completion_tokens is converted back to max_tokens for Claude.
        let cfg2 = obj(&[("max_completion_tokens", json!(8192))]);
        let out2 = adapt_llm_params_for_model("anthropic/claude-3", Some(&cfg2));
        assert!(!out2.contains_key("max_completion_tokens"));
        assert_eq!(out2.get("max_tokens"), Some(&json!(8192)));
    }

    #[test]
    fn other_models_use_max_tokens_and_strip_o_series_params() {
        let cfg = obj(&[
            ("max_completion_tokens", json!(1024)),
            ("reasoning_effort", json!("high")),
        ]);
        let out = adapt_llm_params_for_model("gpt-4o", Some(&cfg));
        assert_eq!(out.get("max_tokens"), Some(&json!(1024)));
        assert!(!out.contains_key("max_completion_tokens"));
        assert!(!out.contains_key("reasoning_effort"));

        // o-series models keep their params.
        let out2 = adapt_llm_params_for_model("o3-mini", Some(&cfg));
        assert_eq!(out2.get("reasoning_effort"), Some(&json!("high")));
        // And max_tokens default kicks in (max_completion_tokens converted).
        assert_eq!(out2.get("max_tokens"), Some(&json!(1024)));
    }

    #[test]
    fn null_values_are_dropped_like_python() {
        let cfg = obj(&[("max_tokens", Value::Null), ("api_key", json!("k"))]);
        let out = adapt_llm_params_for_model("gpt-4o", Some(&cfg));
        // None max_tokens was dropped by the is-None filter, so the default applies.
        assert_eq!(out.get("max_tokens"), Some(&json!(4096)));
        assert_eq!(out.get("api_key"), Some(&json!("k")));
    }

    #[test]
    fn python_repr_str_lone_surrogate_markers() {
        let marker = crate::utils::py_json::surrogateescape_decode(b"\xff");
        assert_eq!(python_repr_str(&marker), "'\\udcff'");
        let mixed = crate::utils::py_json::surrogateescape_decode(b"get\xff");
        assert_eq!(python_repr_str(&mixed), "'get\\udcff'");
        let lit = crate::utils::py_json::surrogateescape_decode(b"1\xff");
        assert_eq!(python_repr_str(&lit), "'1\\udcff'");
        let two = crate::utils::py_json::surrogateescape_decode(b"\xff\xfe");
        assert_eq!(python_repr_str(&two), "'\\udcff\\udcfe'");
        assert_eq!(python_repr_str("\u{0}\u{0}"), "'\\x00'");
        // Quote selection is unchanged: a surrogate string with an apostrophe
        // flips to double quotes like any other text.
        let q = crate::utils::py_json::surrogateescape_decode(b"it'\xffs");
        assert_eq!(python_repr_str(&q), "\"it'\\udcffs\"");
    }
}
