#![forbid(unsafe_code)]

use crate::intelligence::pycompat::{py_truthy, python_round, py_float_repr};
use crate::reporting::bundle::sha1;
use crate::utils::model_utils::python_repr;
use crate::utils::py_json::{self, number_kind, NumKind};
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;

/// `ASSERTION_LEDGER_FILE_NAME` (junit_helper.py L46).
pub const ASSERTION_LEDGER_FILE_NAME: &str = "assertion_logs.log";

/// Honest-reporting fallbacks (L37-40).
const NO_SCENARIO_RESULT_MESSAGE: &str = "No scenario result was produced by the harness.";
const MISSING_FAILURE_DETAIL_MESSAGE: &str =
    "Scenario did not record a verified pass and provided no failure detail.";

const LEDGER_FIELD_TRUNCATE_LIMIT: usize = 120;
const LEDGER_NAMED_OFFENDERS: usize = 3;

#[derive(Debug, Clone)]
pub struct JUnitError {
    pub class: String,
    pub message: String,
}

impl JUnitError {
    fn new(class: &str, message: impl Into<String>) -> Self {
        Self { class: class.to_string(), message: message.into() }
    }
    pub fn class(&self) -> &str {
        &self.class
    }
    pub fn message(&self) -> &str {
        &self.message
    }
}

// ---------------------------------------------------------------------------
// flatten_dict (L198-217)
// ---------------------------------------------------------------------------

/// Python `flatten_dict(d, parent_key="", sep=".")` — nested dict values
/// recurse with `parent_key + sep + key` joined keys; every other value is
/// kept. Returns insertion-ordered pairs (the upstream `dict(items)`: a
/// duplicate flattened key keeps its FIRST insertion position with the LAST
/// value).
pub fn flatten_dict(d: &Value, parent_key: &str, sep: &str) -> Vec<(String, Value)> {
    let mut items = Vec::new();
    flatten_dict_rec(d, parent_key, sep, &mut items);
    items
}

/// `flatten_dict` with the upstream duck-typing gate: a non-dict input raises
/// `AttributeError: '<type>' object has no attribute 'items'`.
pub fn flatten_dict_checked(d: &Value, parent_key: &str, sep: &str) -> Result<Vec<(String, Value)>, JUnitError> {
    if !d.is_object() {
        return Err(JUnitError::new(
            "AttributeError",
            format!("'{}' object has no attribute 'items'", crate::config::py_type_name(d)),
        ));
    }
    Ok(flatten_dict(d, parent_key, sep))
}

fn flatten_dict_rec(d: &Value, parent_key: &str, sep: &str, items: &mut Vec<(String, Value)>) {
    let Value::Object(map) = d else { return };
    for (key, value) in map {
        let new_key = if parent_key.is_empty() { key.clone() } else { format!("{parent_key}{sep}{key}") };
        if value.is_object() {
            flatten_dict_rec(value, &new_key, sep, items);
        } else {
            items.push((new_key, value.clone()));
        }
    }
}

/// Insertion-ordered pairs → object (upstream `dict(items)` semantics).
pub fn flatten_pairs_to_object(pairs: Vec<(String, Value)>) -> Value {
    let mut map = serde_json::Map::new();
    for (k, v) in pairs {
        map.insert(k, v);
    }
    Value::Object(map)
}

// ---------------------------------------------------------------------------
// Python str()/repr() of JSON values (property values, f-string fields)
// ---------------------------------------------------------------------------

/// Python `str(value)` for a JSON value (bool → `True`/`False`, None →
/// `None`, numbers via Python repr, containers via Python repr).
pub fn py_str_value(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::Bool(true)) => "True".to_string(),
        Some(Value::Bool(false)) => "False".to_string(),
        Some(Value::Number(n)) => py_json::py_repr_number(n),
        Some(Value::String(s)) => s.clone(),
        Some(other) => python_repr(other),
    }
}

// ---------------------------------------------------------------------------
// _strip_xml_incompatible_chars (L156-167)
// ---------------------------------------------------------------------------

/// Remove control characters lxml cannot serialize into XML (keeps \t \n \r):
/// U+0000–001F except \t\n\r, U+007F–009F (C1), and surrogates.
/// Lone surrogates arrive as the py_json marker convention (the literal escape
/// text `\udXXX`, U+D800–U+DFFF) — the 6-char sequence is removed, matching
/// the upstream single-code-point removal.
pub fn strip_xml_incompatible_chars(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::with_capacity(chars.len());
    let mut i = 0usize;
    while i < chars.len() {
        if py_json::is_marker_at(&chars, i).is_some() {
            i += 6; // \udXXX marker — surrogate code points are invalid in XML 1.0
            continue;
        }
        let u = chars[i] as u32;
        if !(u <= 0x08
            || u == 0x0B
            || u == 0x0C
            || (0x0E..=0x1F).contains(&u)
            || (0x7F..=0x9F).contains(&u)
            || (0xD800..=0xDFFF).contains(&u))
        {
            out.push(chars[i]);
        }
        i += 1;
    }
    out
}

