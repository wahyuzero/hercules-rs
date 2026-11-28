#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/healing/failure_classifier.py`.
//!
//! Heuristic failure classification for failed testcases. Maps failure
//! evidence (failure message, final response, network logs) onto one of five
//! categories, evaluated in priority order (infra issues mask everything
//! else):
//!
//! 1. `environment` — infra problems (connection refused, DNS, browser missing).
//! 2. `contract_violation` — HTTP 4xx/5xx statuses, schema/validation errors.
//! 3. `test_fragility` — selector rot, visibility issues, flakiness.
//! 4. `product_bug` — assertions that failed while the app was otherwise healthy.
//! 5. `unclassified` — no known signal matched.
//!
//! Confidence is the share of matched signals within the winning category,
//! clamped to `[MIN_CONFIDENCE, MAX_CONFIDENCE]`; `unclassified` reports the
//! fixed low `UNCLASSIFIED_CONFIDENCE`.
//!
//! Every upstream signal pattern is copied VERBATIM and compiled as a
//! `fancy-regex` pattern (the `(?i)` inline flag reproduces Python's
//! `re.IGNORECASE`; the environment-timeout negative lookaheads require the
//! backtracking engine). Evidence text is reduced to head+tail before
//! matching so multi-MB dumps cannot stall classification. The network-log
//! reader uses std::fs with lossy UTF-8 decoding, matching upstream's
//! `errors="replace"` text mode.

use std::sync::OnceLock;

use fancy_regex::Regex as FancyRegex;
use regex::Regex;
use serde_json::{Map, Value};

use crate::healing::selector_store::EventCallback;
use crate::intelligence::pycompat;
use crate::intelligence::HerculesError;

pub const CATEGORY_ENVIRONMENT: &str = "environment";
pub const CATEGORY_CONTRACT_VIOLATION: &str = "contract_violation";
pub const CATEGORY_TEST_FRAGILITY: &str = "test_fragility";
pub const CATEGORY_PRODUCT_BUG: &str = "product_bug";
pub const CATEGORY_UNCLASSIFIED: &str = "unclassified";

/// Priority order when several categories have matching signals.
pub const CATEGORY_PRIORITY: [&str; 4] = [
    CATEGORY_ENVIRONMENT,
    CATEGORY_CONTRACT_VIOLATION,
    CATEGORY_TEST_FRAGILITY,
    CATEGORY_PRODUCT_BUG,
];

pub const MIN_CONFIDENCE: f64 = 0.3;
pub const MAX_CONFIDENCE: f64 = 0.95;
/// "No signal matched" (unclassified) is a pure guess: reported distinctly
/// below the matched-signal floor.
pub const UNCLASSIFIED_CONFIDENCE: f64 = 0.10;

/// How many trailing lines of the network log are inspected for boosting.
pub const NETWORK_TAIL_LINES: usize = 50;

/// Regex matching runs over the combined evidence text; huge failure dumps are
/// reduced to head+tail before matching.
pub const EVIDENCE_HEAD_LIMIT: usize = 20 * 1024;
pub const EVIDENCE_TAIL_LIMIT: usize = 20 * 1024;
const _EVIDENCE_ELISION_MARKER: &str = "\n...[evidence truncated]...\n";

// ---------------------------------------------------------------------------
// Signal patterns (case-insensitive), grouped per category — copied verbatim.
// ---------------------------------------------------------------------------

// A bare timeout is infra; a timeout explicitly waiting for an
// element/selector is fragility, so the environment pattern excludes those
// contexts. The second lookahead also excludes kwarg/call-site occurrences
// ("timeout=timeout", "query(q, timeout=30)"), which name a parameter, not a
// failure reason.
const _ENVIRONMENT_TIMEOUT_RE: &str = r"\btimeouts?\b(?!\s+waiting\s+for\s+(?:the\s+)?(?:element|selector|locator))(?![\s]*[=,):])|\btimed\s+out\b";

// Real Playwright timeout messages put the wait clause on a later line
// ("Timeout 30000ms exceeded.\nwaiting for locator('#submit') to be visible"),
// which the environment pattern's negative lookahead (text right after the
// word "timeout") cannot see. This broader check runs on the whole evidence
// text instead. The locator branch also tolerates a selector expression
// between "locator(" and "to be" and matches the underscore form used by
// expect() assertions ("to_be_visible").
const _WAIT_FOR_ELEMENT_RE: &str = r"waiting\s+for\s+(?:the\s+)?(?:element|selector|locator|get_by|frame)|locator\s*\([^)]*\)\s+to\s+be|\bto[_\s]+be[_\s]+visible\b";

// expect()-assertion waits ("waiting for expect(locator).to_have_url(...)",
// "Expect: to_have_text") are assertion failures, not selector fragility.
const _ASSERTION_WAIT_RE: &str = r"waiting\s+for\s+expect\s*\(|\bExpect:\s*to_(?:have|contain|be)_";

