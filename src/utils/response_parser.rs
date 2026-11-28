#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/utils/response_parser.py`.
//!
//! Parses LLM/browser-agent responses into planner-shaped JSON objects:
//! ```json fences```, balanced-JSON candidate scanning (string-aware and
//! bounded), plain-text terminal answers (PASS/FAIL verdicts, canonical
//! Success/Error sections, terminate marker) and a best-effort salvage
//! path for malformed JSON.
//!
//! Documented adaptations:
//! - Python `json.loads` accepts `NaN`/`Infinity`/`-Infinity`; serde_json
//!   rejects them, so such text falls into the salvage path (same net
//!   behavior for planner dicts that never carry bare NaN/Infinity).
//! - `logger.warning/debug` message text is preserved via the crate macros;
//!   the embedded `json.loads` error string differs (serde_json message).
//! - The return is `serde_json::Value`: upstream annotates the return as
//!   dict but effectively returns whatever `json.loads` produced (e.g. the
//!   string `"terminate"`); callers assume an object.

use serde_json::{Map, Value};

const JSON_SCAN_CHAR_BUDGET: usize = 1_000_000;
const JSON_SCAN_MAX_CANDIDATES: usize = 64;

/// Keys that mark a JSON object as a planner decision.
const PLANNER_KEYS: [&str; 5] = [
    "plan",
    "next_step",
    "terminate",
    "final_response",
    "target_helper",
];

/// Plain-text terminal answers emitted by navigation helpers.
pub const TERMINATE_TASK_MARKER: &str = "##TERMINATE TASK##";

/// A verdict prefix needs a separator right after PASS/FAIL so a legend line
/// like "PASS/FAIL legend: ..." is not read as terminal. Copied verbatim
/// from upstream (case-insensitive match at string start).
const TERMINAL_STATUS_PATTERN: &str = r"^\s*(PASS|FAIL)\s*[:\-–—]";

const TERMINAL_FAILURE_MARKERS: [&str; 5] = [
    "[error]",
    "[tool error]",
    "incomplete",
    "uncertain",
    "max nav rounds",
];

/// `_canonical_section_content(text, header)`: non-empty trimmed content
/// under a `### <header>:` section, or "".
fn canonical_section_content(text: &str, header: &str) -> String {
    // re.finditer(rf"### {re.escape(header)}:[ \t]*", text, re.IGNORECASE)
    let pattern = format!("### {}:[ \t]*", regex::escape(header));
    let re = match regex::RegexBuilder::new(&pattern)
        .case_insensitive(true)
        .build()
    {
        Ok(re) => re,
        Err(_) => return String::new(),
    };
    for match_ in re.find_iter(text) {
        let rest = &text[match_.end()..];
        // A terminate marker bounds the section.
        let body = match rest.find(TERMINATE_TASK_MARKER) {
            Some(marker_index) => &rest[..marker_index],
            None => rest,
        };
        let body = match body.find("\n###") {
            Some(pos) => &body[..pos],
            None => body,
        };
        let content = body.replace(TERMINATE_TASK_MARKER, "").trim().to_string();
        if !content.is_empty() {
            return content;
        }
    }
    String::new()
}

/// `_parse_terminal_text(message)`: normalize a plain-text terminal helper
/// answer into planner-shaped fields; messages without any terminal signal
/// return an empty object.
fn parse_terminal_text(message: &str) -> Map<String, Value> {
    let stripped = message.trim();
    // The pattern is a compile-time constant known to be valid; a build
    // failure is impossible, so a None match is equivalent.
    let status_match = regex::RegexBuilder::new(TERMINAL_STATUS_PATTERN)
        .case_insensitive(true)
        .build()
        .ok()
        .and_then(|re| re.captures(stripped));
    let success_content = canonical_section_content(stripped, "Success");
    let error_content = canonical_section_content(stripped, "Error or Uncertainty");
    let has_terminate_marker = stripped.contains(TERMINATE_TASK_MARKER);
    if status_match.is_none() && !has_terminate_marker && success_content.is_empty() && error_content.is_empty()
    {
        return Map::new();
    }
    let final_response_raw = stripped.replace(TERMINATE_TASK_MARKER, "").trim().to_string();
    let final_response = if final_response_raw.is_empty() {
        stripped.to_string()
    } else {
        final_response_raw
    };
    let mut terminal_response = Map::new();
    terminal_response.insert("terminate".to_string(), Value::from("yes"));
    terminal_response.insert("final_response".to_string(), Value::from(final_response.as_str()));
    let whole_message_failure_marker = TERMINAL_FAILURE_MARKERS
        .iter()
        .any(|m| final_response.to_lowercase().contains(m));
    if !success_content.is_empty() || !error_content.is_empty() {
        // Canonical verdict sections: an Error-or-Uncertainty section wins
        // over a Success one (conservative).
        let success_failure_marker = TERMINAL_FAILURE_MARKERS
            .iter()
            .any(|m| success_content.to_lowercase().contains(m));
        let is_passed = !success_content.is_empty() && error_content.is_empty() && !success_failure_marker;
        terminal_response.insert("is_assert".to_string(), Value::Bool(true));
        terminal_response.insert("is_passed".to_string(), Value::Bool(is_passed));
        terminal_response.insert("assert_summary".to_string(), Value::from(final_response.as_str()));
        return terminal_response;
    }
    let status: String = match &status_match {
        Some(caps) => caps.get(1).map(|g| g.as_str().to_uppercase()).unwrap_or_default(),
        None => String::new(),
    };
    if !status.is_empty() || whole_message_failure_marker {
        let is_passed = status == "PASS" && !whole_message_failure_marker;
        terminal_response.insert("is_assert".to_string(), Value::Bool(true));
        terminal_response.insert("is_passed".to_string(), Value::Bool(is_passed));
        terminal_response.insert("assert_summary".to_string(), Value::from(final_response.as_str()));
    }
    terminal_response
}