// ---------------------------------------------------------------------------
// _format_failure_record (L169-196)
// ---------------------------------------------------------------------------

/// `"Label: message [category=…; stage=…; type=…; evidence=…]"` — the context
/// fields are appended only when truthy so a thin record still reads naturally.
pub fn format_failure_record(label: &str, failure: &Value) -> String {
    let get = |key: &str| -> Option<&Value> { failure.get(key) };
    let message = match get("message") {
        Some(v) if py_truthy(v) => py_str_value(Some(v)).trim().to_string(),
        _ => String::new(),
    };
    let message = if message.is_empty() { "no detail recorded".to_string() } else { message };
    let mut fields: Vec<String> = Vec::new();
    for (key, field_label) in [("category", "category"), ("stage", "stage"), ("error_type", "type"), ("evidence_path", "evidence")] {
        if let Some(v) = get(key) {
            if py_truthy(v) {
                fields.push(format!("{field_label}={}", py_str_value(Some(v))));
            }
        }
    }
    let suffix = if fields.is_empty() { String::new() } else { format!(" [{}]", fields.join("; ")) };
    format!("{label}: {message}{suffix}")
}

// ---------------------------------------------------------------------------
// JSON dumps with CPython json.dumps defaults (sort_keys, ensure_ascii=True)
// ---------------------------------------------------------------------------

/// `json.dumps(value, sort_keys=…, separators=(",", ":"))` — CPython defaults
/// mean `ensure_ascii=True`: every non-ASCII char becomes `\uXXXX` (surrogate
/// pairs for non-BMP), and `sort_keys=True` sorts dict keys on every level.
pub fn py_json_dumps_ascii(value: &Value, sort_keys: bool) -> String {
    let body = if sort_keys { dump_sorted(value) } else { py_json::dump(value) };
    let mut out = String::with_capacity(body.len());
    for c in body.chars() {
        let u = c as u32;
        if u < 0x80 {
            out.push(c);
        } else if u <= 0xFFFF {
            out.push_str(&format!("\\u{u:04x}"));
        } else {
            // Python encodes non-BMP chars as a UTF-16 surrogate pair.
            let v = u - 0x10000;
            let hi = 0xD800 + (v >> 10);
            let lo = 0xDC00 + (v & 0x3FF);
            out.push_str(&format!("\\u{hi:04x}\\u{lo:04x}"));
        }
    }
    out
}

/// `json.dumps(value, sort_keys=True)` body: keys sorted recursively.
fn dump_sorted(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let inner: Vec<String> =
                keys.iter().map(|k| format!("{}:{}", py_json::dump(&Value::String((*k).clone())), dump_sorted(&map[*k]))).collect();
            format!("{{{}}}", inner.join(","))
        }
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(dump_sorted).collect();
            format!("[{}]", inner.join(","))
        }
        other => py_json::dump(other),
    }
}


/// `_classify_ledger_verdict`: unknown → "other", never red.
fn classify_ledger_verdict(verdict: Option<&Value>) -> &'static str {
    let raw = match verdict {
        Some(v) if py_truthy(v) => py_str_value(Some(v)),
        _ => String::new(),
    };
    match raw.trim().to_ascii_uppercase().as_str() {
        "FAILED" => "failed",
        "ERROR" => "unresolved",
        "PASSED" => "passed",
        "NOTICE" => "notice",
        _ => "other",
    }
}

/// Canonicalize a ledger value into a comparable string using compact sorted JSON.
fn ledger_freeze(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(other) => py_json_dumps_ascii(other, true),
        None => py_json_dumps_ascii(&Value::Null, true),
    }
}

fn ledger_dedupe_key(entry: &Value) -> [String; 4] {
    [
        ledger_freeze(entry.get("subject")),
        ledger_freeze(entry.get("path")),
        ledger_freeze(entry.get("operator")),
        ledger_freeze(entry.get("expected")),
    ]
}

/// `_dedupe_ledger_entries`: keep the LAST verdict per assertion target while
/// preserving first-seen order.
fn dedupe_ledger_entries(entries: Vec<Value>) -> Vec<Value> {
    let mut deduped: Vec<Value> = Vec::new();
    let mut index: HashMap<[String; 4], usize> = HashMap::new();
    for entry in entries {
        let key = ledger_dedupe_key(&entry);
        match index.get(&key) {
            Some(&slot) => deduped[slot] = entry,
            None => {
                index.insert(key, deduped.len());
                deduped.push(entry);
            }
        }
    }
    deduped
}

/// `_truncate_ledger_field`: one line, truncated at 120 chars (`text[:117] + "..."`).
fn truncate_ledger_field(value: Option<&Value>) -> String {
    let text = match value {
        Some(Value::String(s)) => s.clone(),
        Some(other) => py_json_dumps_ascii(other, false),
        None => py_json_dumps_ascii(&Value::Null, false),
    };
    let text = text.replace('\n', " ").replace('\r', " ");
    if text.chars().count() > LEDGER_FIELD_TRUNCATE_LIMIT {
        let cut: String = text.chars().take(LEDGER_FIELD_TRUNCATE_LIMIT - 3).collect();
        return format!("{cut}...");
    }
    text
}

