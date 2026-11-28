#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/core/invariants.py`.
//!
//! Observer invariants: global red/green evidence judged from proof artifacts
//! (`network_logs.json` / `console_logs.json` JSONL files under the proof
//! folder). Read positions are persisted per test id across polls; a
//! half-written trailing line stays pending until complete.
//!
//! Design rule preserved: "rather miss a red than raise a false red" —
//! unjudgeable entries are skipped or downgraded to NOTICE, never escalated.

use std::collections::BTreeMap;
use std::sync::Mutex;

use serde_json::{json, Value};

use crate::config::{py_join, py_str_value, py_truthy, ConfigDict};
use crate::core::tool_registry::{assertion_logger, assertion_subject};
use crate::utils::model_utils::python_repr;
use crate::utils::py_json;

pub const SEVERITY_BINDING: &str = "binding";
pub const SEVERITY_NOTICE: &str = "notice";

/// Console text markers of an uncaught frontend exception (matched
/// case-insensitively).
const UNCAUGHT_EXCEPTION_MARKERS: [&str; 3] = ["uncaught", "typeerror", "cannot read"];

const EXPECTED_BY_KIND: [(&str, &str); 4] = [
    ("http_5xx", "no HTTP 5xx responses"),
    ("http_4xx", "no HTTP 4xx responses"),
    ("uncaught_exception", "no uncaught frontend exceptions"),
    ("console_error", "no console errors"),
];

/// Per-test-id read positions (byte offsets); key `<test_id>:<filename>`.
static OFFSETS: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());
/// Per-test-id file identities (inode, mtime ns) seen at the last poll.
static FILE_IDENTITIES: Mutex<BTreeMap<String, (u64, i64)>> = Mutex::new(BTreeMap::new());

fn state_key(test_id: &str, filename: &str) -> String {
    format!("{}:{}", test_id, filename)
}

/// Forget stored read positions (used between runs and by tests).
pub fn reset_invariant_offsets(test_id: Option<&str>) {
    match test_id {
        None => {
            OFFSETS.lock().unwrap_or_else(|p| p.into_inner()).clear();
            FILE_IDENTITIES.lock().unwrap_or_else(|p| p.into_inner()).clear();
        }
        Some(id) => {
            let prefix = format!("{}:", id);
            OFFSETS.lock().unwrap_or_else(|p| p.into_inner()).retain(|k, _| !k.starts_with(&prefix));
            FILE_IDENTITIES
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .retain(|k, _| !k.starts_with(&prefix));
        }
    }
}

/// Convert a truthy JSON field using Python `str(...)` formatting.
fn py_str_field(v: Option<&Value>) -> String {
    match v {
        Some(v) if py_truthy(v) => match v {
            Value::String(s) => s.clone(),
            Value::Bool(true) => "True".to_string(),
            Value::Bool(false) => "False".to_string(),
            other => python_repr(other),
        },
        _ => String::new(),
    }
}

/// Classify one network_logs.json entry (response lines carry a status).
pub fn classify_network_entry(entry: &ConfigDict) -> Option<ConfigDict> {
    let entry_type = py_str_field(entry.get("type")).to_lowercase();
    if entry_type != "response" {
        return None;
    }
    // Upstream requires `isinstance(status, int)` (bools excluded): float
    // values and the NaN/Infinity markers are not ints → not judgeable.
    // its digits in the detail and compares against 500 exactly.
    let status_n = match entry.get("status") {
        Some(Value::Number(n)) if py_json::int_digits(n).is_some() => n,
        _ => return None,
    };
    let status = py_json::int_digits(status_n).unwrap_or("0");
    let url = py_str_field(entry.get("url"));
    let is_5xx = py_json::int_ge(status_n, 500).unwrap_or(!status.starts_with('-'));
    if is_5xx {
        return Some(finding(
            SEVERITY_BINDING,
            "http_5xx",
            &format!("HTTP {} response from {}", status, url),
            Some(("status", Value::Number(status_n.clone()))),
            Some(("url", json!(url))),
            None,
        ));
    }
    if py_json::int_in_range(status_n, 400, 500).unwrap_or(false) {
        // 4xx is usually an intentional part of a scenario — recorded, never
        // binding.
        return Some(finding(
            SEVERITY_NOTICE,
            "http_4xx",
            &format!("HTTP {} response from {}", status, url),
            Some(("status", Value::Number(status_n.clone()))),
            Some(("url", json!(url))),
            None,
        ));
    }
    None
}

