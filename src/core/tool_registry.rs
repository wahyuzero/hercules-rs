#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/core/tools/tool_registry.py`.
//!
//! Contents: the global tool registry (name/description entries per agent)
//! plus the file-logging helper functions (`accessibility_logger`,
//! `accessibility_logger_json`, `api_logger`, `sec_logger`, `assertion_logger`,
//! `assertion_subject`).
//!
//! Documented adaptation: upstream entries carry the registered Python
//! callables (`toolType = Callable[..., Any]`); those functions live in the
//! playwright-bound tool layer, which is excluded from this port, so the
//! registry stores `name` + `description` and `register_tool` replaces
//! same-name entries idempotently exactly like the upstream `tool`
//! decorator.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use serde_json::{json, Value};

use crate::config::{py_join, py_str_value, ConfigDict};

/// Global registry: agent name -> list of `{name, description}` entries
/// (upstream `tool_registry: defaultdict(list)`; insertion-ordered).
fn tool_registry() -> &'static Mutex<ConfigDict> {
    static REGISTRY: OnceLock<Mutex<ConfigDict>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(ConfigDict::new()))
}

/// Register a tool entry for each agent in `agent_names`.
///
/// Re-registering an (agent, tool name) pair replaces the previous entry
/// instead of appending a duplicate (module purge + re-import idempotency).
/// Upstream decorator equivalent: `@tool(agent_names, description, name)`.
pub fn register_tool(agent_names: &[&str], description: &str, name: &str) {
    let mut registry = tool_registry().lock().unwrap_or_else(|p| p.into_inner());
    for agent_name in agent_names {
        let entries = registry
            .entry((*agent_name).to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        let list = match entries {
            Value::Array(list) => list,
            _ => continue,
        };
        let entry = {
            let mut e = serde_json::Map::new();
            e.insert("name".to_string(), json!(name));
            e.insert("description".to_string(), json!(description));
            Value::Object(e)
        };
        let mut replaced = false;
        for existing in list.iter_mut() {
            if existing.get("name").and_then(Value::as_str) == Some(name) {
                *existing = entry.clone();
                replaced = true;
                break;
            }
        }
        if !replaced {
            list.push(entry);
        }
    }
}

/// Snapshot of the registered entries for one agent (upstream
/// `tool_registry[agent_name]`).
pub fn tools_for_agent(agent_name: &str) -> Vec<(String, String)> {
    let registry = tool_registry().lock().unwrap_or_else(|p| p.into_inner());
    let mut out = Vec::new();
    if let Some(Value::Array(list)) = registry.get(agent_name) {
        for entry in list {
            let name = entry.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
            let description =
                entry.get("description").and_then(Value::as_str).unwrap_or_default().to_string();
            out.push((name, description));
        }
    }
    out
}

/// Proof path from the global singleton (reentrant-safe: never called while
/// the global config mutex is held by this thread).
fn proof_path() -> Result<String, crate::config::ConfigError> {
    crate::config::global_proof_path(None)
}

/// Converts Axe-core accessibility violations JSON to CSV.
///
/// Upstream writes with `csv.writer` defaults: fields containing comma,
/// quote, CR or LF are quoted with `""` doubling; rows end with `\r\n`.
pub fn accessibility_logger(identity: &str, violations_json: &Value) -> Result<(), crate::config::ConfigError> {
    let og_identity = identity.to_string();

    // Extract violations from the JSON.
    let violations: Vec<Value> = match violations_json {
        Value::Array(list) => list.clone(),
        Value::Object(obj) => obj
            .get("violations")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    };

    if violations.is_empty() {
        crate::log_info!("No violations found in the provided JSON.");
        return Ok(());
    }

    let csv_header = [
        "Violation ID",
        "Impact",
        "Description",
        "Help URL",
        "Affected Element",
        "Fix Recommendation",
    ];

    let proof = proof_path()?;
    let accessibility_logs_path = py_join(&proof, "accessibility_logs.csv");
    let mut out = String::new();
    out.push_str(&csv_row(&csv_header.iter().map(|s| s.to_string()).collect::<Vec<_>>()));
    for violation in &violations {
        let identity_page = og_identity.clone();
        let obj = match violation {
            Value::Object(o) => o,
            _ => {
                // violation["id"] on a non-dict raises TypeError upstream.
                return Err(crate::config::ConfigError::new(
                    "TypeError",
                    format!(
                        "string indices must be integers, not '{}'",
                        crate::config::py_type_name(violation)
                    ),
                ));
            }
        };
        let violation_id = required_key(obj, "id")?;
        let impact = obj.get("impact").map(py_str_value).unwrap_or_else(|| "N/A".to_string());
        let description = required_key(obj, "description")?;
        let help_url = required_key(obj, "helpUrl")?;
        let nodes = obj.get("nodes").and_then(Value::as_array).cloned().unwrap_or_default();

        for node in &nodes {
            let node_obj = match node {
                Value::Object(o) => o,
                _ => {
                    return Err(crate::config::ConfigError::new(
                        "TypeError",
                        "string indices must be integers",
                    ));
                }
            };
            let affected_element = required_key(node_obj, "html")?;
            let fix_recommendation = required_key(node_obj, "failureSummary")?;
            out.push_str(&csv_row(&vec![
                identity_page.clone(),
                violation_id.clone(),
                impact.clone(),
                description.clone(),
                help_url.clone(),
                affected_element,
                fix_recommendation,
            ]));
        }
    }
    std::fs::write(&accessibility_logs_path, out)
        .map_err(|e| crate::config::py_os_error_pub(&e, &accessibility_logs_path))?;

    crate::log_info!("Accessibility violations successfully saved to {}.", proof);
    Ok(())
}

fn required_key(obj: &serde_json::Map<String, Value>, key: &str) -> Result<String, crate::config::ConfigError> {
    obj.get(key)
        .map(py_str_value)
        .ok_or_else(|| crate::config::ConfigError::new("KeyError", format!("'{}'", key)))
}

/// One `csv.writer` row (default dialect: minimal quoting, `\r\n` terminator).
fn csv_row(fields: &[String]) -> String {
    let quoted: Vec<String> = fields.iter().map(|f| csv_field(f)).collect();
    format!("{}\r\n", quoted.join(","))
}

fn csv_field(field: &str) -> String {
    if field.contains(',') || field.contains('"') || field.contains('\r') || field.contains('\n') {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_string()
    }
}

/// Append `logging_string` to `proofs/json_accessibility_dom.json`.
///
/// Upstream cleans the identity (`/`, `:`, `#` removed, lowercased) but never
/// uses the cleaned value; the port keeps the same (unused) computation.
pub fn accessibility_logger_json(identity: &str, logging_string: &str) -> Result<(), crate::config::ConfigError> {
    let cleaned = identity.replace('/', "").replace(':', "").to_lowercase().replace('#', "");
    let _ = cleaned; // unused upstream too
    let proof = proof_path()?;
    let json_accessibility_dom_path = py_join(&proof, "json_accessibility_dom.json");
    append_line(&json_accessibility_dom_path, logging_string)
}

/// Append `logging_string` to `proofs/api_logs.log`.
pub fn api_logger(logging_string: &str) -> Result<(), crate::config::ConfigError> {
    let proof = proof_path()?;
    let api_logs_path = py_join(&proof, "api_logs.log");
    append_line(&api_logs_path, logging_string)
}

/// Append `logging_string` to `proofs/security_logs.log`.
pub fn sec_logger(logging_string: &str) -> Result<(), crate::config::ConfigError> {
    let proof = proof_path()?;
    let security_logs_path = py_join(&proof, "security_logs.log");
    append_line(&security_logs_path, logging_string)
}

/// Append `logging_string` to `proofs/assertion_logs.log`.
pub fn assertion_logger(logging_string: &str) -> Result<(), crate::config::ConfigError> {
    let proof = proof_path()?;
    let assertion_logs_path = py_join(&proof, "assertion_logs.log");
    append_line(&assertion_logs_path, logging_string)
}

fn append_line(path: &str, line: &str) -> Result<(), crate::config::ConfigError> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| crate::config::py_os_error_pub(&e, path))?;
    file.write_all(format!("{}\n", line).as_bytes())
        .map_err(|e| crate::config::py_os_error_pub(&e, path))
}