struct LedgerStats {
    total: usize,
    failed: usize,
    unresolved: usize,
    passed: usize,
    notices: usize,
    offenders: Vec<Value>,
}

/// `_ledger_case_stats`: counts per classification + offenders (in order).
fn ledger_case_stats(entries: &[Value]) -> LedgerStats {
    let mut failed = 0usize;
    let mut unresolved = 0usize;
    let mut passed = 0usize;
    let mut notices = 0usize;
    let mut offenders = Vec::new();
    for entry in entries {
        match classify_ledger_verdict(entry.get("verdict")) {
            "failed" => {
                failed += 1;
                offenders.push(entry.clone());
            }
            "unresolved" => {
                unresolved += 1;
                offenders.push(entry.clone());
            }
            "passed" => passed += 1,
            "notice" => notices += 1,
            _ => {}
        }
    }
    LedgerStats { total: entries.len(), failed, unresolved, passed, notices, offenders }
}

/// `_ledger_override_message`: the first offending assertions plus totals.
fn ledger_override_message(stats: &LedgerStats) -> String {
    let mut lines = vec![format!(
        "Assertion audit ledger contradicts the reported pass: {} failed and {} unresolved assertion(s) out of {} recorded.",
        stats.failed, stats.unresolved, stats.total
    )];
    for (index, offender) in stats.offenders.iter().take(LEDGER_NAMED_OFFENDERS).enumerate() {
        let verdict = match offender.get("verdict") {
            Some(v) if py_truthy(v) => py_str_value(Some(v)),
            _ => "UNKNOWN".to_string(),
        };
        lines.push(format!(
            "{}. [{}] path={} operator={} expected={} actual={}",
            index + 1,
            verdict,
            truncate_ledger_field(offender.get("path")),
            truncate_ledger_field(offender.get("operator")),
            truncate_ledger_field(offender.get("expected")),
            truncate_ledger_field(offender.get("actual"))
        ));
    }
    if stats.offenders.len() > LEDGER_NAMED_OFFENDERS {
        lines.push(format!(
            "...and {} more offending assertion(s).",
            stats.offenders.len() - LEDGER_NAMED_OFFENDERS
        ));
    }
    lines.join("\n")
}

/// `_load_assertion_ledger`: read `<proofs_path>/assertion_logs.log`, or None
/// when there is none. Malformed lines are skipped; a decode failure is the
/// upstream uncaught `UnicodeDecodeError` (the `except OSError` does not cover it).
fn load_assertion_ledger(proofs_path: &str) -> Result<Option<Vec<Value>>, JUnitError> {
    if proofs_path.is_empty() {
        return Ok(None);
    }
    let ledger_path = Path::new(proofs_path).join(ASSERTION_LEDGER_FILE_NAME);
    if !ledger_path.is_file() {
        return Ok(None);
    }
    let bytes = std::fs::read(&ledger_path)
        .map_err(|e| JUnitError::new("OSError", format!("could not read {}: {}", ledger_path.display(), e)))?;
    let text = String::from_utf8(bytes).map_err(|_| {
        JUnitError::new(
            "UnicodeDecodeError",
            format!("'utf-8' codec can't decode byte in position {}: invalid start byte", 0),
        )
    })?;
    let mut entries = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(parsed) = py_json::parse(line) {
            if parsed.is_object() {
                entries.push(parsed);
            }
        }
    }
    Ok(Some(entries))
}

fn resolve_case_test_id(json_data: &Value) -> Option<String> {
    if let Some(test_id) = json_data.get("test_id") {
        if py_truthy(test_id) {
            return Some(py_str_value(Some(test_id)));
        }
    }
    let conf = crate::config::get_global_conf().lock().ok()?;
    let test_id = conf.get_default_test_id();
    if test_id.is_empty() {
        None
    } else {
        Some(test_id.to_string())
    }
}

/// Filter assertion ledger entries for this case's `test_id`, keeping the last verdict per step.
fn case_ledger_entries(proofs_path: &str, json_data: &Value) -> Result<Option<Vec<Value>>, JUnitError> {
    let Some(entries) = load_assertion_ledger(proofs_path)? else {
        return Ok(None);
    };
    let mut entries = entries;
    if let Some(case_test_id) = resolve_case_test_id(json_data) {
        if entries.iter().any(|e| e.get("test_id").map(py_truthy).unwrap_or(false)) {
            entries.retain(|e| match e.get("test_id") {
                Some(v) if py_truthy(v) => py_str_value(Some(v)) == case_test_id,
                _ => true,
            });
        }
    }
    Ok(Some(dedupe_ledger_entries(entries)))
}

// ---------------------------------------------------------------------------
// _results_file_path (L603-621)
// ---------------------------------------------------------------------------