/// Classify one console_logs.json entry (level 'error' lines only).
pub fn classify_console_entry(entry: &ConfigDict) -> Option<ConfigDict> {
    let level = py_str_field(entry.get("level")).to_lowercase();
    if level != "error" {
        return None;
    }
    let text = py_str_field(entry.get("text"));
    let lowered = text.to_lowercase();
    let marker_positions: Vec<usize> = UNCAUGHT_EXCEPTION_MARKERS
        .iter()
        .filter_map(|marker| lowered.find(marker))
        .collect();
    if !marker_positions.is_empty() {
        // Markers are matched against the FULL text; only the stored detail
        // is truncated (~200 chars around the first marker).
        //
        // `find` yields a BYTE offset into `lowered`; upstream Python
        // `str.find` yields a CHAR index there and then reuses that number to
        // slice the ORIGINAL text (`text[start : start + 200]`). Convert to a
        // char offset by counting the chars of `lowered` — not of `text`,
        // because `str.lower()` can change the char length (İ U+0130 ->
        // 'i̇' 2 code points; Rust `to_lowercase()` applies the same special
        // casing) and the index must mean the same thing it did for Python.
        let first_marker = marker_positions.iter().copied().min().unwrap_or(0);
        let char_pos = lowered[..first_marker].chars().count();
        let start = char_pos.saturating_sub(50);
        let snippet = text
            .chars()
            .skip(start)
            .take(200)
            .collect::<String>();
        return Some(finding(
            SEVERITY_BINDING,
            "uncaught_exception",
            &snippet,
            None,
            None,
            Some(("text", json!(snippet))),
        ));
    }
    let snippet: String = text.chars().take(200).collect();
    Some(finding(
        SEVERITY_NOTICE,
        "console_error",
        &snippet,
        None,
        None,
        Some(("text", json!(snippet))),
    ))
}

/// Build a finding dict in upstream key order.
fn finding(
    severity: &str,
    kind: &str,
    detail: &str,
    extra1: Option<(&str, Value)>,
    extra2: Option<(&str, Value)>,
    extra3: Option<(&str, Value)>,
) -> ConfigDict {
    let mut f = ConfigDict::new();
    f.insert("severity".to_string(), json!(severity));
    f.insert("kind".to_string(), json!(kind));
    f.insert("detail".to_string(), json!(detail));
    for extra in [extra1, extra2, extra3].into_iter().flatten() {
        f.insert(extra.0.to_string(), extra.1);
    }
    f
}

/// Read complete JSONL lines appended since the last poll.
///
/// Returns `(entry, byte_offset_of_line_start)` pairs. A half-written
/// trailing line is left for the next poll; a recreated/truncated file is
/// re-read from the start; corrupt lines are skipped.
fn read_new_lines(path: &str, key: &str) -> Vec<(ConfigDict, u64)> {
    let stat = match std::fs::metadata(path) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    use std::os::unix::fs::MetadataExt;
    let size = stat.size();
    let identity = (stat.ino(), stat.mtime_nsec());
    let mut offsets = OFFSETS.lock().unwrap_or_else(|p| p.into_inner());
    let mut identities = FILE_IDENTITIES.lock().unwrap_or_else(|p| p.into_inner());
    let mut offset = offsets.get(key).copied().unwrap_or(0);
    if let Some(last_identity) = identities.get(key) {
        if stat.ino() != last_identity.0 {
            // The file was recreated (new inode): read from the start.
            offset = 0;
        } else if size < offset {
            // Same file truncated in place: start over.
            offset = 0;
        } else if size == offset as u64 && stat.mtime_nsec() != last_identity.1 {
            // Rewritten to exactly the stored length: same-size recreation.
            offset = 0;
        }
    }
    identities.insert(key.to_string(), identity);
    offsets.insert(key.to_string(), offset);
    if size == offset {
        return Vec::new();
    }
    let data = match std::fs::read(path) {
        Ok(d) => d,
        Err(e) => {
            crate::log_debug!("[INVARIANTS] unable to read {}: {}", path, e);
            return Vec::new();
        }
    };
    if (offset as usize) > data.len() {
        // File shrank between stat and read; treat as truncated -> next poll
        // re-reads from the start via the identity check.
        return Vec::new();
    }
    let data = &data[offset as usize..];
    let end = match data.iter().rposition(|&b| b == b'\n') {
        Some(i) => i,
        None => return Vec::new(), // only an incomplete trailing line so far
    };
    offsets.insert(key.to_string(), offset + end as u64 + 1);

    let mut entries = Vec::new();
    let mut line_start = offset;
    let mut cursor = 0usize;
    let slice = &data[..end + 1];
    while cursor < slice.len() {
        let start = line_start;
        // Python bytes.splitlines(keepends=True): \n, \r\n and lone \r are
        // separators; keep the byte length accounting exact.
        let mut sep_len = 0usize;
        let mut j = cursor;
        while j < slice.len() {
            if slice[j] == b'\n' {
                sep_len = j - cursor + 1;
                break;
            }
            if slice[j] == b'\r' {
                if j + 1 < slice.len() && slice[j + 1] == b'\n' {
                    sep_len = j - cursor + 2;
                } else {
                    sep_len = j - cursor + 1;
                }
                break;
            }
            j += 1;
        }
        if sep_len == 0 {
            // No trailing separator (cannot happen after rfind, but stay safe).
            let text = String::from_utf8_lossy(&slice[cursor..]).trim().to_string();
            if !text.is_empty() {
                if let Some(entry) = parse_entry(&text) {
                    entries.push((entry, start));
                }
            }
            break;
        }
        let raw = &slice[cursor..cursor + sep_len];
        let text = String::from_utf8_lossy(raw).trim().to_string();
        cursor += sep_len;
        line_start += sep_len as u64;
        if text.is_empty() {
            continue;
        }
        if let Some(entry) = parse_entry(&text) {
            entries.push((entry, start));
        }
    }
    entries
}