// The page clearly rendered while the element went missing -> fragility, not env.
const _PAGE_LOADED_RE: &str = r"page\s+(?:is\s+|was\s+)?(?:loaded|rendered|open)|on\s+the\s+(?:loaded\s+)?page";

const _NETWORK_STATUS_RE: &str = r#""status"\s*:\s*(\d+)"#;

struct Sig {
    name: &'static str,
    re: Option<FancyRegex>,
}

impl Sig {
    fn matches(&self, text: &str) -> bool {
        self.re
            .as_ref()
            .and_then(|re| re.is_match(text).ok())
            .unwrap_or(false)
    }
}

fn sig(name: &'static str, pattern: &str, ignore_case: bool) -> Sig {
    let full = if ignore_case {
        format!("(?i){}", pattern)
    } else {
        pattern.to_string()
    };
    match FancyRegex::new(&full) {
        Ok(re) => Sig { name, re: Some(re) },
        Err(err) => {
            crate::log_debug!("failure pattern {} failed to compile: {}", name, err);
            Sig { name, re: None }
        }
    }
}

struct Classifiers {
    environment: Vec<Sig>,
    contract: Vec<Sig>,
    fragility: Vec<Sig>,
    product: Vec<Sig>,
    wait_for_element: Option<FancyRegex>,
    assertion_wait: Option<FancyRegex>,
    page_loaded: Option<FancyRegex>,
    network_status: Option<Regex>,
}

fn classifiers() -> &'static Classifiers {
    static TABLES: OnceLock<Classifiers> = OnceLock::new();
    TABLES.get_or_init(|| Classifiers {
        environment: vec![
            sig("connection_refused", r"connection[\s_-]*refused|econnrefused", true),
            sig("timeout", _ENVIRONMENT_TIMEOUT_RE, true),
            sig("net_err", r"net::err_", true),
            sig(
                "name_resolution",
                r"name[\s_-]+resolution|name[\s_-]+not[\s_-]+resolved|getaddrinfo|\bdns\b",
                true,
            ),
            sig("proxy", r"\bproxy\b", true),
            sig(
                "ssl_certificate",
                r"\bssl\b|certificate\s+verify\s+failed|err_cert",
                true,
            ),
            sig(
                "browser_missing",
                r"executable\s+doesn'?t\s+exist|playwright\s+install|browser\s+(?:is\s+)?missing|failed\s+to\s+launch",
                true,
            ),
            // Browser/tab crash or abrupt teardown ("Target page, context or
            // browser has been closed", "Target crashed", SIGSEGV) is infra,
            // distinct from a missing browser install (browser_missing above)
            // and from click timeouts.
            sig(
                "browser_crash",
                r"target\s+(?:page|context|browser)[^.\n]{0,30}closed|target\s+closed|browser\s+(?:has\s+been\s+)?closed(?:\s+unexpectedly)?|target\s+crashed|page\s+crashed|targetclosederror|browserclosederror|browser\s+disconnected",
                true,
            ),
            sig("navigation_interrupted", r"navigation\s+(?:interrupted|aborted|failed)", true),
        ],
        contract: vec![
            sig("http_status_code", r"\b(?:400|401|403|404|409|422|500|502|503)\b", false),
            sig(
                "status_code_mention",
                r"status\s+code|expected\s+status|http\s+status",
                true,
            ),
            sig(
                "schema_validation",
                r"schema|validation\s+error|failed\s+(?:schema\s+)?validation|does\s+not\s+conform",
                true,
            ),
            sig(
                "json_decode",
                r"json\s+decode\s+error|jsondecodeerror|invalid\s+json|expecting\s+(?:value|property)",
                true,
            ),
        ],
        fragility: vec![
            sig(
                "element_not_found",
                r"element\s+(?:was\s+)?not\s+(?:found|located)|element\s+does\s+not\s+exist|no\s+element\s+matches|no\s+such\s+element|unable\s+to\s+locate\s+element",
                true,
            ),
            sig("strict_mode_violation", r"strict\s+mode\s+violation", true),
            sig(
                "not_visible",
                r"(?:element\s+)?is\s+not\s+visible|not\s+visible|outside\s+of\s+the\s+viewport",
                true,
            ),
            sig(
                "intercepts_pointer_events",
                r"intercepts\s+pointer\s+events|subtree\s+intercepts|receives\s+pointer\s+events",
                true,
            ),
            sig(
                "timeout_waiting_for_element",
                r"timeout\s+waiting\s+for\s+(?:the\s+)?(?:element|selector|locator)|waiting\s+for\s+(?:the\s+)?(?:selector|locator)",
                true,
            ),
            sig(
                "selector_md_not_found",
                r"(?:selector|locator)\s+(?:was\s+)?not\s+found|md\s+(?:id|attribute)\s+not\s+found|md=\d+[^\n]*not\s+found|unknown\s+selector",
                true,
            ),
            sig(
                "stale_element",
                r"stale\s+element|not\s+attached\s+to\s+the\s+dom|detached\s+from\s+the\s+dom",
                true,
            ),
            sig(
                "flaky_language",
                r"\bsometimes\b|\bintermittent(?:ly)?\b|\bflak(?:y|iness)\b|race\s+condition",
                true,
            ),
        ],
        product: vec![
            sig("expected_but_found", r"expected\b[^.\n]{0,200}?\bbut\b", true),
            sig(
                "assertion_failed",
                r"assert(?:ion)?\s+failed|assertionerror|expect\s*\(",
                true,
            ),
            sig(
                "unexpected_error_message",
                r"unexpected\s+error\s+message|error\s+message\s+(?:is|was)\s+shown|unexpected\s+error\s+(?:is|was)\s+shown",
                true,
            ),
            sig(
                "error_banner",
                r"error\s+banner|banner\s+(?:shows?|displaying|displayed)",
                true,
            ),
            sig(
                "wrong_redirect",
                r"wrong\s+redirect|redirected?\s+to\s+(?:the\s+)?(?:wrong|incorrect)|did\s+not\s+redirect|unexpected\s+redirect",
                true,
            ),
            sig(
                "data_not_saved",
                r"data\s+(?:was\s+)?not\s+saved|not\s+persisted|record\s+(?:was\s+)?not\s+(?:created|saved)|changes\s+(?:were\s+)?lost",
                true,
            ),
        ],
        wait_for_element: FancyRegex::new(&format!("(?i){}", _WAIT_FOR_ELEMENT_RE)).ok(),
        assertion_wait: FancyRegex::new(&format!("(?i){}", _ASSERTION_WAIT_RE)).ok(),
        page_loaded: FancyRegex::new(&format!("(?i){}", _PAGE_LOADED_RE)).ok(),
        network_status: Regex::new(_NETWORK_STATUS_RE).ok(),
    })
}