/// Per-scenario results file path: sanitized names + a short sha1 of the
/// UNSANITIZED `feature\0scenario` keeps same-stem scenarios distinct.
pub fn results_file_path(junit_base_path: &str, feature: &str, scenario: &str) -> String {
    let feature_r = crate::utils::gherkin_helper::sanitize_scenario_filename(&feature.replace(' ', "_").replace(':', ""));
    let scenario_r = crate::utils::gherkin_helper::sanitize_scenario_filename(&scenario.replace(' ', "_").replace(':', ""));
    let mut hash_input = String::with_capacity(feature.len() + scenario.len() + 1);
    hash_input.push_str(feature);
    hash_input.push('\0');
    hash_input.push_str(scenario);
    let digest = sha1::hex_digest(hash_input.as_bytes());
    format!("{junit_base_path}/{feature_r}_{scenario_r}_{}_results.xml", &digest[..8])
}

// ---------------------------------------------------------------------------
// JUnitXMLGenerator (L221-518)
// ---------------------------------------------------------------------------

/// Python `int(value)` of a JSON number (floats truncate toward zero).
fn py_int_of(n: &serde_json::Number) -> i64 {
    match number_kind(n) {
        NumKind::Int => n.as_str().parse::<i64>().unwrap_or(0),
        _ => n
            .as_str()
            .parse::<f64>()
            .map(|f| f.trunc() as i64)
            .unwrap_or(0),
    }
}

/// Python `float(value)` of a JSON number.
fn py_float_of(n: &serde_json::Number) -> f64 {
    match number_kind(n) {
        NumKind::Int => n.as_str().parse::<f64>().unwrap_or(0.0),
        _ => n.as_str().parse::<f64>().unwrap_or(0.0),
    }
}

/// One serialized failure element (`<failure message="..." />`).
struct CaseFailure {
    message: String,
}

/// One testcase child: failure, assert-summary system-out, the properties
/// element, or a tail system-out — appended in `add_test_case` code order.
enum CaseChild {
    Failure(CaseFailure),
    SystemOut(String),
    Properties(Vec<(String, String)>),
}

struct TestCaseModel {
    name: String,
    classname: String,
    time_attr: String,
    time_f64: f64,
    children: Vec<CaseChild>,
}

/// Port of `JUnitXMLGenerator` (the WRITER policy lives in [`Self::add_test_case`]).
pub struct JUnitXmlGenerator {
    suite_name: String,
    feature_file_path: Option<String>,
    output_file_path: Option<String>,
    proofs_path: Option<String>,
    proofs_video_path: Option<String>,
    proofs_screenshot_path: Option<String>,
    network_logs_path: Option<String>,
    logs_path: Option<String>,
    planner_thoughts_path: Option<String>,
    cases: Vec<TestCaseModel>,
    total_execution_cost: f64,
    total_token_used: i64,
    total_time: f64,
}