fn parse_entry(text: &str) -> Option<ConfigDict> {
    match crate::utils::py_json::parse(text) {
        Ok(Value::Object(map)) => Some(map),
        _ => None, // corrupt lines are skipped — evidence is judged, never trusted
    }
}

/// Return new invariant findings since the last poll for `test_id`.
///
/// Shape: `{"binding": [...], "notice": [...]}` with `kind`, `detail`,
/// `source` and `offset` on each finding.
pub fn poll_invariants(test_id: &str, proof_path_override: Option<&str>) -> ConfigDict {
    let mut findings = ConfigDict::new();
    findings.insert(SEVERITY_BINDING.to_string(), Value::Array(Vec::new()));
    findings.insert(SEVERITY_NOTICE.to_string(), Value::Array(Vec::new()));
    if test_id.is_empty() {
        return findings;
    }
    let base = match proof_path_override {
        Some(p) => p.to_string(),
        None => match crate::config::global_proof_path(Some(test_id)) {
            Ok(p) => p,
            Err(_) => return findings,
        },
    };
    let sources: [(&str, fn(&ConfigDict) -> Option<ConfigDict>); 2] = [
        ("network_logs.json", classify_network_entry),
        ("console_logs.json", classify_console_entry),
    ];
    for (filename, classifier) in sources {
        for (entry, offset) in read_new_lines(&py_join(&base, filename), &state_key(test_id, filename))
        {
            let mut finding = match classifier(&entry) {
                Some(f) => f,
                None => continue,
            };
            let severity = finding.remove("severity").and_then(|v| v.as_str().map(str::to_string));
            finding.insert("source".to_string(), json!(filename));
            finding.insert("offset".to_string(), json!(offset));
            if let Some(sev) = severity {
                if let Some(Value::Array(list)) = findings.get_mut(&sev) {
                    list.push(Value::Object(finding));
                }
            }
        }
    }
    findings
}

pub fn record_invariant_findings(test_id: &str, findings: &ConfigDict) {
    for (severity, verdict) in [(SEVERITY_BINDING, "FAILED"), (SEVERITY_NOTICE, "notice")] {
        let empty = Vec::new();
        let list = findings
            .get(severity)
            .and_then(Value::as_array)
            .unwrap_or(&empty);
        for finding in list {
            if let Some(obj) = finding.as_object() {
                record_invariant_finding(test_id, obj, verdict);
            }
        }
    }
}