fn scan_json_candidates(message: &str) -> Vec<String> {
    let mut json_candidates: Vec<String> = Vec::new();
    let mut scanned: usize = 0;
    let byte_len = message.len();
    let mut start_byte = 0usize;
    while start_byte < byte_len {
        let brace_offset = match message[start_byte..].find('{') {
            Some(off) => start_byte + off,
            None => break,
        };
        if json_candidates.len() >= JSON_SCAN_MAX_CANDIDATES || scanned >= JSON_SCAN_CHAR_BUDGET {
            break;
        }
        let start = brace_offset;
        let mut depth: i64 = 0;
        let mut in_string = false;
        let mut escaped = false;
        let mut end_byte: Option<usize> = None;
        for (i, ch) in message[start..].char_indices() {
            scanned += 1;
            let i = start + i;
            if in_string {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_string = false;
                }
                continue;
            }
            match ch {
                '"' => in_string = true,
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        // message[start : i + 1] inclusive of this char.
                        end_byte = Some(i + ch.len_utf8());
                        break;
                    }
                }
                _ => {}
            }
        }
        if let Some(end) = end_byte {
            json_candidates.push(message[start..end].to_string());
        }
        start_byte = brace_offset + 1;
    }
    json_candidates
}

/// `_last_planner_object(message)`: the last complete JSON object that looks
/// like a planner response, or None.
fn last_planner_object(message: &str) -> Option<Map<String, Value>> {
    for candidate in scan_json_candidates(message).into_iter().rev() {
        // Parse candidate JSON objects with Python-compatible `NaN`/`Infinity` support.
        let parsed_candidate: Value = match crate::utils::py_json::parse(&candidate) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if let Value::Object(obj) = parsed_candidate {
            if PLANNER_KEYS.iter().any(|key| obj.contains_key(*key)) {
                return Some(obj);
            }
        }
    }
    None
}

