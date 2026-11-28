
#![forbid(unsafe_code)]

use oxidized_hercules::utils::junit_helper::{
    build_fallback_junit_xml, build_junit_xml, flatten_dict, flatten_dict_checked,
    format_failure_record, py_json_dumps_ascii, results_file_path, strip_xml_incompatible_chars,
    BuildJunitOpts, JUnitError, JUnitXmlGenerator,
};
use serde_json::{json, Value};

fn normalize_ts(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    while let Some(pos) = rest.find("timestamp=\"") {
        let start = pos + "timestamp=\"".len();
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let end = tail.find('"').expect("timestamp closing quote");
        out.push_str("<TS>");
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

fn parse(v: &str) -> Value {
    oxidized_hercules::utils::py_json::parse(v).unwrap()
}

fn gen_err(e: JUnitError) -> String {
    format!("{}: {}", e.class(), e.message())
}


#[test]
fn junit_case_flatten_nested_and_lists() {
    let pairs = flatten_dict(&parse(r#"{"a": 1, "b": {"c": 2, "d": {"e": 3}}}"#), "", ".");
    let out = oxidized_hercules::utils::junit_helper::flatten_pairs_to_object(pairs);
    assert_eq!(oxidized_hercules::utils::py_json::dump(&out), r#"{"a":1,"b.c":2,"b.d.e":3}"#);

    let out2 = oxidized_hercules::utils::junit_helper::flatten_pairs_to_object(flatten_dict(
        &parse(r#"{"a": [1, 2], "b": {"c": {"d": "x"}}}"#),
        "",
        ".",
    ));
    assert_eq!(oxidized_hercules::utils::py_json::dump(&out2), r#"{"a":[1,2],"b.c.d":"x"}"#);
}

#[test]
fn junit_case_flatten_empty_sep_and_duplicate_keys() {
    let empty = oxidized_hercules::utils::junit_helper::flatten_pairs_to_object(flatten_dict(&json!({}), "", "."));
    assert_eq!(oxidized_hercules::utils::py_json::dump(&empty), "{}");

    let sep = oxidized_hercules::utils::junit_helper::flatten_pairs_to_object(flatten_dict(
        &parse(r#"{"a": {"b": 1}}"#),
        "",
        "/",
    ));
    assert_eq!(oxidized_hercules::utils::py_json::dump(&sep), r#"{"a/b":1}"#);

    // {"a": {}, "b": 1} — empty subdict contributes nothing.
    let emptysub =
        oxidized_hercules::utils::junit_helper::flatten_pairs_to_object(flatten_dict(&parse(r#"{"a": {}, "b": 1}"#), "", "."));
    assert_eq!(oxidized_hercules::utils::py_json::dump(&emptysub), r#"{"b":1}"#);

    // dict(items): last value wins, first-insertion position kept.
    let dup = oxidized_hercules::utils::junit_helper::flatten_pairs_to_object(flatten_dict(
        &parse(r#"{"a": {"b": 1}, "a.b": 2}"#),
        "",
        ".",
    ));
    assert_eq!(oxidized_hercules::utils::py_json::dump(&dup), r#"{"a.b":2}"#);
}

#[test]
fn junit_case_flatten_non_dict_attribute_error() {
    let err = flatten_dict_checked(&parse("[1, 2]"), "", ".").unwrap_err();
    assert_eq!(gen_err(err), "AttributeError: 'list' object has no attribute 'items'");
    let err2 = flatten_dict_checked(&Value::Null, "", ".").unwrap_err();
    assert_eq!(gen_err(err2), "AttributeError: 'NoneType' object has no attribute 'items'");
}


#[test]
fn junit_case_strip_control_chars() {
    assert_eq!(strip_xml_incompatible_chars("a\x00b\x08c\x0bd\x0ce\u{1f}"), "abcde");
    assert_eq!(strip_xml_incompatible_chars("a\tb\nc\rd"), "a\tb\nc\rd");
    assert_eq!(strip_xml_incompatible_chars("a\u{7f}b\u{80}c\u{9f}d"), "abcd");
    assert_eq!(strip_xml_incompatible_chars("a\\ud800b"), "ab");
    assert_eq!(strip_xml_incompatible_chars("a\\udbff\\udfffb"), "ab");
}


#[test]
fn junit_case_format_failure_record() {
    let full = parse(r#"{"message": "boom", "category": "nav", "stage": "click", "error_type": "TimeoutError", "evidence_path": "/e/p.png"}"#);
    assert_eq!(
        format_failure_record("Execution failure", &full),
        "Execution failure: boom [category=nav; stage=click; type=TimeoutError; evidence=/e/p.png]"
    );
    assert_eq!(format_failure_record("Execution failure", &json!({})), "Execution failure: no detail recorded");
    assert_eq!(format_failure_record("Cleanup failure", &parse(r#"{"message": "  \n  "}"#)), "Cleanup failure: no detail recorded");
    let partial = parse(r#"{"message": "m", "stage": "s", "evidence_path": "/log"}"#);
    assert_eq!(format_failure_record("X", &partial), "X: m [stage=s; evidence=/log]");
}


#[test]
fn junit_case_results_file_path() {
    assert_eq!(
        results_file_path("/tmp/hercules_junit_test", "Feature A", "Scenario B"),
        "/tmp/hercules_junit_test/Feature_A_Scenario_B_c67280fb_results.xml"
    );
    // Same sanitized stem, different unsanitized hash — the second build must
    // never overwrite the first.
    assert_eq!(
        results_file_path("/tmp/hercules_junit_test", "transfer funds", "pay bill"),
        "/tmp/hercules_junit_test/transfer_funds_pay_bill_d2c3a1e4_results.xml"
    );
    assert_eq!(
        results_file_path("/tmp/hercules_junit_test", "transfer/funds", "pay/bill"),
        "/tmp/hercules_junit_test/transfer_funds_pay_bill_724bc3f9_results.xml"
    );
    assert_eq!(
        results_file_path("/tmp/hercules_junit_test", "Featurë ✓", "Scénario 测试"),
        "/tmp/hercules_junit_test/Featur____Sc_nario___359e9f68_results.xml"
    );
    assert_eq!(
        results_file_path("/tmp/hercules_junit_test", "a/b\\c:d e", "x?y*z"),
        "/tmp/hercules_junit_test/a_b_cd_e_x_y_z_7ce5eec4_results.xml"
    );
    // Naive f-string join keeps the trailing double slash.
    assert_eq!(results_file_path("/tmp/hercules_junit_test/", "F", "S"), "/tmp/hercules_junit_test//F_S_79837fe5_results.xml");
}


#[test]
fn junit_case_py_json_dumps_ascii() {
    // ensure_ascii=True + sort_keys=True (freeze).
    assert_eq!(py_json_dumps_ascii(&parse(r#"{"b": 1, "a": [1, "x"]}"#), true), r#"{"a":[1,"x"],"b":1}"#);
    // CPython json.dumps defaults escape non-ASCII (lowercase hex).
    assert_eq!(py_json_dumps_ascii(&json!("é"), false), r#""\u00e9""#);
}


const COST: &str = r#"{
  "usage_including_cached_inference": {"total_cost": 0.12923500000000002, "gpt-4o": {"cost": 0.12923500000000002, "prompt_tokens": 45362, "completion_tokens": 1583, "total_tokens": 46945}},
  "usage_excluding_cached_inference": {"total_cost": 0.11612000000000003, "gpt-4o": {"cost": 0.11612000000000003, "prompt_tokens": 41220, "completion_tokens": 1307, "total_tokens": 42527}}
}"#;

fn write_case(label: &str, opts: &str) -> String {
    let dir = std::env::temp_dir().join(format!("junit_helper_test_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let out = dir.join(format!("{label}.xml"));
    let _ = std::fs::remove_file(&out);
    let mut generator = JUnitXmlGenerator::new(
        "Suite: One",
        Some("feat_path.feature"),
        Some(out.to_str().unwrap()),
        None,
        None,
        None,
        None,
        None,
        None,
    );
    generator.add_test_case(
        "Scenario: filter ok",
        "Feature: Filter Bikes",
        &parse(opts),
        &parse("30.04"),
        &parse(COST),
    );
    generator.write_xml(out.to_str().unwrap()).unwrap();
    std::fs::read_to_string(&out).unwrap()
}

#[test]
fn junit_case_pass_case_full_xml() {
    let xml = write_case(
        "pass",
        r#"{"terminate": "yes", "final_response": "FR text", "is_assert": true, "is_passed": true, "assert_summary": "EXPECTED RESULT: ok\nACTUAL RESULT: ok"}"#,
    );
    let expected = concat!(
        "<?xml version='1.0' encoding='utf-8'?>\n",
        r#"<testsuites><testsuite name="Suite: One" tests="1" errors="0" failures="0" skipped="0" time="30.04" timestamp="<TS>">"#,
        r#"<testcase name="Scenario: filter ok" classname="Feature: Filter Bikes" time="30.04">"#,
        "<system-out>EXPECTED RESULT: ok\nACTUAL RESULT: ok</system-out>",
        r#"<properties>"#,
        r#"<property name="Terminate" value="yes" />"#,
        r#"<property name="Feature File" value="feat_path.feature" />"#,
        r#"<property name="Output File" value="__OUT__" />"#,
        r#"<property name="Proofs Video" value="None" />"#,
        r#"<property name="Proofs Base Folder, includes screenshots, recording, netwrok logs, api logs, sec logs, accessibility logs" value="None" />"#,
        r#"<property name="Proofs Screenshot" value="None" />"#,
        r#"<property name="Network Logs" value="None" />"#,
        r#"<property name="Agents Internal Logs" value="None" />"#,
        r#"<property name="Planner Thoughts" value="None" />"#,
        r#"<property name="terminate" value="yes" />"#,
        r#"<property name="usage_including_cached_inference.total_cost" value="0.12923500000000002" />"#,
        r#"<property name="usage_including_cached_inference.gpt-4o.cost" value="0.12923500000000002" />"#,
        r#"<property name="usage_including_cached_inference.gpt-4o.prompt_tokens" value="45362" />"#,
        r#"<property name="usage_including_cached_inference.gpt-4o.completion_tokens" value="1583" />"#,
        r#"<property name="usage_including_cached_inference.gpt-4o.total_tokens" value="46945" />"#,
        r#"<property name="usage_excluding_cached_inference.total_cost" value="0.11612000000000003" />"#,
        r#"<property name="usage_excluding_cached_inference.gpt-4o.cost" value="0.11612000000000003" />"#,
        r#"<property name="usage_excluding_cached_inference.gpt-4o.prompt_tokens" value="41220" />"#,
        r#"<property name="usage_excluding_cached_inference.gpt-4o.completion_tokens" value="1307" />"#,
        r#"<property name="usage_excluding_cached_inference.gpt-4o.total_tokens" value="42527" />"#,
        r#"</properties>"#,
        "<system-out>Final Response: FR text</system-out>",
        "<system-out>usage_including_cached_inference.total_cost: 0.12923500000000002, usage_including_cached_inference.gpt-4o.cost: 0.12923500000000002, usage_including_cached_inference.gpt-4o.prompt_tokens: 45362, usage_including_cached_inference.gpt-4o.completion_tokens: 1583, usage_including_cached_inference.gpt-4o.total_tokens: 46945, usage_excluding_cached_inference.total_cost: 0.11612000000000003, usage_excluding_cached_inference.gpt-4o.cost: 0.11612000000000003, usage_excluding_cached_inference.gpt-4o.prompt_tokens: 41220, usage_excluding_cached_inference.gpt-4o.completion_tokens: 1307, usage_excluding_cached_inference.gpt-4o.total_tokens: 42527</system-out>",
        r#"</testcase>"#,
        r#"<properties><property name="total_execution_cost" value="0.12923500000000002" /><property name="total_token_used" value="46945" /></properties>"#,
        "</testsuite></testsuites>",
    );
    let actual = normalize_ts(&xml).replace(
        &format!(
            r#""{}""#,
            std::env::temp_dir().join(format!("junit_helper_test_{}", std::process::id())).join("pass.xml").display()
        ),
        r#""__OUT__""#,
    );
    assert_eq!(actual, expected, "\nactual = {xml}");
}

#[test]
fn junit_case_empty_json_and_execution_failure() {
    let xml = write_case("empty_json", "{}");
    assert!(xml.contains(r#"<failure message="No scenario result was produced by the harness." />"#), "{xml}");
    assert!(xml.contains("<system-out>Final Response: None</system-out>"), "{xml}");
    assert!(xml.contains(r#"<property name="Terminate" value="yes" />"#), "{xml}");
    assert!(xml.contains(r#"failures="1""#), "{xml}");

    let xml2 = write_case(
        "exec_failure",
        r#"{"terminate": "yes", "execution_failure": {"message": "boom", "category": "nav", "stage": "click", "error_type": "TimeoutError", "evidence_path": "/e/p.png"}}"#,
    );
    assert!(
        xml2.contains(r#"<failure message="Execution failure: boom [category=nav; stage=click; type=TimeoutError; evidence=/e/p.png]" />"#),
        "{xml2}"
    );
    // failure precedes the properties element; no system-out for the summary.
    let failure_pos = xml2.find("<failure").unwrap();
    let props_pos = xml2.find("<properties>").unwrap();
    assert!(failure_pos < props_pos, "{xml2}");
}

#[test]
fn junit_case_escape_attr_decimal_refs_and_text_raw() {
    // failure message newlines -> &#10; (DECIMAL refs), system-out text keeps raw \n.
    let xml = write_case("escapes", r#"{"terminate": "yes", "final_response": "a<b & c", "is_assert": true, "is_passed": false, "assert_summary": "ok\nnewline"}"#);
    assert!(xml.contains(r#"<failure message="ok&#10;newline" />"#), "{xml}");
    assert!(xml.contains("<system-out>Final Response: a&lt;b &amp; c</system-out>"), "{xml}");
}

#[test]
fn junit_case_int_time_attr_and_suite_float() {
    // int execution_time 3 -> testcase attr "3", suite time str(round(3.0,3)) "3.0".
    let dir = std::env::temp_dir().join(format!("junit_helper_test_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let out = dir.join("int_time.xml");
    let _ = std::fs::remove_file(&out);
    let mut generator = JUnitXmlGenerator::new("S", None, Some(out.to_str().unwrap()), None, None, None, None, None, None);
    generator.add_test_case("Sc", "F", &parse(r#"{"terminate": "yes", "final_response": "FR"}"#), &parse("3"), &json!({}));
    generator.write_xml(out.to_str().unwrap()).unwrap();
    let xml = std::fs::read_to_string(&out).unwrap();
    assert!(xml.contains(r#"<testcase name="Sc" classname="F" time="3.0">"#), "{xml}");
    assert!(xml.contains(r#"tests="1" errors="0" failures="0" skipped="0" time="3.0""#), "{xml}");
    assert!(xml.contains(r#"<property name="total_execution_cost" value="0.0" /><property name="total_token_used" value="0" />"#), "{xml}");
    assert!(xml.contains("<system-out />"), "{xml}"); // empty cost summary system-out
}


fn ledger_dir(label: &str, lines: &[String]) -> String {
    let dir = std::env::temp_dir().join(format!("junit_helper_test_{}_ledger_{}", std::process::id(), label));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("assertion_logs.log"), lines.join("\n") + if lines.is_empty() { String::new() } else { "\n".to_string() }.as_str()).unwrap();
    dir.to_string_lossy().to_string()
}

#[test]
fn junit_case_ledger_override_and_props() {
    let proofs = ledger_dir(
        "override",
        &[
            r#"{"subject": "s1", "path": "$.x", "operator": "equals", "expected": 1, "actual": 2, "verdict": "FAILED"}"#.to_string(),
            r#"{"subject": "s2", "path": "$.y", "operator": "exists", "expected": null, "actual": null, "verdict": "PASSED"}"#.to_string(),
            r#"{"subject": "s3", "path": "$.z", "operator": "equals", "expected": "a", "verdict": "ERROR"}"#.to_string(),
            r#"{"subject": "s4", "path": "$.n", "operator": "info", "expected": null, "verdict": "NOTICE"}"#.to_string(),
        ],
    );
    let dir = std::env::temp_dir().join(format!("junit_helper_test_{}", std::process::id()));
    let out = dir.join("ledger_override.xml");
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::remove_file(&out);
    let mut generator = JUnitXmlGenerator::new("S", None, Some(out.to_str().unwrap()), Some(&proofs), Some(&proofs), Some(&proofs), Some(&proofs), Some(&proofs), Some(&proofs));
    generator.add_test_case(
        "Sc",
        "F",
        &parse(r#"{"terminate": "yes", "final_response": "FR text", "is_assert": true, "is_passed": true, "assert_summary": "ok"}"#),
        &parse("1.0"),
        &json!({}),
    );
    generator.write_xml(out.to_str().unwrap()).unwrap();
    let xml = normalize_ts(&std::fs::read_to_string(&out).unwrap());
    assert!(xml.contains(r#"<failure message="Assertion audit ledger contradicts the reported pass: 1 failed and 1 unresolved assertion(s) out of 4 recorded.&#10;1. [FAILED] path=$.x operator=equals expected=1 actual=2&#10;2. [ERROR] path=$.z operator=equals expected=a actual=null" />"#), "{xml}");
    assert!(xml.contains(r#"<property name="Assertions Total" value="4" />"#), "{xml}");
    assert!(xml.contains(r#"<property name="Assertions Passed" value="1" />"#), "{xml}");
    assert!(xml.contains(r#"<property name="Assertions Failed" value="1" />"#), "{xml}");
    assert!(xml.contains(r#"<property name="Assertions Unresolved" value="1" />"#), "{xml}");
    assert!(xml.contains(r#"<property name="Assertions Notices" value="1" />"#), "{xml}");
    let so_pos = xml.find("<system-out>ok</system-out>").unwrap();
    let failure_pos = xml.find("<failure").unwrap();
    assert!(so_pos < failure_pos, "{xml}");
}

#[test]
fn junit_case_ledger_truncate_and_malformed_and_missing() {
    let long = "p".repeat(200);
    let longe = "e".repeat(200);
    let longs = "s".repeat(200);
    let proofs = ledger_dir(
        "truncate",
        &[format!(
            r#"{{"subject": "{longs}", "path": "{long}", "operator": "equals", "expected": "{longe}", "actual": "a\nb\rc", "verdict": "FAILED"}}"#
        )],
    );
    let dir = std::env::temp_dir().join(format!("junit_helper_test_{}", std::process::id()));
    let out = dir.join("ledger_truncate.xml");
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::remove_file(&out);
    let mut generator = JUnitXmlGenerator::new("S", None, Some(out.to_str().unwrap()), Some(&proofs), None, None, None, None, None);
    generator.add_test_case(
        "Sc",
        "F",
        &parse(r#"{"terminate": "yes", "final_response": "FR text", "is_assert": true, "is_passed": true, "assert_summary": "ok"}"#),
        &parse("1.0"),
        &json!({}),
    );
    generator.write_xml(out.to_str().unwrap()).unwrap();
    let xml = std::fs::read_to_string(&out).unwrap();
    let path_field: String = "p".repeat(117);
    let expected_field: String = "e".repeat(117);
    assert!(
        xml.contains(&format!(
            r#"1. [FAILED] path={path_field}... operator=equals expected={expected_field}... actual=a b c"#
        )),
        "{xml}"
    );
    assert!(xml.contains(r#"<property name="Assertions Total" value="1" />"#), "{xml}");

    // Malformed + non-object lines are skipped; the valid entry still counts.
    let proofs2 = ledger_dir(
        "malformed",
        &[
            "{bad json".to_string(),
            "[1, 2]".to_string(),
            r#"{"path": "$.k", "operator": "equals", "expected": 1, "actual": 9, "verdict": "FAILED"}"#.to_string(),
        ],
    );
    let out2 = dir.join("ledger_malformed.xml");
    let mut generator2 = JUnitXmlGenerator::new("S", None, Some(out2.to_str().unwrap()), Some(&proofs2), None, None, None, None, None);
    generator2.add_test_case(
        "Sc",
        "F",
        &parse(r#"{"terminate": "yes", "final_response": "FR text", "is_assert": true, "is_passed": true, "assert_summary": "ok"}"#),
        &parse("1.0"),
        &json!({}),
    );
    generator2.write_xml(out2.to_str().unwrap()).unwrap();
    let xml2 = std::fs::read_to_string(&out2).unwrap();
    assert!(xml2.contains(r#"<property name="Assertions Total" value="1" />"#), "{xml2}");

    let out3 = dir.join("ledger_missing.xml");
    let mut generator3 = JUnitXmlGenerator::new("S", None, Some(out3.to_str().unwrap()), None, None, None, None, None, None);
    generator3.add_test_case(
        "Sc",
        "F",
        &parse(r#"{"terminate": "yes", "final_response": "FR text", "is_assert": true, "is_passed": true, "assert_summary": "ok"}"#),
        &parse("1.0"),
        &json!({}),
    );
    generator3.write_xml(out3.to_str().unwrap()).unwrap();
    let xml3 = std::fs::read_to_string(&out3).unwrap();
    assert!(!xml3.contains("Assertions Total"), "{xml3}");

    let proofs4 = ledger_dir("empty", &[]);
    let out4 = dir.join("ledger_empty.xml");
    let mut generator4 = JUnitXmlGenerator::new("S", None, Some(out4.to_str().unwrap()), Some(&proofs4), None, None, None, None, None);
    generator4.add_test_case(
        "Sc",
        "F",
        &parse(r#"{"terminate": "yes", "final_response": "FR text", "is_assert": true, "is_passed": true, "assert_summary": "ok"}"#),
        &parse("1.0"),
        &json!({}),
    );
    generator4.write_xml(out4.to_str().unwrap()).unwrap();
    let xml4 = std::fs::read_to_string(&out4).unwrap();
    assert!(xml4.contains(r#"<property name="Assertions Missing" value="true" />"#), "{xml4}");
    assert!(xml4.contains(r#"<property name="Assertions Total" value="0" />"#), "{xml4}");
}

#[test]
fn junit_case_ledger_never_softens_failure_and_attribution() {
    // A planner failure is left untouched even with offenders recorded.
    let proofs = ledger_dir(
        "soften",
        &[r#"{"subject": "s1", "path": "$.x", "operator": "equals", "expected": 1, "actual": 2, "verdict": "FAILED"}"#.to_string()],
    );
    let dir = std::env::temp_dir().join(format!("junit_helper_test_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let out = dir.join("ledger_soften.xml");
    let mut generator = JUnitXmlGenerator::new("S", None, Some(out.to_str().unwrap()), Some(&proofs), None, None, None, None, None);
    generator.add_test_case(
        "Sc",
        "F",
        &parse(r#"{"terminate": "yes", "final_response": "FR fail", "is_assert": true, "is_passed": false, "assert_summary": "EXPECTED RESULT: 2\nACTUAL RESULT: 0"}"#),
        &parse("1.0"),
        &json!({}),
    );
    generator.write_xml(out.to_str().unwrap()).unwrap();
    let xml = std::fs::read_to_string(&out).unwrap();
    assert!(xml.contains(r#"<failure message="EXPECTED RESULT: 2&#10;ACTUAL RESULT: 0" />"#), "{xml}");
    assert!(xml.contains(r#"<property name="Assertions Failed" value="1" />"#), "{xml}");
}

// ---------------------------------------------------------------------------
// build_junit_xml / build_fallback_junit_xml
// ---------------------------------------------------------------------------

#[test]
fn junit_case_build_junit_xml_respath_and_none_props() {
    let dir = std::env::temp_dir().join(format!("junit_helper_test_{}_build", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = build_junit_xml(
        &parse(r#"{"terminate": "yes", "final_response": "FR text", "is_assert": true, "is_passed": true, "assert_summary": "ok"}"#),
        &parse("30.04"),
        &json!({}),
        "Feature: Filter Bikes",
        "Scenario: filter ok",
        &BuildJunitOpts { junit_base_path: Some(dir.to_str().unwrap()), ..Default::default() },
    )
    .unwrap();
    let name = std::path::Path::new(&path).file_name().unwrap().to_string_lossy().to_string();
    assert_eq!(name, "Feature_Filter_Bikes_Scenario_filter_ok_9625ca22_results.xml");
    let xml = std::fs::read_to_string(&path).unwrap();
    // Default None paths echo the literal string "None"; Output File is the
    // computed results path (upstream `file_path or output_file_path`).
    assert!(xml.contains(r#"<property name="Feature File" value="None" />"#), "{xml}");
    assert!(xml.contains(&format!(r#"<property name="Output File" value="{}" />"#, path)), "{xml}");
}

#[test]
fn junit_case_build_junit_xml_non_dict_json_data() {
    let err = build_junit_xml(
        &parse("[1, 2]"),
        &parse("1.0"),
        &json!({}),
        "F",
        "S",
        &BuildJunitOpts { junit_base_path: Some("/tmp/junit_helper_test_nonobj"), ..Default::default() },
    )
    .unwrap_err();
    assert_eq!(gen_err(err), "AttributeError: 'list' object has no attribute 'get'");
}

#[test]
fn junit_case_build_fallback_junit_xml() {
    let dir = std::env::temp_dir().join(format!("junit_helper_test_{}_fb", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = build_fallback_junit_xml("Feature FB", "Scenario FB", "ValueError", "boom detail", Some(dir.to_str().unwrap())).unwrap();
    assert!(path.ends_with("Feature_FB_Scenario_FB_fcb082a4_results.xml"), "{path}");
    let xml = normalize_ts(&std::fs::read_to_string(&path).unwrap());
    assert!(xml.contains(
        r#"<failure message="EXPECTED RESULT: the scenario result is reported.&#10;ACTUAL RESULT: JUnit report generation failed: ValueError: boom detail" />"#
    ), "{xml}");
    assert!(xml.contains(r#"<property name="Feature File" value="" />"#), "{xml}");
    assert!(xml.contains("<system-out>Final Response: JUnit report generation failed: ValueError: boom detail</system-out>"), "{xml}");
    assert!(xml.contains(r#"time="0.0""#), "{xml}");
}