fn record_invariant_finding(test_id: &str, finding: &ConfigDict, verdict: &str) {
    let detail = finding.get("detail").cloned().unwrap_or(Value::Null);
    let source = finding
        .get("source")
        .map(py_str_value)
        .filter(|s| py_truthy(&json!(s)))
        .unwrap_or_else(|| "proof artifact".to_string());
    let url = finding.get("url").map(py_str_value).filter(|s| py_truthy(&json!(s)));
    let kind = finding.get("kind").map(py_str_value).filter(|s| py_truthy(&json!(s)));
    let offset = finding.get("offset").cloned().unwrap_or(json!("?"));
    let expected = EXPECTED_BY_KIND
        .iter()
        .find(|(k, _)| Some(*k) == kind.as_deref())
        .map(|(_, e)| e.to_string())
        .unwrap_or_else(|| "no invariant violations".to_string());

    let entry = json!({
        "source": "invariant",
        "test_id": test_id,
        "subject": assertion_subject(&py_str_value(&detail)),
        "path": py_str_value(&url.clone().map(Value::String).unwrap_or_else(|| json!(source.clone()))),
        "operator": py_str_value(&kind.clone().map(Value::String).unwrap_or_else(|| json!("invariant"))),
        "expected": expected,
        "actual": detail.clone(),
        "verdict": verdict,
        "reason": format!("{} @ byte offset {}", source, py_str_value(&offset)),
    });
    // Compact separators like json.dumps(entry, separators=(",", ":")).
    let line = serde_json::to_string(&entry).unwrap_or_default();
    if let Err(e) = assertion_logger(&line) {
        crate::log_warn!(
            "Failed to append invariant finding to the assertion ledger: {}",
            e.message()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write_jsonl(path: &str, lines: &[Value]) {
        let mut out = String::new();
        for l in lines {
            out.push_str(&serde_json::to_string(l).unwrap());
            out.push('\n');
        }
        std::fs::write(path, out).unwrap();
    }

    #[test]
    fn classify_network_entries() {
        let mut binding = ConfigDict::new();
        binding.insert("type".to_string(), json!("response"));
        binding.insert("status".to_string(), json!(502));
        binding.insert("url".to_string(), json!("http://x/api"));
        let f = classify_network_entry(&binding).unwrap();
        assert_eq!(f.get("severity"), Some(&json!("binding")));
        assert_eq!(f.get("kind"), Some(&json!("http_5xx")));
        assert_eq!(f.get("detail"), Some(&json!("HTTP 502 response from http://x/api")));

        binding.insert("status".to_string(), json!(404));
        let f = classify_network_entry(&binding).unwrap();
        assert_eq!(f.get("severity"), Some(&json!("notice")));
        assert_eq!(f.get("kind"), Some(&json!("http_4xx")));

        binding.insert("status".to_string(), json!(200));
        assert!(classify_network_entry(&binding).is_none());

        // Non-response / missing status -> never judged.
        binding.insert("type".to_string(), json!("request"));
        binding.insert("status".to_string(), json!(500));
        assert!(classify_network_entry(&binding).is_none());
        binding.remove("status");
        binding.insert("type".to_string(), json!("response"));
        assert!(classify_network_entry(&binding).is_none());
    }

    #[test]
    fn classify_console_entries() {
        let mut entry = ConfigDict::new();
        entry.insert("level".to_string(), json!("error"));
        entry.insert(
            "text".to_string(),
            json!("somewhere deep: Uncaught TypeError: cannot read properties"),
        );
        let f = classify_console_entry(&entry).unwrap();
        assert_eq!(f.get("severity"), Some(&json!("binding")));
        assert_eq!(f.get("kind"), Some(&json!("uncaught_exception")));
        let detail = f.get("detail").and_then(Value::as_str).unwrap();
        assert!(detail.contains("Uncaught"));

        entry.insert("text".to_string(), json!("plain error message"));
        let f = classify_console_entry(&entry).unwrap();
        assert_eq!(f.get("severity"), Some(&json!("notice")));
        assert_eq!(f.get("kind"), Some(&json!("console_error")));

        entry.insert("level".to_string(), json!("warning"));
        assert!(classify_console_entry(&entry).is_none());
    }

    /// Parse an entry the way the CLI does (py_json — NaN/Infinity accepted).
    fn entry_from(text: &str) -> ConfigDict {
        match py_json::parse(text).unwrap() {
            Value::Object(map) => map,
            other => panic!("not an object: {:?}", other),
        }
    }

    // (url=5/-5/1.5/5.0/NaN/-Infinity/[1,'a']/{'a':1}/['']/[0]/{"a":"'"}).
    #[test]
    fn py_str_field_or_empty_semantics() {
        // network url variants (status 502 → http_5xx)
        for (body, expect) in [
            (r#"{"type":"response","status":502,"url":null}"#, ""),
            (r#"{"type":"response","status":502,"url":true}"#, "True"),
            (r#"{"type":"response","status":502,"url":false}"#, ""),
            (r#"{"type":"response","status":502,"url":0}"#, ""),
            (r#"{"type":"response","status":502,"url":0.0}"#, ""),
            (r#"{"type":"response","status":502,"url":""}"#, ""),
            (r#"{"type":"response","status":502,"url":5}"#, "5"),
            (r#"{"type":"response","status":502,"url":-5}"#, "-5"),
            (r#"{"type":"response","status":502,"url":1.5}"#, "1.5"),
            (r#"{"type":"response","status":502,"url":1e-7}"#, "1e-07"),
            (r#"{"type":"response","status":502,"url":NaN}"#, "nan"),
            (r#"{"type":"response","status":502,"url":-Infinity}"#, "-inf"),
            (r#"{"type":"response","status":502,"url":[1,"a"]}"#, "[1, 'a']"),
            (r#"{"type":"response","status":502,"url":{"a":1}}"#, "{'a': 1}"),
        ] {
            let f = classify_network_entry(&entry_from(body)).unwrap();
            let want = format!("HTTP 502 response from {}", expect);
            assert_eq!(f.get("detail"), Some(&json!(want)), "detail for {}", body);
            assert_eq!(f.get("url"), Some(&json!(expect)), "url for {}", body);
        }
        // console text variants (level 'error')
        for (body, expect) in [
            (r#"{"level":"error","text":null}"#, ""),
            (r#"{"level":"error","text":false}"#, ""),
            (r#"{"level":"error","text":true}"#, "True"),
            (r#"{"level":"error","text":5}"#, "5"),
            (r#"{"level":"error","text":5.0}"#, "5.0"),
            (r#"{"level":"error","text":1e-7}"#, "1e-07"),
            (r#"{"level":"error","text":1e999}"#, "inf"),
            (r#"{"level":"error","text":[""]}"#, "['']"),
            (r#"{"level":"error","text":[0]}"#, "[0]"),
            (r#"{"level":"error","text":{"a":"'"}}"#, "{'a': \"'\"}"),
        ] {
            let f = classify_console_entry(&entry_from(body)).unwrap();
            assert_eq!(f.get("text"), Some(&json!(expect)), "text for {}", body);
            assert_eq!(f.get("detail"), Some(&json!(expect)), "detail for {}", body);
        }
        let f = classify_network_entry(&entry_from(r#"{"type":"response","status":404,"url":true}"#)).unwrap();
        assert_eq!(f.get("url"), Some(&json!("True")));
    }

    /// Build the console finding for one `text` (level 'error').
    fn console_detail(text: &str) -> String {
        let mut entry = ConfigDict::new();
        entry.insert("level".to_string(), json!("error"));
        entry.insert("text".to_string(), json!(text));
        let f = classify_console_entry(&entry).unwrap();
        f.get("detail").and_then(Value::as_str).unwrap().to_string()
    }

    // Python semantics under test: `first_marker` comes from
    // `lowered.find(marker)` (a BYTE offset in Rust, a CHAR index in Python);
    // upstream reuses that number to slice the ORIGINAL text with
    // `start = max(0, first_marker - 50)`, `snippet = text[start:start+200]`.
    // The fix counts chars of `lowered` to recover the char index; str.lower()
    // may change the char length (İ -> 'i̇'), so the count happens on `lowered`.
    #[test]
    fn console_snippet_char_offsets() {
        // Plain ASCII: marker at char 100 -> start 50.
        let text = format!("{}{}", "a".repeat(100), "TypeError: x");
        assert_eq!(console_detail(&text), format!("{}{}", "a".repeat(50), "TypeError: x"));

        let text = format!("{}{}", "é".repeat(60), "TypeError: x");
        assert_eq!(console_detail(&text), format!("{}{}", "é".repeat(50), "TypeError: x"));

        // Emoji ZWJ family before the marker (7 chars / 25 bytes): start clips to 0.
        let zwj = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}";
        let text = format!("{}{}", zwj, "TypeError: x");
        assert_eq!(console_detail(&text), text);

        let text = format!("{}{}", "İ".repeat(10), "TypeError: x");
        assert_eq!(console_detail(&text), format!("{}{}", "İ".repeat(10), "TypeError: x"));
        let text = format!("{}{}", "İ".repeat(40), "TypeError: x");
        assert_eq!(console_detail(&text), format!("{}{}", "İ".repeat(10), "TypeError: x"));

        // Marker at position 0 -> start 0, full text.
        assert_eq!(console_detail("TypeError: x"), "TypeError: x");

        // No marker -> notice console_error, head 200 chars.
        let mut entry = ConfigDict::new();
        entry.insert("level".to_string(), json!("error"));
        entry.insert("text".to_string(), json!("plain error message"));
        let f = classify_console_entry(&entry).unwrap();
        assert_eq!(f.get("severity"), Some(&json!("notice")));
        assert_eq!(f.get("kind"), Some(&json!("console_error")));
        assert_eq!(f.get("detail"), Some(&json!("plain error message")));

        // More than 200 chars after the marker: truncate snippet to 200 chars.
        let text = format!("{}TypeError: {}", "y".repeat(250), "z".repeat(300));
        let detail = console_detail(&text);
        assert_eq!(detail, format!("{}TypeError: {}", "y".repeat(50), "z".repeat(139)));
        assert_eq!(detail.chars().count(), 200);

        // Multiple markers: the MINIMUM position wins (typeerror @5 beats
        // uncaught @17) -> start 0, full text.
        assert_eq!(
            console_detail("xxxxxTypeError ... uncaught later"),
            "xxxxxTypeError ... uncaught later"
        );
    }

    #[test]
    fn poll_reads_incrementally_and_records() {
        let _seq = crate::config::CONF_TEST_SEQ.lock().unwrap_or_else(|p| p.into_inner());
        reset_invariant_offsets(None);
        let dir = std::env::temp_dir().join(format!("inv_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("network_logs.json");
        let path = path.to_string_lossy().into_owned();
        write_jsonl(&path, &[json!({"type": "response", "status": 503, "url": "http://a"})]);

        let findings = poll_invariants("t1", Some(&dir.to_string_lossy()));
        let binding = findings.get("binding").unwrap().as_array().unwrap();
        assert_eq!(binding.len(), 1);
        assert_eq!(binding[0].get("source").and_then(Value::as_str), Some("network_logs.json"));
        assert_eq!(binding[0].get("offset"), Some(&json!(0)));

        // No new data -> no new findings.
        let findings = poll_invariants("t1", Some(&dir.to_string_lossy()));
        assert_eq!(findings.get("binding").unwrap().as_array().unwrap().len(), 0);

        // Half-written trailing line stays pending.
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"{\"type\": \"response\", \"status\": 500").unwrap();
        let findings = poll_invariants("t1", Some(&dir.to_string_lossy()));
        assert_eq!(findings.get("binding").unwrap().as_array().unwrap().len(), 0);
        f.write_all(b", \"url\": \"http://b\"}\n").unwrap();
        let findings = poll_invariants("t1", Some(&dir.to_string_lossy()));
        assert_eq!(findings.get("binding").unwrap().as_array().unwrap().len(), 1);

        record_invariant_findings("t1", &findings);
        let proof = crate::config::global_proof_path(None).unwrap();
        let ledger =
            std::fs::read_to_string(py_join(&proof, "assertion_logs.log")).unwrap();
        let last = ledger.lines().last().unwrap();
        let parsed: Value = crate::utils::py_json::parse(last).unwrap();
        assert_eq!(parsed.get("source"), Some(&json!("invariant")));
        assert_eq!(parsed.get("verdict"), Some(&json!("FAILED")));
        assert_eq!(parsed.get("operator"), Some(&json!("http_5xx")));
        assert_eq!(parsed.get("expected"), Some(&json!("no HTTP 5xx responses")));
        assert!(parsed.get("reason").and_then(Value::as_str).unwrap().starts_with("network_logs.json @ byte offset"));
        assert_eq!(parsed.get("subject").and_then(Value::as_str).map(str::len), Some(12));
        reset_invariant_offsets(Some("t1"));
    }

    #[test]
    fn empty_test_id_returns_empty_findings() {
        let findings = poll_invariants("", None);
        assert_eq!(findings.get("binding").unwrap().as_array().unwrap().len(), 0);
        assert_eq!(findings.get("notice").unwrap().as_array().unwrap().len(), 0);
    }
}