/// `parse_response(message)` — parse the response from the browser agent
/// and return it as JSON.
pub fn parse_response(message: &str) -> Value {
    if message.is_empty() || message.trim().is_empty() {
        return Value::Object(Map::new());
    }

    // Check if message is wrapped in ```json ``` blocks
    let mut message = message.to_string();
    if message.contains("```json") {
        let start_idx = message.find("```json").unwrap_or(0) + 7;
        // message.find("```", start_idx + 7) — search from that offset.
        let search_from = start_idx + 7;
        let end_idx = if search_from <= message.len() {
            message[search_from..].find("```").map(|off| search_from + off)
        } else {
            None
        };
        message = match end_idx {
            Some(end) => message[start_idx..end].to_string(),
            None => {
                let upper = message
                    .char_indices()
                    .next_back()
                    .map(|(i, _)| i)
                    .unwrap_or(0);
                if start_idx < upper {
                    message[start_idx..upper].to_string()
                } else {
                    String::new()
                }
            }
        };
    } else {
        // Original handling for ``` blocks
        if message.starts_with("```") {
            message = message[3..].to_string();
        }
        if message.ends_with("```") {
            message = message[..message.len() - 3].to_string();
        }
        if message.starts_with("json") {
            message = message[4..].to_string();
        }
    }

    let mut message = message.trim().to_string();

    // Intact-first attempt: the repair pass rewrites escape sequences, so a
    // valid response containing "\\n" inside string values would be
    // corrupted. Only attempted when a backslash is present.
    if message.contains('\\') {
        if let Some(intact_json) = last_planner_object(&message) {
            return Value::Object(intact_json);
        }
    }

    message = message.replace("\\n", "\n");
    message = message.replace('\n', " ");

    // Find all top-level JSON objects and take the last one (most recent
    // planner response).
    let json_candidates = scan_json_candidates(&message);
    let chosen: Option<String> = if !json_candidates.is_empty() {
        let mut chosen = None;
        for candidate in json_candidates.iter().rev() {
            let parsed_candidate: Value = match crate::utils::py_json::parse(candidate) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if let Value::Object(obj) = parsed_candidate {
                if PLANNER_KEYS.iter().any(|key| obj.contains_key(*key)) {
                    chosen = Some(candidate.clone());
                    break;
                }
            }
        }
        Some(chosen.unwrap_or_else(|| json_candidates.last().cloned().unwrap_or_default()))
    } else {
        if !PLANNER_KEYS.iter().any(|key| message.contains(key)) {
            // No JSON anywhere: a plain-text terminal answer still carries
            // the final outcome.
            let terminal_response = parse_terminal_text(&message);
            if !terminal_response.is_empty() {
                return Value::Object(terminal_response);
            }
            crate::log_debug!(
                "Skipping non-JSON response parsing for message: {}",
                char_prefix(&message, 200)
            );
            return Value::Object(Map::new());
        }
        None
    };

    let message_for_parse: String = chosen.unwrap_or(message.clone());

    match crate::utils::py_json::parse(&message_for_parse) {
        Ok(v) => v,
        Err(_) => {
            crate::log_warn!(
                "LLM response was not properly formed JSON. Will try to use it as is. LLM response: \"{}\". Error: invalid json",
                char_prefix(&message_for_parse, 200)
            );

            let mut json_response = Map::new();
            if message_for_parse.contains("plan") && message_for_parse.contains("next_step") {
                let start = message_for_parse.find("plan").unwrap_or(0) + "plan".len();
                let end = message_for_parse.find("next_step").unwrap_or(start);
                // "plan"/"next_step" are ASCII, so both bounds are char
                // boundaries even in multibyte messages.
                let slice = if start <= end {
                    &message_for_parse[start..end]
                } else {
                    ""
                };
                json_response.insert("plan".to_string(), Value::from(slice.replace('"', "").trim()));
            }
            if message_for_parse.contains("next_step") && message_for_parse.contains("terminate") {
                let start = message_for_parse.find("next_step").unwrap_or(0) + "next_step".len();
                let end = message_for_parse.find("terminate").unwrap_or(start);
                let slice = if start <= end {
                    &message_for_parse[start..end]
                } else {
                    ""
                };
                json_response.insert(
                    "next_step".to_string(),
                    Value::from(slice.replace('"', "").trim()),
                );
            }
            if message_for_parse.contains("terminate") && message_for_parse.contains("final_response") {
                let start = message_for_parse.find("terminate").unwrap_or(0) + "terminate".len();
                let end = message_for_parse.find("final_response").unwrap_or(start);
                let matched_string = if start <= end {
                    message_for_parse[start..end].replace('"', "").trim().to_string()
                } else {
                    String::new()
                };
                let terminate_value = if matched_string.contains("yes") { "yes" } else { "no" };
                json_response.insert("terminate".to_string(), Value::from(terminate_value));

                let start = message_for_parse.find("final_response").unwrap_or(0) + "final_response".len();
                // Python `message[start:-1]`: the upper bound excludes the
                // last *character*, so it is the byte index where the last
                // char starts — not len()-1, a byte offset that can split a
                // multibyte char (panic). start lands right after the ASCII
                // "final_response" token, so both bounds are char boundaries.
                let end = message_for_parse
                    .char_indices()
                    .next_back()
                    .map(|(i, _)| i)
                    .unwrap_or(0);
                let slice = if start <= end {
                    &message_for_parse[start..end]
                } else {
                    ""
                };
                json_response.insert(
                    "final_response".to_string(),
                    Value::from(slice.replace('"', "").trim()),
                );
            } else if message_for_parse.contains("terminate") {
                let start = message_for_parse.find("terminate").unwrap_or(0) + "terminate".len();
                // Python `message[start:-1]`: the upper bound excludes the
                // last *character*, so it is the byte index where the last
                // char starts — not len()-1, a byte offset that can split a
                // multibyte char (panic). start lands right after the ASCII
                // "terminate" token, so both bounds are char boundaries.
                let end = message_for_parse
                    .char_indices()
                    .next_back()
                    .map(|(i, _)| i)
                    .unwrap_or(0);
                let slice = if start <= end {
                    &message_for_parse[start..end]
                } else {
                    ""
                };
                let matched_string = slice.replace('"', "").trim().to_string();
                let terminate_value = if matched_string.contains("yes") { "yes" } else { "no" };
                json_response.insert("terminate".to_string(), Value::from(terminate_value));
            }
            Value::Object(json_response)
        }
    }
}