impl JUnitXmlGenerator {
    /// Upstream `__init__` — suite name is stripped once here.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        suite_name: &str,
        feature_file_path: Option<&str>,
        output_file_path: Option<&str>,
        proofs_path: Option<&str>,
        proofs_video_path: Option<&str>,
        proofs_screenshot_path: Option<&str>,
        network_logs_path: Option<&str>,
        logs_path: Option<&str>,
        planner_thoughts_path: Option<&str>,
    ) -> Self {
        Self {
            suite_name: strip_xml_incompatible_chars(suite_name),
            feature_file_path: feature_file_path.map(String::from),
            output_file_path: output_file_path.map(String::from),
            proofs_path: proofs_path.map(String::from),
            proofs_video_path: proofs_video_path.map(String::from),
            proofs_screenshot_path: proofs_screenshot_path.map(String::from),
            network_logs_path: network_logs_path.map(String::from),
            logs_path: logs_path.map(String::from),
            planner_thoughts_path: planner_thoughts_path.map(String::from),
            cases: Vec::new(),
            total_execution_cost: 0.0,
            total_token_used: 0,
            total_time: 0.0,
        }
    }

    /// Append a test case result with verdict classification, system outputs, and cost/time totals.
    pub fn add_test_case(
        &mut self,
        scenario: &str,
        feature: &str,
        json_data: &Value,
        execution_time: &Value,
        cost_metric: &Value,
    ) {
        let (time_attr, time_f64) = match execution_time {
            // TestCase.__init__: `self.time = float(time)` — the attr always
            // renders via Python float repr (int 3 → "3.0").
            Value::Number(n) => (py_float_repr(py_float_of(n)), py_float_of(n)),
            Value::Bool(b) => (
                {
                    if *b {
                        "1.0".to_string()
                    } else {
                        "0.0".to_string()
                    }
                },
                if *b { 1.0 } else { 0.0 },
            ),
            // `time is None` skips the TestCase attr (upstream then TypeErrors
            // a null execution_time; treat as absent attr, zero duration).
            _ => (String::new(), 0.0),
        };
        let mut children: Vec<CaseChild> = Vec::new();

        let empty = !json_data.is_object() || json_data.as_object().map(|m| m.is_empty()).unwrap_or(true);
        let get = |key: &str| json_data.get(key);
        let final_response = get("final_response");
        let terminate = get("terminate");
        let assert_summary = get("assert_summary");
        let is_assert = get("is_assert");
        let is_passed = get("is_passed");
        let execution_failure = get("execution_failure");

        let terminate_str = match terminate {
            Some(v) => py_str_value(Some(v)),
            None => "yes".to_string(), // json_data.get("terminate", "yes")
        };
        let terminate_is = |expected: &str| terminate_str == expected;
        let terminate_is_yes = matches!(terminate, Some(Value::String(s)) if s == "yes");
        let is_passed_bool_true = matches!(is_passed, Some(Value::Bool(true)));
        let strict_verdict = crate::utils::env_flags::strict_verdict_enabled();

        // Verdict policy (L365-403): the failure element (or the assert-summary
        // system-out on a passing assert) is appended FIRST, in code order.
        if empty {
            children.push(CaseChild::Failure(CaseFailure {
                message: NO_SCENARIO_RESULT_MESSAGE.to_string(),
            }));
        } else if execution_failure.map(py_truthy).unwrap_or(false) {
            let failure = execution_failure.unwrap();
            children.push(CaseChild::Failure(CaseFailure {
                message: strip_xml_incompatible_chars(&format_failure_record("Execution failure", failure)),
            }));
        } else {
            let failure_detail = match assert_summary {
                Some(v) if py_truthy(v) => py_str_value(Some(v)),
                _ => match final_response {
                    Some(v) if py_truthy(v) => py_str_value(Some(v)),
                    _ => MISSING_FAILURE_DETAIL_MESSAGE.to_string(),
                },
            };
            let is_assert_truthy = is_assert.map(py_truthy).unwrap_or(false);
            if is_assert_truthy {
                let assertion_failed =
                    if strict_verdict { !is_passed_bool_true || !terminate_is_yes } else { !is_assert_passed_legacy(is_passed) };
                if assertion_failed {
                    children.push(CaseChild::Failure(CaseFailure {
                        message: strip_xml_incompatible_chars(&failure_detail),
                    }));
                } else if let Some(summary) = assert_summary {
                    if py_truthy(summary) {
                        children.push(CaseChild::SystemOut(strip_xml_incompatible_chars(&py_str_value(Some(summary)))));
                    }
                }
            } else {
                let unproven = if strict_verdict {
                    !terminate_is_yes || !is_passed_bool_true
                } else {
                    terminate_is("no")
                };
                if unproven {
                    children.push(CaseChild::Failure(CaseFailure {
                        message: strip_xml_incompatible_chars(&failure_detail),
                    }));
                }
            }
        }

        // mismatch or unresolved check becomes a Failure (never softens a verdict).
        let claimed_pass = !empty
            && !execution_failure.map(py_truthy).unwrap_or(false)
            && is_passed_bool_true
            && terminate_is_yes;
        let ledger_stats = match case_ledger_entries(self.proofs_path.as_deref().unwrap_or(""), json_data) {
            Ok(entries) => entries.map(|e| ledger_case_stats(&e)),
            Err(_) => None,
        };
        if let Some(stats) = &ledger_stats {
            if !stats.offenders.is_empty() && claimed_pass {
                children.retain(|c| !matches!(c, CaseChild::Failure(_)));
                children.push(CaseChild::Failure(CaseFailure {
                    message: strip_xml_incompatible_chars(&ledger_override_message(stats)),
                }));
            }
        }

        // Properties element (L421-459): appended AFTER the policy system-out.
        let mut props: Vec<(String, String)> = Vec::new();
        props.push(("Terminate".to_string(), strip_xml_incompatible_chars(&terminate_str)));
        props.push((
            strip_xml_incompatible_chars("Feature File"),
            strip_xml_incompatible_chars(&py_str_value(self.feature_file_path.as_deref().map(|s| Value::String(s.to_string())).as_ref())),
        ));
        props.push((
            strip_xml_incompatible_chars("Output File"),
            strip_xml_incompatible_chars(&py_str_value(self.output_file_path.as_deref().map(|s| Value::String(s.to_string())).as_ref())),
        ));
        props.push((
            strip_xml_incompatible_chars("Proofs Video"),
            strip_xml_incompatible_chars(&py_str_value(self.proofs_video_path.as_deref().map(|s| Value::String(s.to_string())).as_ref())),
        ));
        props.push((
            strip_xml_incompatible_chars(
                "Proofs Base Folder, includes screenshots, recording, netwrok logs, api logs, sec logs, accessibility logs",
            ),
            strip_xml_incompatible_chars(&py_str_value(self.proofs_path.as_deref().map(|s| Value::String(s.to_string())).as_ref())),
        ));
        props.push((
            strip_xml_incompatible_chars("Proofs Screenshot"),
            strip_xml_incompatible_chars(&py_str_value(self.proofs_screenshot_path.as_deref().map(|s| Value::String(s.to_string())).as_ref())),
        ));
        props.push((
            strip_xml_incompatible_chars("Network Logs"),
            strip_xml_incompatible_chars(&py_str_value(self.network_logs_path.as_deref().map(|s| Value::String(s.to_string())).as_ref())),
        ));
        props.push((
            strip_xml_incompatible_chars("Agents Internal Logs"),
            strip_xml_incompatible_chars(&py_str_value(self.logs_path.as_deref().map(|s| Value::String(s.to_string())).as_ref())),
        ));
        props.push((
            strip_xml_incompatible_chars("Planner Thoughts"),
            strip_xml_incompatible_chars(&py_str_value(self.planner_thoughts_path.as_deref().map(|s| Value::String(s.to_string())).as_ref())),
        ));
        if let Some(stats) = &ledger_stats {
            props.push(("Assertions Total".to_string(), stats.total.to_string()));
            props.push(("Assertions Passed".to_string(), stats.passed.to_string()));
            props.push(("Assertions Failed".to_string(), stats.failed.to_string()));
            props.push(("Assertions Unresolved".to_string(), stats.unresolved.to_string()));
            props.push(("Assertions Notices".to_string(), stats.notices.to_string()));
            if claimed_pass && stats.total == 0 {
                props.push(("Assertions Missing".to_string(), "true".to_string()));
            }
        }
        if let Some(map) = json_data.as_object() {
            for (key, value) in map {
                if key == "is_assert" || key == "is_passed" || key == "final_response" || key == "assert_summary" || key == "execution_failure" {
                    continue;
                }
                props.push((
                    strip_xml_incompatible_chars(&py_str_value(Some(&Value::String(key.clone())))),
                    strip_xml_incompatible_chars(&py_str_value(Some(value))),
                ));
            }
        }
        children.push(CaseChild::Properties(props));

        // System-outs (L466-476): "Final Response:" line, then the flattened
        // cost-metric summary joined with ", " (empty when the metric is empty).
        children.push(CaseChild::SystemOut(strip_xml_incompatible_chars(&format!(
            "Final Response: {}",
            py_str_value(final_response)
        ))));
        let flat_cost_metric = flatten_dict(cost_metric, "", ".");
        let res: Vec<String> = flat_cost_metric
            .iter()
            .map(|(k, v)| format!("{}: {}", k, py_str_value(Some(v))))
            .collect();
        children.push(CaseChild::SystemOut(strip_xml_incompatible_chars(&res.join(", "))));

        // Flat cost-metric properties (L475-478): appended to the Properties
        // element AFTER the system-outs exist — within <properties> they land
        // after the json-data extras.
        if let Some(CaseChild::Properties(props)) = children.iter_mut().find(|c| matches!(c, CaseChild::Properties(_))) {
            for (key, value) in &flat_cost_metric {
                props.push((
                    strip_xml_incompatible_chars(&py_str_value(Some(&Value::String(key.clone())))),
                    strip_xml_incompatible_chars(&py_str_value(Some(value))),
                ));
            }
        }

        // Cost/token/time accumulation (L478-504): total_cost takes priority
        // over usage_including_cached_inference.total_cost (only one value is
        // added, exactly like the upstream None-fallback chain).
        let flat_get = |key: &str| -> Option<Value> {
            flat_cost_metric
                .iter()
                .find(|(k, v)| k == key && !matches!(v, Value::Null))
                .map(|(_, v)| v.clone())
        };
        let total_cost_value = match flat_get("total_cost") {
            Some(v) => Some(v),
            None => flat_get("usage_including_cached_inference.total_cost"),
        };
        if let Some(v) = total_cost_value {
            self.total_execution_cost += py_float_value(&v);
        }
        let has_including = flat_cost_metric.iter().any(|(k, _)| k.starts_with("usage_including_cached_inference."));
        for (key, value) in &flat_cost_metric {
            if key.ends_with(".total_tokens") && (key.starts_with("usage_including_cached_inference.") || !has_including) {
                self.total_token_used += py_int_value(value);
            }
        }
        self.total_time += time_f64;
        self.cases.push(TestCaseModel {
            name: strip_xml_incompatible_chars(scenario),
            classname: strip_xml_incompatible_chars(feature),
            time_attr,
            time_f64,
            children,
        });
    }

    /// `TestSuite.update_statistics` on the writer's case model.
    fn statistics(&self) -> (usize, usize, usize, usize, f64) {
        let mut tests = 0usize;
        let errors = 0usize;
        let mut failures = 0usize;
        let skipped = 0usize;
        let mut time = 0.0f64;
        for case in &self.cases {
            tests += 1;
            time += case.time_f64;
            for child in &case.children {
                if matches!(child, CaseChild::Failure(_)) {
                    failures += 1;
                }
            }
        }
        (tests, errors, failures, skipped, time)
    }

    /// Port of `write_xml` (L480-518): suite properties + statistics +
    /// timestamp, then serialize `JUnitXml` (a `<testsuites>` root with this
    /// one `<testsuite>`). Writes the identical bytes directly (the upstream
    /// temp-file + aiofiles hop is an I/O detail; see module docs).
    pub fn write_xml(&self, output_file: &str) -> Result<(), JUnitError> {
        // First-insertion attribute order: name (ctor) → statistics (from the
        // first add_test_case's update_statistics) → timestamp (write_xml).
        let mut attrs: Vec<(String, String)> = vec![("name".to_string(), self.suite_name.clone())];
        let (tests, errors, failures, skipped, case_time_sum) = self.statistics();
        if !self.cases.is_empty() {
            attrs.push(("tests".to_string(), tests.to_string()));
            attrs.push(("errors".to_string(), errors.to_string()));
            attrs.push(("failures".to_string(), failures.to_string()));
            attrs.push(("skipped".to_string(), skipped.to_string()));
            attrs.push(("time".to_string(), py_float_repr(python_round(case_time_sum, 3))));
        }
        let set_attr = |attrs: &mut Vec<(String, String)>, key: &str, value: String| {
            if let Some(slot) = attrs.iter_mut().find(|(k, _)| k == key) {
                slot.1 = value;
            } else {
                attrs.push((key.to_string(), value));
            }
        };
        set_attr(&mut attrs, "timestamp", crate::utils::timestamp_helper::now_str("%Y-%m-%dT%H:%M:%S.%f"));
        set_attr(&mut attrs, "tests", tests.to_string());
        set_attr(&mut attrs, "errors", errors.to_string());
        set_attr(&mut attrs, "failures", failures.to_string());
        set_attr(&mut attrs, "skipped", skipped.to_string());
        if self.cases.is_empty() {
            set_attr(&mut attrs, "time", "0".to_string());
        } else {
            set_attr(&mut attrs, "time", py_float_repr(python_round(case_time_sum, 3)));
        }

        // Suite-level properties (added after the testcases exist → LAST child).
        let suite_props = vec![
            ("total_execution_cost".to_string(), py_float_repr(self.total_execution_cost)),
            ("total_token_used".to_string(), self.total_token_used.to_string()),
        ];

        let mut xml = String::new();
        xml.push_str("<?xml version='1.0' encoding='utf-8'?>\n");
        xml.push_str("<testsuites><testsuite");
        for (key, value) in &attrs {
            xml.push(' ');
            xml.push_str(key);
            xml.push_str("=\"");
            xml.push_str(&xml_escape_attr(value));
            xml.push('"');
        }
        xml.push('>');
        for case in &self.cases {
            serialize_testcase(case, &mut xml);
        }
        xml.push_str("<properties>");
        for (name, value) in &suite_props {
            xml.push_str("<property name=\"");
            xml.push_str(&xml_escape_attr(name));
            xml.push_str("\" value=\"");
            xml.push_str(&xml_escape_attr(value));
            xml.push_str("\" />");
        }
        xml.push_str("</properties></testsuite></testsuites>");

        if let Some(parent) = Path::new(output_file).parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        std::fs::write(output_file, xml.as_bytes())
            .map_err(|e| JUnitError::new("OSError", format!("cannot write junit xml {}: {}", output_file, e)))
    }
}

