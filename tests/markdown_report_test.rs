//! Offline tests for the markdown report generator.
//!
//! 1:1 translation of upstream `tests/test_markdown_report.py` (offline
//! assertions only). The three helpers the upstream suite imports directly
//! (`_escape_cell`, `_format_cost`, `_format_tokens`) are exercised here and
//! in the module unit tests.

#![forbid(unsafe_code)]

use std::time::{Duration, UNIX_EPOCH};

use oxidized_hercules::reporting::markdown_report::{
    _escape_cell, _format_cost, _format_tokens, generate_latest_report, generate_markdown_report,
    parse_run_results, NO_METRIC_LABEL, REPORT_FILE_NAME,
};
use serde_json::{json, Value};

const SAMPLE_XML: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<testsuites>
  <testsuite name="Feature: Bike Filter" tests="2" failures="1" errors="0" time="12.5" timestamp="2026-09-09T10:00:00">
    <properties>
      <property name="total_execution_cost" value="0.25"/>
      <property name="total_token_used" value="100"/>
    </properties>
    <testcase name="Scenario: filter bikes by max price" classname="Feature: Bike Filter" time="5.0">
      <properties>
        <property name="Terminate" value="yes"/>
        <property name="Proofs Screenshot" value="/tmp/run/screenshots"/>
        <property name="Proofs Video" value="/tmp/run/video.webm"/>
        <property name="Network Logs" value="/tmp/run/network.jsonl"/>
        <property name="Agents Internal Logs" value="/tmp/run/agent_logs"/>
        <property name="Planner Thoughts" value="/tmp/run/thoughts.json"/>
        <property name="usage_including_cached_inference.total_cost" value="0.12"/>
      </properties>
      <system-out>Final Response: Two bikes were displayed as expected.</system-out>
    </testcase>
    <testcase name="Scenario: filter bikes above budget" classname="Feature: Bike Filter" time="7.5">
      <failure message="Assertion failed: expected 2 bikes, got 0">Traceback (most recent call last): ...</failure>
      <properties>
        <property name="Terminate" value="yes"/>
        <property name="Proofs Screenshot" value="/tmp/run/fail_screenshots"/>
        <property name="usage_including_cached_inference.total_cost" value="0.13"/>
      </properties>
      <system-out>Final Response: No bikes were displayed, the filter did not apply.</system-out>
    </testcase>
  </testsuite>
</testsuites>
"#;