/// Python `message[:n]` — char-based prefix slicing (never splits UTF-8).
fn char_prefix(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn as_obj(v: &Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn parses_json_object_response() {
        let out = parse_response(r#"{"plan": "go home", "next_step": "click", "terminate": "no"}"#);
        assert_eq!(out["plan"], json!("go home"));
        assert_eq!(out["next_step"], json!("click"));
        assert_eq!(out["terminate"], json!("no"));
    }

    #[test]
    fn takes_last_json_object() {
        let msg = r#"{"plan": "first"} some narration {"plan": "second", "next_step": "x"}"#;
        let out = parse_response(msg);
        assert_eq!(out["plan"], json!("second"));
    }

    #[test]
    fn handles_json_code_fences() {
        let msg = "```json\n{\"plan\": \"fenced\", \"terminate\": \"yes\"}\n```";
        let out = parse_response(msg);
        assert_eq!(out["plan"], json!("fenced"));
        assert_eq!(out["terminate"], json!("yes"));

        // Bare ``` fence with json: prefix
        let msg2 = "```\njson{\"plan\": \"prefixed\"}\n```";
        let out2 = parse_response(msg2);
        assert_eq!(out2["plan"], json!("prefixed"));
    }

    #[test]
    fn intact_attempt_preserves_escaped_newlines() {
        // \n escapes inside strings: the intact-first attempt keeps values.
        let msg = r#"{"final_response": "line1\nline2", "target_helper": "nav"}"#;
        let out = parse_response(msg);
        assert_eq!(out["final_response"], json!("line1\nline2"));
        assert_eq!(out["target_helper"], json!("nav"));
    }

    #[test]
    fn salvage_path_extracts_fields_from_broken_json() {
        let msg = r#"{plan: "buy milk" next_step: "go shopping" terminate: "yes" final_response: "done"}"#;
        let out = as_obj(&parse_response(msg));
        // Upstream slices between the first literal "plan" and "next_step",
        // then strips quotes/whitespace — the leading colon survives.
        assert_eq!(out.get("plan"), Some(&json!(": buy milk")));
        assert_eq!(out.get("next_step"), Some(&json!(": go shopping")));
        assert_eq!(out.get("terminate"), Some(&json!("yes")));
        // final_response slice runs to len-1 and keeps the colon.
        assert_eq!(out.get("final_response"), Some(&json!(": done")));
    }

    #[test]
    fn salvage_terminate_only() {
        let out = as_obj(&parse_response("the answer is terminate: yes indeed"));
        assert_eq!(out.get("terminate"), Some(&json!("yes")));
        let out2 = as_obj(&parse_response("terminate: nope"));
        assert_eq!(out2.get("terminate"), Some(&json!("no")));
    }

    #[test]
    fn salvage_reversed_key_order_still_inserts_key() {
        assert_eq!(
            parse_response("next_step stuff then plan stuff"),
            json!({"plan": ""})
        );
        let out = as_obj(&parse_response("terminate stuff next_step stuff"));
        assert_eq!(out.get("next_step"), Some(&json!("")));
        assert_eq!(out.get("terminate"), Some(&json!("no")));
        assert_eq!(
            serde_json::to_string(&parse_response("terminate stuff next_step stuff")).unwrap(),
            r#"{"next_step":"","terminate":"no"}"#
        );
        // Mixed: plan slice forward ("then"), next_step slice reversed ("").
        let out2 = as_obj(&parse_response("terminate then plan then next_step"));
        assert_eq!(out2.get("plan"), Some(&json!("then")));
        assert_eq!(out2.get("next_step"), Some(&json!("")));
        assert_eq!(out2.get("terminate"), Some(&json!("no")));
        // Forward order unchanged: the normal slice still wins.
        assert_eq!(
            parse_response("plan stuff next_step stuff"),
            json!({"plan": "stuff"})
        );
    }

    #[test]
    fn multibyte_tail_is_sliced_by_char_not_byte() {
        let out = parse_response("```json\n{\"plan\":\"x\"}é");
        assert_eq!(out, json!({"plan": "x"}));
        // Terminate salvage with an é tail.
        let out2 = as_obj(&parse_response("terminate: yes é"));
        assert_eq!(out2.get("terminate"), Some(&json!("yes")));
        // Fence with a ZWJ-family emoji tail (4-byte chars + 3-byte ZWJs).
        let out3 = parse_response(concat!(
            "```json\n{\"plan\":\"x\"}",
            "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}"
        ));
        assert_eq!(out3, json!({"plan": "x"}));
        // Terminate salvage trims by scalar char rather than UTF-8 bytes.
        let out4 = as_obj(&parse_response("terminate: はい"));
        assert_eq!(out4.get("terminate"), Some(&json!("no")));
    }

    #[test]
    fn char_slice_edges_empty_and_single_multibyte() {
        // Empty message: early return before any slicing.
        assert_eq!(parse_response(""), json!({}));
        // A single multibyte character only: no fence, no planner keys.
        assert_eq!(parse_response("é"), json!({}));
        assert_eq!(parse_response("```jsoné"), json!({}));
        let out = as_obj(&parse_response("terminate: é"));
        assert_eq!(out.get("terminate"), Some(&json!("no")));
    }

    #[test]
    fn terminate_plus_final_response_with_multibyte_tail() {
        // Multi-byte final character on `final_response:` slices on UTF-8 char boundaries.
        let out = as_obj(&parse_response("terminate: yes final_response: é"));
        assert_eq!(out.get("terminate"), Some(&json!("yes")));
        assert_eq!(out.get("final_response"), Some(&json!(":")));
        let serialized = serde_json::to_string(&parse_response("terminate: yes final_response: é"))
            .unwrap();
        assert_eq!(serialized, r#"{"terminate":"yes","final_response":":"}"#);
    }

    #[test]
    fn empty_and_blank_messages() {
        assert_eq!(parse_response(""), json!({}));
        assert_eq!(parse_response("   \n\t "), json!({}));
    }

    #[test]
    fn plain_text_terminal_verdicts() {
        let out = as_obj(&parse_response("PASS: the login flow completed"));
        assert_eq!(out.get("terminate"), Some(&json!("yes")));
        assert_eq!(out.get("is_assert"), Some(&json!(true)));
        assert_eq!(out.get("is_passed"), Some(&json!(true)));

        let fail = as_obj(&parse_response("FAIL - button not found [error]"));
        assert_eq!(fail.get("is_passed"), Some(&json!(false)));

        // Legend line must not be terminal.
        let legend = parse_response("PASS/FAIL legend: which is which");
        assert_eq!(legend, json!({}));
    }

    #[test]
    fn canonical_sections_drive_verdict() {
        let msg = "### Success:\nEverything worked as expected.\n### Narration:\nblah";
        let out = as_obj(&parse_response(msg));
        assert_eq!(out.get("is_passed"), Some(&json!(true)));
        assert_eq!(out.get("is_assert"), Some(&json!(true)));

        let msg_err = "### Error or Uncertainty:\nCould not find the button.\n### Success:\nx";
        let out2 = as_obj(&parse_response(msg_err));
        // Error section wins (conservative).
        assert_eq!(out2.get("is_passed"), Some(&json!(false)));

        // Terminate marker bounds the section body.
        let msg3 = "### Success:\nAll good ##TERMINATE TASK## plus narration";
        let out3 = as_obj(&parse_response(msg3));
        assert_eq!(out3.get("is_passed"), Some(&json!(true)));
        // final_response is the whole stripped message minus the marker.
        assert_eq!(
            out3.get("final_response"),
            Some(&json!("### Success: All good  plus narration"))
        );
    }

    #[test]
    fn plain_text_without_terminal_signals_is_empty() {
        assert_eq!(parse_response("just some random narration text"), json!({}));
    }

    #[test]
    fn scan_candidates_is_string_aware_and_bounded() {
        // Braces inside strings do not affect depth.
        let cands = scan_json_candidates(r#"{"a": "}{", "b": 1}"#);
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0], r#"{"a": "}{", "b": 1}"#);
        // Unbalanced braces produce no candidate.
        assert!(scan_json_candidates("{\"a\": 1").is_empty());
        // Escaped quotes inside strings.
        let c = scan_json_candidates(r#"{"a": "\"}x", "b": 2}"#);
        assert_eq!(c.len(), 1);
    }
}