/// Python `float(value)` of a flat cost value (numbers; strings parse like
/// `float(str)`; booleans are 1.0/0.0).
fn py_float_value(v: &Value) -> f64 {
    match v {
        Value::Number(n) => py_float_of(n),
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Value::String(s) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// Python `int(value)` of a flat cost value.
fn py_int_value(v: &Value) -> i64 {
    match v {
        Value::Number(n) => py_int_of(n),
        Value::Bool(b) => {
            if *b {
                1
            } else {
                0
            }
        }
        Value::String(s) => s.trim().parse::<i64>().unwrap_or_else(|_| py_float_value(v) as i64),
        _ => 0,
    }
}

/// Legacy assert branch: `assertion_failed = not is_passed` (truthiness).
fn is_assert_passed_legacy(is_passed: Option<&Value>) -> bool {
    is_passed.map(py_truthy).unwrap_or(false)
}


fn xml_escape_attr(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\t' => out.push_str("&#09;"),
            '\n' => out.push_str("&#10;"),
            '\r' => out.push_str("&#13;"),
            c => out.push(c),
        }
    }
    out
}

fn xml_escape_text(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c => out.push(c),
        }
    }
    out
}

fn serialize_testcase(case: &TestCaseModel, out: &mut String) {
    out.push_str("<testcase name=\"");
    out.push_str(&xml_escape_attr(&case.name));
    out.push_str("\" classname=\"");
    out.push_str(&xml_escape_attr(&case.classname));
    if !case.time_attr.is_empty() {
        out.push_str("\" time=\"");
        out.push_str(&xml_escape_attr(&case.time_attr));
    }
    out.push('"');
    if case.children.is_empty() {
        out.push_str(" />");
        return;
    }
    out.push('>');
    for child in &case.children {
        match child {
            CaseChild::Failure(failure) => {
                out.push_str("<failure message=\"");
                out.push_str(&xml_escape_attr(&failure.message));
                out.push_str("\" />");
            }
            CaseChild::SystemOut(text) => {
                if text.is_empty() {
                    out.push_str("<system-out />");
                } else {
                    out.push_str("<system-out>");
                    out.push_str(&xml_escape_text(text));
                    out.push_str("</system-out>");
                }
            }
            CaseChild::Properties(props) => {
                out.push_str("<properties>");
                for (name, value) in props {
                    out.push_str("<property name=\"");
                    out.push_str(&xml_escape_attr(name));
                    out.push_str("\" value=\"");
                    out.push_str(&xml_escape_attr(value));
                    out.push_str("\" />");
                }
                out.push_str("</properties>");
            }
        }
    }
    out.push_str("</testcase>");
}