/// Return a short fingerprint (sha1[:12]) of the examined payload.
///
/// Upstream hashes with `errors="ignore"` on encode — Rust `String` holds
/// valid UTF-8, so plain bytes match.
pub fn assertion_subject(subject: &str) -> String {
    let digest = sha1(subject.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{:02x}", b)).collect();
    hex[..12].to_string()
}

// ---------------------------------------------------------------------------
// Minimal SHA-1 (FIPS 180-1) implementation with no external crate dependency.
// ---------------------------------------------------------------------------

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];

    // Padding: append 0x80, zeros, then 64-bit big-endian bit length.
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in msg.chunks_exact(64) {
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Read-only view of the whole registry (agent -> entries) for tests/reporting.
pub fn registry_snapshot() -> HashMap<String, Vec<(String, String)>> {
    let registry = tool_registry().lock().unwrap_or_else(|p| p.into_inner());
    let mut out = HashMap::new();
    for (agent, entries) in registry.iter() {
        let mut list = Vec::new();
        if let Value::Array(arr) = entries {
            for entry in arr {
                let name = entry.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
                let description =
                    entry.get("description").and_then(Value::as_str).unwrap_or_default().to_string();
                list.push((name, description));
            }
        }
        out.insert(agent.clone(), list);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sha1_known_hashes() {
        assert_eq!(hex_of(sha1(b"abc")), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(hex_of(sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(
            hex_of(sha1(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
    }

    fn hex_of(d: [u8; 20]) -> String {
        d.iter().map(|b| format!("{:02x}", b)).collect()
    }

    #[test]
    fn assertion_subject_truncates_to_12() {
        let s = assertion_subject("hello");
        assert_eq!(s.len(), 12);
        assert_eq!(s, &hex_of(sha1(b"hello"))[..12]);
    }

    #[test]
    fn register_tool_replaces_same_name() {
        register_tool(&["test_agent_x"], "first", "my_tool");
        register_tool(&["test_agent_x"], "second", "other_tool");
        register_tool(&["test_agent_x"], "replacement", "my_tool");
        let tools = tools_for_agent("test_agent_x");
        let mine: Vec<&(String, String)> =
            tools.iter().filter(|(n, _)| n == "my_tool").collect();
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0].1, "replacement");
        assert_eq!(tools.len(), 2);
    }

    #[test]
    fn accessibility_logger_skips_empty_and_writes_csv() {
        // Empty violations -> info log, no file.
        accessibility_logger("page1", &json!({})).unwrap();

        let violations = json!([
            {"id": "v1", "impact": "serious", "description": "desc, with comma", "helpUrl": "http://x",
             "nodes": [{"html": "<div>", "failureSummary": "fix \"this\""}]}
        ]);
        accessibility_logger("page1", &violations).unwrap();
        let proof = proof_path().unwrap();
        let csv = std::fs::read_to_string(py_join(&proof, "accessibility_logs.csv")).unwrap();
        assert!(csv.starts_with("Violation ID,Impact,Description,Help URL,Affected Element,Fix Recommendation\r\n"));
        assert!(csv.contains("\"desc, with comma\""));
        assert!(csv.contains("\"fix \"\"this\"\"\""));
        assert!(csv.ends_with("\r\n"));
    }

    #[test]
    fn accessibility_logger_missing_required_key_is_key_error() {
        let violations = json!([{"id": "v1"}]);
        let err = accessibility_logger("page", &violations).unwrap_err();
        assert_eq!(err.class(), "KeyError");
    }

    #[test]
    fn append_loggers() {
        api_logger("api line 1").unwrap();
        api_logger("api line 2").unwrap();
        sec_logger("sec line").unwrap();
        assertion_logger("{\"verdict\": \"PASSED\"}").unwrap();
        accessibility_logger_json("Page/1:2#x", "{\"dom\": 1}").unwrap();
        let proof = proof_path().unwrap();
        // Proof dirs are timestamped per second; reruns within the same
        // second append to the same file, so assert on containment.
        let api = std::fs::read_to_string(py_join(&proof, "api_logs.log")).unwrap();
        assert!(api.contains("api line 1\napi line 2\n"));
        let assertion = std::fs::read_to_string(py_join(&proof, "assertion_logs.log")).unwrap();
        assert!(assertion.contains("PASSED"));
    }
}
