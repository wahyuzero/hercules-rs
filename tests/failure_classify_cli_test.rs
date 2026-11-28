//! CLI integration tests for `failure-classify` input validation.
//!
//! Any non-object JSON input returns exit code 2 with `TypeError: case must be an object`
//! on stderr and empty stdout.

use std::process::Command;

const EXE: &str = env!("CARGO_BIN_EXE_oxidized_hercules");

/// Run `failure-classify <raw>` and return (rc, stdout, stderr).
fn run_failure_classify(raw: &str) -> (i32, String, String) {
    let out = Command::new(EXE)
        .arg("failure-classify")
        .arg(raw)
        .output()
        .expect("spawn oxidized_hercules failure-classify");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

const GUARD_ERR: &str = "TypeError: case must be an object\n";

/// One assertion per non-object shape: every JSON scalar/array/null must hit
/// stdout empty — never a silent `unclassified` coercion.
#[test]
fn guard_rejects_every_non_object_shape() {
    for raw in ["\"notdict\"", "null", "[1,2]", "5", "true", "\"\""] {
        let (rc, stdout, stderr) = run_failure_classify(raw);
        assert_eq!(rc, 2, "input {raw}: expected exit code 2, got {rc}");
        assert_eq!(stdout, "", "input {raw}: expected empty stdout");
        assert_eq!(stderr, GUARD_ERR, "input {raw}: stderr mismatch");
    }
}

#[test]
fn object_input_still_classifies() {
    let (rc, stdout, stderr) = run_failure_classify("{}");
    assert_eq!(rc, 0);
    assert_eq!(stderr, "");
    assert_eq!(
        stdout,
        "{\"category\":\"unclassified\",\"confidence\":0.1,\
         \"rationale\":\"No known failure signals matched the provided evidence.\",\
         \"signals\":[]}\n\
         ### Failure classification: `unclassified`\n\
         - **Confidence:** 0.10\n\
         - **Rationale:** No known failure signals matched the provided evidence.\n\
         - **Signals:** (none)\n"
    );
}

/// A non-object classification example stays intact: object input with a
/// recognizable signal classifies (does NOT hit the guard).
#[test]
fn object_input_with_signals_still_classifies() {
    let (rc, stdout, stderr) = run_failure_classify("{\"failure_message\":\"operation timed out after 45 seconds during page.goto\"}");
    assert_eq!(rc, 0);
    assert_eq!(stderr, "");
    assert!(stdout.contains("\"category\":\"environment\""), "got: {stdout}");
    assert!(stdout.contains("`timeout`"), "got: {stdout}");
}

#[test]
fn invalid_json_still_value_error() {
    let (rc, stdout, stderr) = run_failure_classify("{");
    assert_eq!(rc, 2);
    assert_eq!(stdout, "");
    assert_eq!(
        stderr,
        "ValueError: invalid case json: Expecting property name enclosed in double quotes: line 1 column 2 (char 1)\n"
    );
}