// ---------------------------------------------------------------------------
// build_junit_xml / build_fallback_junit_xml (L623-699)
// ---------------------------------------------------------------------------

/// Optional per-call paths of upstream `build_junit_xml` (defaults None →
/// the properties echo the literal string "None").
#[derive(Debug, Clone, Default)]
pub struct BuildJunitOpts<'a> {
    pub feature_file_path: Option<&'a str>,
    pub output_file_path: Option<&'a str>,
    pub proofs_path: Option<&'a str>,
    pub proofs_video_path: Option<&'a str>,
    pub proofs_screenshot_path: Option<&'a str>,
    pub logs_path: Option<&'a str>,
    pub network_logs_path: Option<&'a str>,
    pub planner_thoughts_path: Option<&'a str>,
    pub junit_base_path: Option<&'a str>,
}

/// Upstream `build_junit_xml`: one generator per scenario → write XML → path.
pub fn build_junit_xml(
    json_data: &Value,
    execution_time: &Value,
    cost_metric: &Value,
    feature: &str,
    scenario: &str,
    opts: &BuildJunitOpts<'_>,
) -> Result<String, JUnitError> {
    let base = match opts.junit_base_path {
        Some(base) => base.to_string(),
        None => crate::config::get_global_conf()
            .lock()
            .ok()
            .and_then(|mut conf| conf.get_junit_xml_base_path().ok())
            .unwrap_or_default(),
    };
    if !json_data.is_object() {
        return Err(JUnitError::new(
            "AttributeError",
            format!("'{}' object has no attribute 'get'", crate::config::py_type_name(json_data)),
        ));
    }
    let file_path = results_file_path(&base, feature, scenario);
    // Upstream passes `file_path or output_file_path` — file_path is always
    // truthy, so output_file_path never reaches the generator.
    let mut generator = JUnitXmlGenerator::new(
        feature,
        opts.feature_file_path,
        Some(&file_path),
        opts.proofs_path,
        opts.proofs_video_path,
        opts.proofs_screenshot_path,
        opts.network_logs_path,
        opts.logs_path,
        opts.planner_thoughts_path,
    );
    generator.add_test_case(scenario, feature, json_data, execution_time, cost_metric);
    generator.write_xml(&file_path)?;
    Ok(file_path)
}