/// Result of classifying one failed testcase.
#[derive(Debug, Clone, PartialEq)]
pub struct FailureClassification {
    pub category: String,
    pub confidence: f64,
    pub rationale: String,
    pub signals: Vec<String>,
}

impl FailureClassification {
    /// Compact classification fields dict (dataclass field order: category,
    /// confidence, rationale, signals).
    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("category".to_string(), Value::String(self.category.clone()));
        out.insert(
            "confidence".to_string(),
            Value::Number(crate::utils::py_json::number_from_f64_py(self.confidence)),
        );
        out.insert("rationale".to_string(), Value::String(self.rationale.clone()));
        out.insert(
            "signals".to_string(),
            Value::Array(self.signals.iter().map(|s| Value::String(s.clone())).collect()),
        );
        Value::Object(out)
    }
}

/// `_match_category`: return the names of all signals whose pattern matches
/// text (table order preserved).
fn _match_category(text: &str, patterns: &[Sig]) -> Vec<String> {
    patterns
        .iter()
        .filter(|sig| sig.matches(text))
        .map(|sig| sig.name.to_string())
        .collect()
}

/// `_head_tail`: keep the head and tail of huge evidence text, eliding the
/// middle (character semantics like Python).
fn _head_tail(text: &str) -> String {
    let head_limit = EVIDENCE_HEAD_LIMIT;
    let tail_limit = EVIDENCE_TAIL_LIMIT;
    let len = pycompat::py_char_len(text);
    if len <= head_limit + tail_limit + pycompat::py_char_len(_EVIDENCE_ELISION_MARKER) {
        return text.to_string();
    }
    let head = pycompat::py_slice_chars(text, 0, head_limit);
    let tail_start = len - tail_limit;
    let tail = pycompat::py_slice_chars(text, tail_start, len);
    format!("{}{}{}", head, _EVIDENCE_ELISION_MARKER, tail)
}

fn matches_for(text: &str) -> Vec<(&'static str, Vec<String>)> {
    let tables = classifiers();
    vec![
        (CATEGORY_ENVIRONMENT, _match_category(text, &tables.environment)),
        (CATEGORY_CONTRACT_VIOLATION, _match_category(text, &tables.contract)),
        (CATEGORY_TEST_FRAGILITY, _match_category(text, &tables.fragility)),
        (CATEGORY_PRODUCT_BUG, _match_category(text, &tables.product)),
    ]
}

