//! JSON formatting helpers matching `json.dumps` conventions for CLI subcommands.
//!
//! * [`dump_indent`] — `json.dumps(v, indent=2, ensure_ascii=<bool>, sort_keys=<bool>)`
//!   supporting ASCII-safe escaping and optional key sorting;
//! * [`dump_default`] — `json.dumps(v)` defaults (separators `", "` / `": "`,
//!   `ensure_ascii=True`).

fn escape_str(s: &str, ensure_ascii: bool, out: &mut String) {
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
                // CPython escapes non-ASCII with surrogate pairs for astral chars.
                let cp = c as u32;
                if cp > 0xffff {
                    let v = cp - 0x1_0000;
                    let hi = 0xd800 + (v >> 10);
                    let lo = 0xdc00 + (v & 0x3ff);
                    out.push_str(&format!("\\u{hi:04x}\\u{lo:04x}"));
                } else {
                    out.push_str(&format!("\\u{cp:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn dump_number(n: &serde_json::Number, out: &mut String) {
    out.push_str(&n.to_string());
}

fn dump_value(v: &serde_json::Value, ensure_ascii: bool, sort_keys: bool, indent: Option<usize>, depth: usize, out: &mut String) {
    match v {
        serde_json::Value::Null => out.push_str("null"),
        serde_json::Value::Bool(true) => out.push_str("true"),
        serde_json::Value::Bool(false) => out.push_str("false"),
        serde_json::Value::Number(n) => dump_number(n, out),
        serde_json::Value::String(s) => escape_str(s, ensure_ascii, out),
        serde_json::Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                    if indent.is_none() {
                        out.push(' ');
                    }
                }
                if let Some(width) = indent {
                    out.push('\n');
                    out.push_str(&" ".repeat(width * (depth + 1)));
                }
                dump_value(item, ensure_ascii, sort_keys, indent, depth + 1, out);
            }
            if let Some(width) = indent {
                out.push('\n');
                out.push_str(&" ".repeat(width * depth));
            }
            out.push(']');
        }
        serde_json::Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            let mut entries: Vec<(&String, &serde_json::Value)> = map.iter().collect();
            if sort_keys {
                entries.sort_by(|a, b| a.0.cmp(b.0));
            }
            for (idx, (key, value)) in entries.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                    if indent.is_none() {
                        out.push(' ');
                    }
                }
                if let Some(width) = indent {
                    out.push('\n');
                    out.push_str(&" ".repeat(width * (depth + 1)));
                }
                escape_str(key, ensure_ascii, out);
                out.push_str(": ");
                dump_value(value, ensure_ascii, sort_keys, indent, depth + 1, out);
            }
            if let Some(width) = indent {
                out.push('\n');
                out.push_str(&" ".repeat(width * depth));
            }
            out.push('}');
        }
    }
}

/// `json.dumps(v, indent=2, ensure_ascii, sort_keys)` (+ caller adds "\n").
pub fn dump_indent(v: &serde_json::Value, ensure_ascii: bool, sort_keys: bool) -> String {
    let mut out = String::new();
    dump_value(v, ensure_ascii, sort_keys, Some(2), 0, &mut out);
    out
}

/// `json.dumps(v)` — default separators (", " / ": "), ensure_ascii=True.
pub fn dump_default(v: &serde_json::Value) -> String {
    let mut out = String::new();
    dump_value(v, true, false, None, 0, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn indent2_sorted_ascii_matches_python_shape() {
        let v = json!({"b": 1, "a": {"k": [1, 2]}, "c": "é\nx"});
        assert_eq!(
            dump_indent(&v, true, true),
            "{\n  \"a\": {\n    \"k\": [\n      1,\n      2\n    ]\n  },\n  \"b\": 1,\n  \"c\": \"\\u00e9\\nx\"\n}"
        );
    }

    #[test]
    fn default_dump_uses_python_separators_and_ascii() {
        let v = json!({"os": "osx", "n": true, "arr": [1, 2]});
        assert_eq!(dump_default(&v), "{\"os\": \"osx\", \"n\": true, \"arr\": [1, 2]}");
    }

    #[test]
    fn unicode_escaping_matches_python() {
        assert_eq!(dump_default(&json!("ü")), "\"\\u00fc\"");
        assert_eq!(dump_default(&json!("☃")), "\"\\u2603\"");
        assert_eq!(dump_default(&json!("𝄞")), "\"\\ud834\\udd1e\"");
        assert_eq!(dump_indent(&json!("ü"), false, false), "\"ü\"");
    }
}