/// Upstream `build_fallback_junit_xml`: a minimal red testcase entry when
/// normal junit generation failed — reporting must never hide a run.
pub fn build_fallback_junit_xml(
    feature: &str,
    scenario: &str,
    error_type: &str,
    error_message: &str,
    junit_base_path: Option<&str>,
) -> Result<String, JUnitError> {
    let base = match junit_base_path {
        Some(base) => base.to_string(),
        None => crate::config::get_global_conf()
            .lock()
            .ok()
            .and_then(|mut conf| conf.get_junit_xml_base_path().ok())
            .unwrap_or_default(),
    };
    let file_path = results_file_path(&base, feature, scenario);
    // Upstream passes 0.0 (a float) — the testcase time attr is "0.0".
    let zero_time = Value::Number(py_json::number_from_f64_py(0.0));
    let reason = format!("JUnit report generation failed: {}: {}", error_type, error_message);
    let mut generator = JUnitXmlGenerator::new(feature, Some(""), Some(&file_path), None, None, None, None, None, None);
    let json_data = py_json::parse(&format!(
        "{{\"terminate\": \"yes\", \"is_assert\": true, \"is_passed\": false, \
         \"final_response\": {}, \"assert_summary\": {}}}",
        py_json::dump(&Value::String(reason.clone())),
        py_json::dump(&Value::String(format!(
            "EXPECTED RESULT: the scenario result is reported.\nACTUAL RESULT: {}",
            reason
        ))),
    ))
    .map_err(|e| JUnitError::new("ValueError", format!("invalid fallback json: {}", py_json::decode_error_text(&e, ""))))?;
    generator.add_test_case(scenario, feature, &json_data, &zero_time, &Value::Object(serde_json::Map::new()));
    generator.write_xml(&file_path)?;
    Ok(file_path)
}