/// `_build_classification`: pick the winning category by priority and score
/// its confidence.
fn _build_classification(matches: Vec<(&'static str, Vec<String>)>) -> FailureClassification {
    let winner = CATEGORY_PRIORITY.iter().find_map(|category| {
        matches
            .iter()
            .find(|(cat, list)| cat == category && !list.is_empty())
            .map(|(_, list)| (*category, list.clone()))
    });
    let Some((category, matched)) = winner else {
        return FailureClassification {
            category: CATEGORY_UNCLASSIFIED.to_string(),
            confidence: UNCLASSIFIED_CONFIDENCE,
            rationale: "No known failure signals matched the provided evidence.".to_string(),
            signals: Vec::new(),
        };
    };
    let tables = classifiers();
    let base_count = match category {
        CATEGORY_ENVIRONMENT => tables.environment.len(),
        CATEGORY_CONTRACT_VIOLATION => tables.contract.len(),
        CATEGORY_TEST_FRAGILITY => tables.fragility.len(),
        _ => tables.product.len(),
    };
    let total = base_count
        + if matched.iter().any(|s| s == "element_not_found_page_loaded") {
            1
        } else {
            0
        };
    let raw_score = if total == 0 {
        0.0
    } else {
        matched.len() as f64 / total as f64
    };
    let confidence = raw_score.max(MIN_CONFIDENCE).min(MAX_CONFIDENCE);
    FailureClassification {
        category: category.to_string(),
        confidence,
        rationale: format!(
            "{} {} signal(s) matched: {}.",
            matched.len(),
            category,
            matched.join(", ")
        ),
        signals: matched,
    }
}

/// `_read_tail_lines`: read the last `limit` lines of a file; never raises.
/// Upstream opens with `errors="replace"` (invalid bytes become U+FFFD) and
/// universal newline translation; both are reproduced.
fn _read_tail_lines(network_log_path: &str, limit: usize) -> Vec<String> {
    match std::fs::read(network_log_path) {
        Ok(bytes) => {
            let content = String::from_utf8_lossy(&bytes);
            let normalized = content.replace("\r\n", "\n").replace('\r', "\n");
            let mut lines: Vec<String> = normalized
                .split_inclusive('\n')
                .map(str::to_string)
                .collect();
            if lines.len() > limit {
                lines = lines.split_off(lines.len() - limit);
            }
            lines
        }
        Err(err) => {
            crate::log_warn!("Could not read network log {}: {}", network_log_path, err);
            Vec::new()
        }
    }
}

/// `_network_signals`: derive extra classification signals from a network log
/// (JSON lines). Many 5xx/4xx responses boost contract_violation; a log where
/// no request completed successfully boosts environment.
fn _network_signals(network_log_path: &str) -> Vec<(&'static str, Vec<&'static str>)> {
    let mut total = 0i64;
    let mut success = 0i64;
    let mut client_errors = 0i64;
    let mut server_errors = 0i64;
    let status_re = classifiers().network_status.clone();
    for line in _read_tail_lines(network_log_path, NETWORK_TAIL_LINES) {
        let Some(captures) = status_re.as_ref().and_then(|re| re.captures(&line)) else {
            continue;
        };
        let Some(status_text) = captures.get(1) else { continue };
        let Ok(status) = status_text.as_str().parse::<i64>() else { continue };
        total += 1;
        if (200..400).contains(&status) {
            success += 1;
        } else if (400..500).contains(&status) {
            client_errors += 1;
        } else if (500..600).contains(&status) {
            server_errors += 1;
        }
    }

    let mut signals: Vec<(&'static str, Vec<&'static str>)> = Vec::new();
    if server_errors > 0 {
        signals.push((CATEGORY_CONTRACT_VIOLATION, vec!["network_5xx_responses"]));
    }
    // A single stray 4xx in an otherwise healthy tail (favicon 404, analytics
    // 429, third-party widgets) is noise, not a contract breach: only report
    // the 4xx boost when 4xx responses dominate the tail or real 5xx also
    // occurred.
    if server_errors > 0 || client_errors * 3 >= total {
        if let Some(entry) = signals
            .iter_mut()
            .find(|(category, _)| *category == CATEGORY_CONTRACT_VIOLATION)
        {
            entry.1.push("network_4xx_responses");
        } else {
            signals.push((CATEGORY_CONTRACT_VIOLATION, vec!["network_4xx_responses"]));
        }
    }
    if total > 0 && success == 0 && client_errors == 0 && server_errors == 0 {
        signals.push((CATEGORY_ENVIRONMENT, vec!["network_no_successful_requests"]));
    }
    if !signals.is_empty() {
        let rendered: Vec<String> = signals
            .iter()
            .map(|(category, names)| format!("'{}': {:?}", category, names))
            .collect();
        crate::log_info!(
            "Network log {} boosted signals: {{{}}}",
            network_log_path,
            rendered.join(", ")
        );
    }
    signals
}

/// Port of `classify_failure`: classify a failure from raw evidence strings
/// using heuristic signals. The arguments are the already-`str()`-coerced
/// evidence fields (empty strings are falsy and skipped).
pub fn classify_failure(
    failure_message: &str,
    final_response: &str,
    assert_summary: &str,
    network_log_path: Option<&str>,
    planner_thoughts: &str,
) -> FailureClassification {
    let parts: Vec<&str> = [
        failure_message,
        final_response,
        assert_summary,
        planner_thoughts,
    ]
    .iter()
    .copied()
    .filter(|part| !part.is_empty())
    .collect();
    let text = _head_tail(&parts.join(" \n "));
    let mut matches = matches_for(&text);
    let tables = classifiers();

    // A timeout that is really "waiting for locator(...) to be visible" is
    // selector fragility, not infra: drop the plain environment signal before
    // the priority order can mask the fragility signal with it. expect()-
    // assertion waits strip the environment timeout but let the already
    // matched assertion_failed signal win for product_bug.
    let wait_for_element_hit = tables
        .wait_for_element
        .as_ref()
        .and_then(|re| re.is_match(&text).ok())
        .unwrap_or(false);
    let assertion_wait_hit = tables
        .assertion_wait
        .as_ref()
        .and_then(|re| re.is_match(&text).ok())
        .unwrap_or(false);
    if matches[2]
        .1
        .iter()
        .any(|s| s == "timeout_waiting_for_element")
        || wait_for_element_hit
        || assertion_wait_hit
    {
        if matches[0].1.iter().any(|s| s == "timeout") {
            matches[0].1.retain(|s| s != "timeout");
            if !matches[2]
                .1
                .iter()
                .any(|s| s == "timeout_waiting_for_element")
                && !assertion_wait_hit
            {
                matches[2].1.push("timeout_waiting_for_element".to_string());
            }
        }
    }

    // "Element not found" only means fragility when the page itself rendered.
    if matches[2].1.iter().any(|s| s == "element_not_found") {
        let page_loaded_hit = tables
            .page_loaded
            .as_ref()
            .and_then(|re| re.is_match(final_response).ok())
            .unwrap_or(false);
        if page_loaded_hit {
            matches[2].1.push("element_not_found_page_loaded".to_string());
        }
    }

    if let Some(path) = network_log_path {
        for (category, signal_names) in _network_signals(path) {
            if let Some(entry) = matches.iter_mut().find(|(cat, _)| *cat == category) {
                for name in signal_names {
                    if !entry.1.iter().any(|s| s == name) {
                        entry.1.push(name.to_string());
                    }
                }
            }
        }
    }

    _build_classification(matches)
}

/// `_resolve_network_log_path`: resolve the Network Logs property to an
/// existing file, best effort.
pub fn resolve_network_log_path(value: &str, proofs_dir: Option<&str>) -> Option<String> {
    if !value.is_empty() && std::path::Path::new(value).is_file() {
        return Some(value.to_string());
    }
    if let Some(dir) = proofs_dir {
        if std::path::Path::new(dir).is_dir() {
            let mut candidates: Vec<String> = Vec::new();
            if !value.is_empty() {
                candidates.push(join_path(dir, pycompat::py_basename(value)));
            }
            candidates.push(join_path(dir, "network_logs.json"));
            for candidate in candidates {
                if std::path::Path::new(&candidate).is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

fn join_path(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{}{}", dir, name)
    } else {
        format!("{}/{}", dir, name)
    }
}

fn emit_safely(on_event: Option<&EventCallback>, event: Value) {
    if let Some(on_event) = on_event {
        // Upstream swallows callback exceptions with a warning; the closure
        // signature cannot throw.
        on_event(&event);
    }
}

/// Port of `classify_failure_with_context`: classify one `parse_junit_testcases`
/// dict, boosting with its network log. (Upstream keeps the body synchronous
/// behind an async signature; the port is synchronous.) The network log path
/// comes from the case properties ("Network Logs") and only the tail of the
/// file is read. Non-string property values are `str()`-coerced here (upstream
/// would raise inside `os.path.isfile`).
pub fn classify_failure_with_context(
    case: &Value,
    proofs_dir: Option<&str>,
    on_event: Option<&EventCallback>,
) -> Result<FailureClassification, HerculesError> {
    let network_logs_raw = prop_lookup(case, "Network Logs")?;
    let network_logs_value = match network_logs_raw {
        Some(v) if pycompat::py_truthy(v) => pycompat::py_str(v),
        _ => String::new(),
    };
    let network_log_path = resolve_network_log_path(&network_logs_value, proofs_dir);
    let classification = classify_failure(
        &first_truthy_field(case, &["failure_message"])?,
        &first_truthy_field(case, &["final_response", "system_out"])?,
        &first_truthy_field(case, &["assert_summary", "@properties:Assert Summary"])?,
        network_log_path.as_deref(),
        &first_truthy_field(case, &["planner_thoughts", "@properties:Planner Thoughts"])?,
    );
    emit_safely(
        on_event,
        event_value(
            "failure_classified",
            &first_truthy_field(case, &["name"])?,
            &format!(
                "{} (confidence={:.2})",
                classification.category, classification.confidence
            ),
            "ok",
        ),
    );
    Ok(classification)
}

/// Port of `classify_case`: sync, pure wrapper — classify using only the case
/// dict fields (no files). Falsy fields are skipped (`x or ""` semantics);
/// non-string truthy fields are `str()`-coerced.
pub fn classify_case(case: &Value) -> Result<FailureClassification, HerculesError> {
    Ok(classify_failure(
        &first_truthy_field(case, &["failure_message"])?,
        &first_truthy_field(case, &["final_response", "system_out"])?,
        &first_truthy_field(case, &["assert_summary", "@properties:Assert Summary"])?,
        None,
        &first_truthy_field(case, &["planner_thoughts", "@properties:Planner Thoughts"])?,
    ))
}

/// `case.get(key) or ...` chain; `"@properties:Key"` entries consult
/// `case["properties"].get("Key", "")` lazily and raise `AttributeError` for
/// truthy non-dict properties exactly like upstream.
fn first_truthy_field(case: &Value, keys: &[&str]) -> Result<String, HerculesError> {
    for key in keys {
        if let Some(stripped) = key.strip_prefix("@properties:") {
            let value = prop_lookup(case, stripped)?;
            if let Some(value) = value {
                if pycompat::py_truthy(value) {
                    return Ok(pycompat::py_str(value));
                }
            }
        } else if let Some(value) = case.get(key) {
            if pycompat::py_truthy(value) {
                return Ok(pycompat::py_str(value));
            }
        }
    }
    Ok(String::new())
}

/// `(case.get("properties") or {}).get(key, "")` — a truthy non-dict
/// `properties` raises `AttributeError` like upstream's `.get` call.
fn prop_lookup<'a>(case: &'a Value, key: &str) -> Result<Option<&'a Value>, HerculesError> {
    let Some(properties) = case.get("properties") else {
        return Ok(None);
    };
    if !pycompat::py_truthy(properties) {
        return Ok(None);
    }
    match properties {
        Value::Object(map) => Ok(map.get(key)),
        other => Err(HerculesError::attribute_error(format!(
            "'{}' object has no attribute 'get'",
            pycompat::py_type_name(other)
        ))),
    }
}

fn event_value(kind: &str, canonical_name: &str, detail: &str, status: &str) -> Value {
    let mut event = Map::new();
    event.insert("kind".to_string(), Value::String(kind.to_string()));
    event.insert("canonical_name".to_string(), Value::String(canonical_name.to_string()));
    event.insert("detail".to_string(), Value::String(detail.to_string()));
    event.insert("status".to_string(), Value::String(status.to_string()));
    Value::Object(event)
}

/// `classify_case` and return `(compact classification fields dict, markdown)`.
pub fn classify_case_value(v: &Value) -> Result<(Value, String), HerculesError> {
    let classification = classify_case(v)?;
    Ok((classification.to_value(), format_classification_markdown(&classification)))
}

/// Port of `format_classification_markdown`: render a classification as a
/// short markdown block.
pub fn format_classification_markdown(c: &FailureClassification) -> String {
    let signals = if c.signals.is_empty() {
        "(none)".to_string()
    } else {
        c.signals
            .iter()
            .map(|signal| format!("`{}`", signal))
            .collect::<Vec<_>>()
            .join(", ")
    };
    [
        format!("### Failure classification: `{}`", c.category),
        format!("- **Confidence:** {:.2}", c.confidence),
        format!("- **Rationale:** {}", c.rationale),
        format!("- **Signals:** {}", signals),
    ]
    .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_environment_categories_and_priority_masking() {
        let c = classify_failure("Connection refused by peer", "", "", None, "");
        assert_eq!(c.category, "environment");
        assert_eq!(c.signals, vec!["connection_refused"]);
        // 1/9 raw score clamps up to MIN_CONFIDENCE.
        assert_eq!(c.confidence, MIN_CONFIDENCE);
        assert!(c.rationale.contains("1 environment signal(s) matched"));

        // Mixed evidence: environment wins over contract (priority order).
        let c2 = classify_failure("connection refused; HTTP 404 received", "", "", None, "");
        assert_eq!(c2.category, "environment");
        assert!(!c2.signals.contains(&"http_status_code".to_string()));

        // Contract wins over product bug when mixed.
        let c3 = classify_failure("HTTP 404; assertion failed", "", "", None, "");
        assert_eq!(c3.category, "contract_violation");
        assert!(c3.signals.contains(&"http_status_code".to_string()));

        // Unclassified: fixed low confidence.
        let c4 = classify_failure("nothing recognizable here", "", "", None, "");
        assert_eq!(c4.category, "unclassified");
        assert_eq!(c4.signals, Vec::<String>::new());
        assert_eq!(c4.confidence, UNCLASSIFIED_CONFIDENCE);
        assert_eq!(c4.rationale, "No known failure signals matched the provided evidence.");
    }

    #[test]
    fn test_timeout_reclassification_paths() {
        // Plain infra timeout stays environment.
        let c = classify_failure("Operation timed out after 30s", "", "", None, "");
        assert_eq!(c.category, "environment");
        assert!(c.signals.contains(&"timeout".to_string()));

        // A bare kwarg mention ("timeout=30") is not an environment signal.
        let c2 = classify_failure("call_site(query, timeout=30) returned", "", "", None, "");
        assert_ne!(c2.category, "environment");
        assert!(!c2.signals.contains(&"timeout".to_string()));

        // Playwright multiline wait clause: fragility, not environment.
        let c3 = classify_failure("Timeout 30000ms exceeded.\nwaiting for locator('#submit') to be visible", "", "", None, "");
        assert_eq!(c3.category, "test_fragility");
        assert!(c3.signals.contains(&"timeout_waiting_for_element".to_string()));
        assert!(!c3.signals.contains(&"timeout".to_string()));

        // to_be_visible underscore form.
        let c4 = classify_failure("timeout\nto_be_visible failed", "", "", None, "");
        assert_eq!(c4.category, "test_fragility");

        // expect()-assertion wait: environment timeout stripped, product wins.
        let c5 = classify_failure("Timeout 5000ms exceeded.\nwaiting for expect(locator).to_have_url('x')", "", "", None, "");
        assert_eq!(c5.category, "product_bug");
        assert!(c5.signals.contains(&"assertion_failed".to_string()));
        assert!(!c5.signals.contains(&"timeout".to_string()));
        assert!(!c5.signals.contains(&"timeout_waiting_for_element".to_string()));
    }

    #[test]
    fn test_element_not_found_needs_page_loaded_and_confidence_cap() {
        // Without page evidence: element_not_found alone -> fragility, raw
        // 1/8 clamped to MIN_CONFIDENCE.
        let c = classify_failure("element not found", "", "", None, "");
        assert_eq!(c.category, "test_fragility");
        assert_eq!(c.confidence, MIN_CONFIDENCE);

        // With "page loaded" evidence the extra synthetic signal is counted
        // (2 matched / (8 + 1) total, raw 0.22 still clamps to MIN).
        let c2 = classify_failure("element not found", "page was loaded and rendered", "", None, "");
        assert_eq!(c2.category, "test_fragility");
        assert!(c2.signals.contains(&"element_not_found_page_loaded".to_string()));
        assert_eq!(c2.confidence, MIN_CONFIDENCE);
        // ... but only when the final_response carries it.
        let c3 = classify_failure("element not found", "", "page was loaded", None, "");
        assert!(!c3.signals.contains(&"element_not_found_page_loaded".to_string()));

        // All nine environment signals -> capped at 0.95.
        let evidence = "connection refused; net::err_x; name resolution failed getaddrinfo dns; \
            proxy; ssl certificate verify failed; playwright install / executable doesn't exist \
            failed to launch; target page closed target crashed; navigation aborted; operation timed out";
        let c4 = classify_failure(evidence, "", "", None, "");
        assert_eq!(c4.category, "environment");
        assert_eq!(c4.confidence, MAX_CONFIDENCE);
    }

    #[test]
    fn test_product_bug_signals_and_huge_evidence() {
        // "Expected status ..." would match the CONTRACT status_code_mention
        // signal and win the priority race; plain expected/but phrasing is a
        // product_bug signal.
        let c = classify_failure("Expected value X but found Y; assertion failed", "", "", None, "");
        assert_eq!(c.category, "product_bug");
        assert!(c.signals.contains(&"expected_but_found".to_string()));
        assert!(c.signals.contains(&"assertion_failed".to_string()));

        // Contract phrasing outranks product signals.
        let c_contract = classify_failure("Expected status 200 but got error banner", "", "", None, "");
        assert_eq!(c_contract.category, "contract_violation");

        // Huge evidence keeps the same category (head+tail elision keeps the
        // head where the signal lives).
        let filler = "x".repeat(200_000);
        let huge = format!("connection refused{}{}", filler, filler);
        let c2 = classify_failure(&huge, "", "", None, "");
        assert_eq!(c2.category, "environment");
        assert!(c2.signals.contains(&"connection_refused".to_string()));

        // A signal hidden exclusively in the elided middle is NOT found
        // (same as upstream; unclassified apart from the empty-log quirk
        // does not apply when no network log is given).
        let hidden = format!("{}connection refused{}", filler, filler);
        let c3 = classify_failure(&hidden, "", "", None, "");
        assert_eq!(c3.category, "unclassified");
    }

    #[test]
    fn test_network_log_boosting() {
        let dir = std::env::temp_dir().join("hercules_classifier_tests");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("network_logs.json");
        // All 5xx -> contract via both network signals.
        std::fs::write(
            &path,
            "{\"status\": 500}\n{\"status\": 502}\n{\"status\": 404}\n{\"status\": 200}\n",
        )
        .unwrap();
        let c = classify_failure("assertion failed", "", "", Some(path.to_str().unwrap()), "");
        assert_eq!(c.category, "contract_violation");
        assert!(c.signals.contains(&"network_5xx_responses".to_string()));
        assert!(c.signals.contains(&"network_4xx_responses".to_string()));

        // One stray 4xx among healthy responses: no contract boost.
        std::fs::write(
            &path,
            "{\"status\": 200}\n{\"status\": 200}\n{\"status\": 200}\n{\"status\": 200}\n{\"status\": 404}\n",
        )
        .unwrap();
        let c2 = classify_failure("nothing", "", "", Some(path.to_str().unwrap()), "");
        assert_ne!(c2.category, "contract_violation");

        // 404 storm dominates the tail -> contract boost.
        std::fs::write(
            &path,
            "{\"status\": 404}\n{\"status\": 404}\n{\"status\": 404}\n{\"status\": 404}\n{\"status\": 200}\n",
        )
        .unwrap();
        let c3 = classify_failure("nothing", "", "", Some(path.to_str().unwrap()), "");
        assert_eq!(c3.category, "contract_violation");
        assert!(c3.signals.contains(&"network_4xx_responses".to_string()));

        // No successful request at all -> environment boost.
        std::fs::write(&path, "{\"status\": 0}\nrandom line\n").unwrap();
        let c4 = classify_failure("nothing", "", "", Some(path.to_str().unwrap()), "");
        assert_eq!(c4.category, "environment");
        assert!(c4.signals.contains(&"network_no_successful_requests".to_string()));

        // Missing file degrades gracefully without crashing. Upstream quirk
        // preserved verbatim: `client_errors * 3 >= total` is 0 >= 0 for an
        // empty log, so the 4xx contract boost fires even here.
        let c5 = classify_failure("nothing", "", "", Some("/tmp/definitely_missing_net.log"), "");
        assert_eq!(c5.category, "contract_violation");
        assert_eq!(c5.signals, vec!["network_4xx_responses"]);
        let c6 = classify_failure("net::ERR_NAME_NOT_RESOLVED", "", "", Some("/tmp/definitely_missing_net.log"), "");
        assert_eq!(c6.category, "environment");
        assert!(c6.signals.contains(&"name_resolution".to_string()));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_classify_case_wrapper_and_non_string_coercion() {
        // Pure wrapper: system_out fallback and properties lookup.
        let case = json!({
            "name": "test_login",
            "system_out": "assertion failed",
            "properties": {"Assert Summary": "Expected True but got False"}
        });
        let c = classify_case(&case).unwrap();
        assert_eq!(c.category, "product_bug");
        assert!(c.signals.contains(&"assertion_failed".to_string()));
        assert!(c.signals.contains(&"expected_but_found".to_string()));

        // Non-string truthy fields are str()-coerced: 404 keeps matching.
        let case2 = json!({"failure_message": 404});
        let c2 = classify_case(&case2).unwrap();
        assert!(c2.signals.contains(&"http_status_code".to_string()));

        // Falsy non-strings are skipped (0 contributes no evidence).
        let case3 = json!({"failure_message": 0, "final_response": ""});
        let c3 = classify_case(&case3).unwrap();
        assert_eq!(c3.category, "unclassified");

        // Truthy non-dict properties -> AttributeError (upstream .get crash).
        let case4 = json!({"assert_summary": "", "properties": [1, 2]});
        let err = classify_case(&case4).unwrap_err();
        assert_eq!(err.class(), "AttributeError");
        assert!(err.message().contains("has no attribute 'get'"));

        // Truthy assert_summary AND planner_thoughts: the bad properties dict
        // is never consulted (Python laziness preserved).
        let case5 = json!({
            "assert_summary": "assertion failed",
            "planner_thoughts": "planning looked fine",
            "properties": [1, 2]
        });
        assert_eq!(classify_case(&case5).unwrap().category, "product_bug");

        // Markdown rendering.
        let (fields, markdown) = classify_case_value(&case).unwrap();
        assert_eq!(fields["category"], "product_bug");
        assert!(markdown.starts_with("### Failure classification: `product_bug`"));
        assert!(markdown.contains("- **Confidence:** 0."));
        assert!(markdown.contains("`assertion_failed`"));
    }

    #[test]
    fn test_classify_failure_with_context_resolves_logs() {
        let dir = std::env::temp_dir().join("hercules_classifier_context");
        let _ = std::fs::create_dir_all(&dir);
        let log_path = dir.join("network_logs.json");
        std::fs::write(&log_path, "{\"status\": 500}\n").unwrap();
        let case = json!({
            "name": "c",
            "failure_message": "nothing specific",
            "properties": {"Network Logs": log_path.to_string_lossy()}
        });
        let events: std::sync::Arc<std::sync::Mutex<Vec<Value>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = events.clone();
        let callback: EventCallback = std::sync::Arc::new(move |event: &Value| {
            sink.lock().map(|mut list| list.push(event.clone())).ok();
        });
        let c = classify_failure_with_context(&case, Some(dir.to_str().unwrap()), Some(&callback))
            .unwrap();
        assert_eq!(c.category, "contract_violation");
        let list = events.lock().map(|l| l.clone()).unwrap_or_default();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["kind"], "failure_classified");
        assert_eq!(list[0]["canonical_name"], "c");
        let _ = std::fs::remove_file(&log_path);
    }
}