fn scratch_dir(tag: &str) -> String {
    let dir = std::env::temp_dir().join(format!(
        "herc_mdreport_{}_{}_{}",
        tag,
        std::process::id(),
        std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().subsec_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.to_string_lossy().to_string()
}

/// `os.utime(path, (t, t))` equivalent via std-only `File::set_times`.
fn set_mtime(path: &str, unix_seconds: u64) {
    let file = std::fs::File::open(path).unwrap();
    file.set_times(
        std::fs::FileTimes::new()
            .set_modified(UNIX_EPOCH + Duration::from_secs(unix_seconds)),
    )
    .unwrap();
}

fn write_sample_run(tmp_path: &str, dir_name: &str) -> String {
    let run_dir = format!("{}/output/{}", tmp_path, dir_name);
    std::fs::create_dir_all(&run_dir).unwrap();
    let xml_path = format!("{}/bike_filter_result.xml", run_dir);
    std::fs::write(&xml_path, SAMPLE_XML).unwrap();
    xml_path
}

fn write_xml_run(tmp_path: &str, dir_name: &str, xml: &str, file_name: &str) -> String {
    let run_dir = format!("{}/output/{}", tmp_path, dir_name);
    std::fs::create_dir_all(&run_dir).unwrap();
    let xml_path = format!("{}/{}", run_dir, file_name);
    std::fs::write(&xml_path, xml).unwrap();
    xml_path
}

#[test]
fn parse_run_results_extracts_statuses_and_costs() {
    let tmp = scratch_dir("parse");
    let xml_path = write_sample_run(&tmp, "20260909_100000");

    let data = parse_run_results(&xml_path).unwrap();

    assert_eq!(data.get("run_id").and_then(|v| v.as_str()), Some("20260909_100000"));
    assert_eq!(data.get("xml_path").and_then(|v| v.as_str()), Some(xml_path.as_str()));
    let suite = data.get("suite").unwrap();
    assert_eq!(suite.get("tests").and_then(|v| v.as_i64()), Some(2));
    assert_eq!(suite.get("failures").and_then(|v| v.as_i64()), Some(1));
    assert_eq!(suite.get("errors").and_then(|v| v.as_i64()), Some(0));
    assert_eq!(suite.get("time").and_then(|v| v.as_f64()), Some(12.5));
    assert_eq!(suite.get("total_cost").and_then(|v| v.as_f64()), Some(0.25));
    assert_eq!(suite.get("total_tokens").and_then(|v| v.as_f64()), Some(100.0));

    let cases = data.get("cases").and_then(|v| v.as_array()).unwrap();
    let statuses: Vec<&str> = cases
        .iter()
        .map(|case| case.get("status").and_then(|v| v.as_str()).unwrap_or(""))
        .collect();
    assert_eq!(statuses, vec!["passed", "failed"]);
    assert_eq!(cases[0].get("cost").and_then(|v| v.as_f64()), Some(0.12));
    assert_eq!(
        cases[0].get("final_response").and_then(|v| v.as_str()),
        Some("Two bikes were displayed as expected.")
    );
    assert_eq!(cases[0].get("feature").and_then(|v| v.as_str()), Some("Feature: Bike Filter"));
    assert!(cases[1]
        .get("failure_message")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .starts_with("Assertion failed: expected 2 bikes, got 0"));
    assert_eq!(
        cases[1].get("final_response").and_then(|v| v.as_str()),
        Some("No bikes were displayed, the filter did not apply.")
    );
    assert_eq!(cases[1].get("cost").and_then(|v| v.as_f64()), Some(0.13));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn generate_markdown_report_writes_file_next_to_xml() {
    let tmp = scratch_dir("writes");
    let xml_path = write_sample_run(&tmp, "20260909_100000");

    let run_meta = json!({"Feature file": "bike_filter.feature", "Mode": "test"});
    let report_text = generate_markdown_report(&xml_path, None, Some(&run_meta)).unwrap();

    let report_path = format!("{}/{}", dir_of(&xml_path), REPORT_FILE_NAME);
    assert!(std::fs::metadata(&report_path).is_ok());
    let written = std::fs::read_to_string(&report_path).unwrap();
    assert_eq!(written, report_text);

    assert!(report_text.contains("# Hercules Test Report"));
    assert!(report_text.contains("- Run ID: 20260909_100000"));
    assert!(report_text.contains("- Feature file: bike_filter.feature"));
    assert!(report_text.contains("Overall status: FAILED ❌"));
    assert!(report_text.contains("- Total tests: 2"));
    assert!(report_text.contains("- Passed: 1"));
    assert!(report_text.contains("- Failed: 1"));
    assert!(report_text.contains("- Total cost: 0.25"));
    assert!(report_text.contains("- Total tokens: 100"));
    assert!(report_text.contains("Scenario: filter bikes by max price"));
    assert!(report_text.contains("Scenario: filter bikes above budget"));
    assert!(report_text.contains("Assertion failed: expected 2 bikes, got 0"));
    assert!(report_text.contains("file:///tmp/run/fail_screenshots"));
    assert!(report_text.contains("- Feature: Bike Filter"));
    let _ = std::fs::remove_dir_all(&tmp);
}

fn dir_of(path: &str) -> String {
    match path.rfind('/') {
        Some(idx) => path[..idx].to_string(),
        None => ".".to_string(),
    }
}

#[test]
fn markdown_report_escapes_pipes_in_table_cells() {
    let tmp = scratch_dir("pipes");
    let xml = SAMPLE_XML.replace("Scenario: filter bikes by max price", "Scenario: bikes | max | price");
    let xml_path = write_xml_run(&tmp, "20260909_100000", &xml, "pipe_feature_result.xml");

    let report_text = generate_markdown_report(&xml_path, None, None).unwrap();

    assert!(report_text.contains("| ✅ | Scenario: bikes \\| max \\| price |"));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn generate_latest_report_picks_newest_run() {
    let tmp = scratch_dir("newest");
    let old_xml = write_sample_run(&tmp, "20260909_100000");
    let new_xml = write_sample_run(&tmp, "20260909_110000");
    // Force distinct mtimes so "newest" is deterministic regardless of write order.
    set_mtime(&old_xml, 1_000_000_000);
    set_mtime(&new_xml, 2_000_000_000);

    let report_path = generate_latest_report(&tmp).unwrap().unwrap();

    assert_eq!(file_name_of(&report_path), REPORT_FILE_NAME);
    assert_eq!(dir_of(&report_path), dir_of(&new_xml));
    assert!(std::fs::metadata(&report_path).is_ok());
    let written = std::fs::read_to_string(&report_path).unwrap();
    assert!(written.contains("- Run ID: 20260909_110000"));
    let _ = std::fs::remove_dir_all(&tmp);
}

fn file_name_of(path: &str) -> String {
    match path.rfind('/') {
        Some(idx) => path[idx + 1..].to_string(),
        None => path.to_string(),
    }
}

#[test]
fn generate_latest_report_returns_none_without_runs() {
    let tmp = scratch_dir("empty");
    assert!(generate_latest_report(&tmp).unwrap().is_none());
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn failure_fence_survives_embedded_backticks() {
    // A failure message containing ``` must not break out of its code fence.
    let tmp = scratch_dir("fence");
    let evil_message = "boom ```\nrm -rf /\n``` done";
    let xml = SAMPLE_XML.replace("Traceback (most recent call last): ...", evil_message);
    let xml_path = write_xml_run(&tmp, "20260909_100000", &xml, "fence_feature_result.xml");

    let report_text = generate_markdown_report(&xml_path, None, None).unwrap();

    let lines: Vec<&str> = report_text.split('\n').collect();
    let fence_positions: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| **line == "````")
        .map(|(index, _)| index)
        .collect();
    // Exactly one negotiated (4-backtick) fence: opening + closing.
    assert_eq!(fence_positions.len(), 2);
    let inner = lines[fence_positions[0] + 1..fence_positions[1]].join("\n");
    assert!(inner.contains(evil_message));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn final_response_is_pipe_escaped() {
    // final_response is interpolated inline, so it must be escaped, not raw.
    let tmp = scratch_dir("response");
    let evil_response = "oops | rm -rf ```x```";
    let xml = SAMPLE_XML.replace("No bikes were displayed, the filter did not apply.", evil_response);
    let xml_path = write_xml_run(&tmp, "20260909_100000", &xml, "response_feature_result.xml");

    let report_text = generate_markdown_report(&xml_path, None, None).unwrap();

    assert!(report_text.contains("**Final response:** oops \\| rm -rf ```x```"));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn negative_and_nan_durations_render_as_zero() {
    let tmp = scratch_dir("durations");
    let xml = SAMPLE_XML
        .replace("time=\"12.5\"", "time=\"-1.5\"")
        .replace("time=\"5.0\"", "time=\"-5\"")
        .replace("time=\"7.5\"", "time=\"NaN\"");
    let xml_path = write_xml_run(&tmp, "20260909_100000", &xml, "durations_feature_result.xml");

    let data = parse_run_results(&xml_path).unwrap();
    let times: Vec<f64> = data
        .get("cases")
        .and_then(|v| v.as_array())
        .unwrap()
        .iter()
        .map(|case| case.get("time").and_then(|v| v.as_f64()).unwrap_or(-1.0))
        .collect();
    assert_eq!(times, vec![0.0, 0.0]);
    assert_eq!(data.get("suite").unwrap().get("time").and_then(|v| v.as_f64()), Some(0.0));

    let report_text = generate_markdown_report(&xml_path, None, None).unwrap();
    assert!(report_text.contains("- Duration: 0.00s"));
    assert!(report_text.contains("| 0.00 |"));
    assert!(!report_text.contains("-5.00"));
    assert!(!report_text.contains("nan"));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn evidence_links_are_quoted_and_absolute() {
    let tmp = scratch_dir("evidence");
    let raw_path = "proofs/my run/fail (1).png";
    let xml = SAMPLE_XML.replace("/tmp/run/fail_screenshots", raw_path);
    let xml_path = write_xml_run(&tmp, "20260909_100000", &xml, "evidence_feature_result.xml");

    let report_text = generate_markdown_report(&xml_path, None, None).unwrap();

    // Raw path stays the visible label; the destination is absolutized and quoted.
    let abs_raw = format!("{}/{}", std::env::current_dir().unwrap().to_string_lossy(), raw_path);
    let expected_destination = oxidized_hercules::reporting::markdown_report::python_urllib_quote(&abs_raw, "/:");
    assert!(report_text.contains(&format!("[{}](file://{})", raw_path, expected_destination)));
    assert!(!report_text.contains("(file://proofs/"));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn generate_latest_report_breaks_mtime_ties_by_path() {
    let tmp = scratch_dir("ties");
    let old_xml = write_sample_run(&tmp, "20260909_100000");
    let new_xml = write_sample_run(&tmp, "20260909_100001");
    // Identical mtimes: the chronological run-dir name must break the tie.
    set_mtime(&old_xml, 1_500_000_000);
    set_mtime(&new_xml, 1_500_000_000);

    let report_path = generate_latest_report(&tmp).unwrap().unwrap();

    assert_eq!(dir_of(&report_path), dir_of(&new_xml));
    let written = std::fs::read_to_string(&report_path).unwrap();
    assert!(written.contains("- Run ID: 20260909_100001"));
    let _ = std::fs::remove_dir_all(&tmp);
}

// ── hardening: junk metrics, lone CR, infinite durations, malformed newest XML ──

#[test]
fn non_finite_tokens_and_cost_render_as_placeholder() {
    // Junk junit metric properties ("nan", "inf") must not abort report generation.
    assert_eq!(_format_tokens(Some(f64::NAN)), NO_METRIC_LABEL);
    assert_eq!(_format_tokens(Some(f64::INFINITY)), NO_METRIC_LABEL);
    assert_eq!(_format_tokens(Some(f64::INFINITY)), NO_METRIC_LABEL);
    assert_eq!(_format_tokens(Some(100.0)), "100");
    assert_eq!(_format_cost(Some(f64::INFINITY)), NO_METRIC_LABEL);
    assert_eq!(_format_cost(Some(0.25)), "0.25");
}

#[test]
fn junit_with_non_finite_metric_properties_generates_report() {
    let tmp = scratch_dir("junk");
    let xml = SAMPLE_XML
        .replace("value=\"100\"", "value=\"nan\"")
        .replace("value=\"0.25\"", "value=\"inf\"");
    let xml_path = write_xml_run(&tmp, "20260909_100000", &xml, "junk_metrics_result.xml");

    let report_text = generate_markdown_report(&xml_path, None, None).unwrap();

    assert!(report_text.contains(&format!("- Total tokens: {}", NO_METRIC_LABEL)));
    assert!(report_text.contains(&format!("- Total cost: {}", NO_METRIC_LABEL)));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn escape_cell_strips_lone_carriage_return() {
    // A lone CR is a line break in CommonMark and would silently split table rows.
    assert_eq!(_escape_cell("a\rb"), "a b");
    assert!(!_escape_cell("a\r\nb\nc\rd").contains('\r'));
}

#[test]
fn report_rows_survive_carriage_return_in_names() {
    let tmp = scratch_dir("cr");
    let xml = SAMPLE_XML.replace("Scenario: filter bikes by max price", "Scenario: bikes&#13;max price");
    let xml_path = write_xml_run(&tmp, "20260909_100000", &xml, "cr_feature_result.xml");

    let report_text = generate_markdown_report(&xml_path, None, None).unwrap();

    assert!(!report_text.contains('\r'));
    assert!(report_text.contains("| ✅ | Scenario: bikes max price |"));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn infinite_durations_render_as_zero() {
    // Positive-infinity junit times must clamp to 0 exactly like NaN, not render "infs".
    let tmp = scratch_dir("infdur");
    let xml = SAMPLE_XML
        .replace("time=\"12.5\"", "time=\"inf\"")
        .replace("time=\"5.0\"", "time=\"inf\"")
        .replace("time=\"7.5\"", "time=\"Infinity\"");
    let xml_path = write_xml_run(&tmp, "20260909_100000", &xml, "inf_duration_feature_result.xml");

    let data = parse_run_results(&xml_path).unwrap();
    assert_eq!(data.get("suite").unwrap().get("time").and_then(|v| v.as_f64()), Some(0.0));
    let times: Vec<f64> = data
        .get("cases")
        .and_then(|v| v.as_array())
        .unwrap()
        .iter()
        .map(|case| case.get("time").and_then(|v| v.as_f64()).unwrap_or(-1.0))
        .collect();
    assert_eq!(times, vec![0.0, 0.0]);

    let report_text = generate_markdown_report(&xml_path, None, None).unwrap();
    assert!(report_text.contains("- Duration: 0.00s"));
    assert!(!report_text.to_lowercase().contains("inf"));
    let _ = std::fs::remove_dir_all(&tmp);
}

fn write_malformed_run(tmp_path: &str, dir_name: &str) -> String {
    let run_dir = format!("{}/output/{}", tmp_path, dir_name);
    std::fs::create_dir_all(&run_dir).unwrap();
    let xml_path = format!("{}/broken_result.xml", run_dir);
    std::fs::write(&xml_path, "<testsuites><testsuite><testcase broken").unwrap();
    xml_path
}

#[test]
fn generate_latest_report_skips_malformed_newest_xml() {
    // A malformed newest *_result.xml degrades to the newest parseable run.
    let tmp = scratch_dir("malformed");
    let old_xml = write_sample_run(&tmp, "20260909_100000");
    let bad_xml = write_malformed_run(&tmp, "20260909_110000");
    set_mtime(&old_xml, 1_000_000_000);
    set_mtime(&bad_xml, 2_000_000_000);

    let report_path = generate_latest_report(&tmp).unwrap().unwrap();

    assert_eq!(dir_of(&report_path), dir_of(&old_xml));
    let written = std::fs::read_to_string(&report_path).unwrap();
    assert!(written.contains("- Run ID: 20260909_100000"));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn generate_latest_report_returns_none_when_all_xml_malformed() {
    let tmp = scratch_dir("allbad");
    let bad_xml = write_malformed_run(&tmp, "20260909_100000");
    set_mtime(&bad_xml, 1_000_000_000);

    assert!(generate_latest_report(&tmp).unwrap().is_none());
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn parse_run_results_rejects_malformed_xml_with_parse_error() {
    let tmp = scratch_dir("parseerr");
    let bad_xml = write_malformed_run(&tmp, "20260909_100000");
    let err = parse_run_results(&bad_xml).unwrap_err();
    assert_eq!(err.class(), "ParseError");
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn run_meta_values_render_python_str() {
    // Non-string run_meta values render via Python str() semantics.
    let tmp = scratch_dir("runmeta");
    let xml_path = write_sample_run(&tmp, "20260909_100000");
    let run_meta: Value = json!({"max_parallel": 2, "flag": true, "ratio": 0.5, "nothing": Value::Null});
    let report_text = generate_markdown_report(&xml_path, None, Some(&run_meta)).unwrap();
    assert!(report_text.contains("- max_parallel: 2"));
    assert!(report_text.contains("- flag: True"));
    assert!(report_text.contains("- ratio: 0.5"));
    assert!(report_text.contains("- nothing: None"));
    let _ = std::fs::remove_dir_all(&tmp);
}


/// Parse `xml` and return the upstream `str(ParseError)` text.
fn parse_error_text(xml: &str) -> String {
    let tmp = scratch_dir("f1invalid");
    let xml_path = write_xml_run(&tmp, "20260909_100000", xml, "f1_invalid_result.xml");
    let err = parse_run_results(&xml_path).expect_err("fixture must be rejected");
    let _ = std::fs::remove_dir_all(&tmp);
    err.message().to_string()
}

/// Parse `xml` and return the parsed suite JSON (acceptance path).
fn parse_ok(xml: &str) -> Value {
    let tmp = scratch_dir("f1valid");
    let xml_path = write_xml_run(&tmp, "20260909_100000", xml, "f1_valid_result.xml");
    let value = parse_run_results(&xml_path).expect("fixture must be accepted");
    let _ = std::fs::remove_dir_all(&tmp);
    value
}

#[test]
fn invalid_char_rejected_with_expat_position_per_construct() {
    assert_eq!(
        parse_error_text("<r>\u{0000}</r>"),
        "not well-formed (invalid token): line 1, column 3"
    );
    // C0 control characters beyond NUL report identical columns.
    for cp in ["\u{0001}", "\u{0008}", "\u{000B}", "\u{000C}", "\u{000E}", "\u{001F}"] {
        assert_eq!(
            parse_error_text(&format!("<r>{cp}</r>")),
            "not well-formed (invalid token): line 1, column 3",
            "cp = {cp:?}"
        );
    }
    // Noncharacters FFFE/FFFF are raw-forbidden.
    assert_eq!(
        parse_error_text("<r>\u{FFFE}</r>"),
        "not well-formed (invalid token): line 1, column 3"
    );
    assert_eq!(
        parse_error_text("<r>\u{FFFF}</r>"),
        "not well-formed (invalid token): line 1, column 3"
    );
    // Attribute value: first invalid char position (`<r a="x\x00y"/>`).
    assert_eq!(
        parse_error_text("<r a=\"x\u{0000}y\"/>"),
        "not well-formed (invalid token): line 1, column 7"
    );
    // Element name (`<a\x01b/>`).
    assert_eq!(
        parse_error_text("<a\u{0001}b/>"),
        "not well-formed (invalid token): line 1, column 2"
    );
    // Attribute name (`<r a\x00b="1"/>`).
    assert_eq!(
        parse_error_text("<r a\u{0000}b=\"1\"/>"),
        "not well-formed (invalid token): line 1, column 4"
    );
    // Comment, CDATA, PI, XML declaration, DOCTYPE.
    assert_eq!(
        parse_error_text("<!-- \u{0000} -->"),
        "not well-formed (invalid token): line 1, column 5"
    );
    assert_eq!(
        parse_error_text("<r><![CDATA[\u{0000}]]></r>"),
        "not well-formed (invalid token): line 1, column 12"
    );
    assert_eq!(
        parse_error_text("<?pi \u{0000}?>"),
        "not well-formed (invalid token): line 1, column 5"
    );
    assert_eq!(
        parse_error_text("<?xml version=\"1.0\"\u{0001}?>"),
        "not well-formed (invalid token): line 1, column 19"
    );
    assert_eq!(
        parse_error_text("<!DOCTYPE r [\u{0001}]>"),
        "not well-formed (invalid token): line 1, column 13"
    );
}

#[test]
fn invalid_char_column_is_char_based_not_byte_based() {
    // é is one char (byte-based would say column 5).
    assert_eq!(
        parse_error_text("<r>é\u{0000}</r>"),
        "not well-formed (invalid token): line 1, column 4"
    );
    // 中文 is two chars (byte-based would say column 8).
    assert_eq!(
        parse_error_text("<r>中文\u{0000}</r>"),
        "not well-formed (invalid token): line 1, column 5"
    );
    assert_eq!(
        parse_error_text("<r>a\u{0000}"),
        "not well-formed (invalid token): line 1, column 4"
    );
    assert_eq!(
        parse_error_text("<r>ab\u{0000}"),
        "not well-formed (invalid token): line 1, column 5"
    );
}

#[test]
fn invalid_char_reports_line_two_after_newline() {
    assert_eq!(
        parse_error_text("<r>\ntext\u{0000}</r>"),
        "not well-formed (invalid token): line 2, column 4"
    );
    assert_eq!(
        parse_error_text("<r>\n中文\u{0000}</r>"),
        "not well-formed (invalid token): line 2, column 2"
    );
}

#[test]
fn invalid_char_number_points_at_ampersand() {
    // Surrogate targets (hex and decimal).
    assert_eq!(
        parse_error_text("<r>&#xD800;</r>"),
        "reference to invalid character number: line 1, column 3"
    );
    assert_eq!(
        parse_error_text("<r>&#55296;</r>"),
        "reference to invalid character number: line 1, column 3"
    );
    // Forbidden numeric targets: NUL, 0x1, FFFE, >0x10FFFF, decimal overflow.
    for reference in ["&#0;", "&#x1;", "&#xFFFE;", "&#x110000;", "&#99999999999999;"] {
        assert_eq!(
            parse_error_text(&format!("<r>{reference}</r>")),
            "reference to invalid character number: line 1, column 3",
            "reference = {reference}"
        );
    }
    // Verify the reported XML error column points at `&` on line 4.
    let xml_fixture = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<testsuites>\n  <testsuite name=\"s\">\n    <testcase name=\"&#xD800;\"/>\n  </testsuite>\n</testsuites>\n";
    assert_eq!(
        parse_error_text(xml_fixture),
        "reference to invalid character number: line 4, column 20"
    );
}

#[test]
fn raw_forbidden_char_inside_entity_reference_wins_over_entity_syntax() {
    // expat reports the raw char before any entity-syntax error.
    assert_eq!(
        parse_error_text("<r>&a\u{0000}b;</r>"),
        "not well-formed (invalid token): line 1, column 5"
    );
    assert_eq!(
        parse_error_text("<r>&\u{000B};</r>"),
        "not well-formed (invalid token): line 1, column 4"
    );
    assert_eq!(
        parse_error_text("<r>&#65\u{0000};</r>"),
        "not well-formed (invalid token): line 1, column 7"
    );
}

#[test]
fn del_c1_raw_and_refs_are_accepted_like_expat() {
    // Raw 0x7F and C1 0x80-0x9F are accepted (expat 2.10 lenient set).
    parse_ok("<r>\u{007F}</r>");
    parse_ok("<r>\u{0085}</r>");
    parse_ok("<r>\u{009F}</r>");
    // References to 0x7F-0x9F, 0xFFFD and 0x10FFFF are valid.
    parse_ok("<r>&#x7F;</r>");
    parse_ok("<r>&#x85;</r>");
    parse_ok("<r>&#x9F;</r>");
    parse_ok("<r>&#xFFFD;</r>");
    parse_ok("<r>&#x10FFFF;</r>");
    // Tab/LF/CR stay legal raw and via reference.
    parse_ok("<r>\t</r>");
    parse_ok("<r>&#9;&#xA;&#xD;</r>");
    // Leading zeros in numeric references stay accepted.
    parse_ok("<r>&#000000000000000000000065;</r>");
}

#[test]
fn valid_baseline_xml_still_parses_after_invalid_char_guard() {
    let value = parse_ok(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
         <testsuites name=\"s\" tests=\"1\" failures=\"0\" errors=\"0\" time=\"1.0\">\n\
         <!-- probe comment -->\n\
         <testsuite name=\"feat\" tests=\"1\" failures=\"0\" errors=\"0\" time=\"1.0\">\n\
         <testcase name=\"&amp;probe &lt;cell&gt;\" classname=\"feat\" time=\"1.0\">\n\
         <system-out><![CDATA[cdata body]]></system-out>\n\
         </testcase>\n\
         </testsuite>\n\
         </testsuites>\n",
    );
    assert_eq!(value["suite"]["tests"], json!(1));
}
