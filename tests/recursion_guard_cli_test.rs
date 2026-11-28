//! CLI integration tests for JSONPath and error-args recursion depth limits.
//!
//! Enforces Python-compatible `RecursionError: maximum recursion depth exceeded`
//! (exit code 2) at the configured depth bounds for nested expressions.

use std::process::Command;

const EXE: &str = env!("CARGO_BIN_EXE_oxidized_hercules");

const REC_ERR: &str = "RecursionError: maximum recursion depth exceeded\n";

fn dot_chain(n: usize) -> String {
    format!("$.{}", vec!["a"; n].join("."))
}

fn bracket_chain(n: usize) -> String {
    format!("${}", vec!["['a']"; n].join(""))
}

fn balanced_array(n: usize) -> String {
    format!("{}{}", "[".repeat(n), "]".repeat(n))
}

/// Run `<cmd> <args...>` and return (rc, stdout, stderr).
fn run(cmd: &str, args: &[&str]) -> (i32, String, String) {
    let out = Command::new(EXE)
        .arg(cmd)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("spawn oxidized_hercules {cmd}: {e}"));
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn find_dot_flips_992_993() {
    let (rc, stdout, stderr) = run("jsonpath-find", &[&dot_chain(992), "{}"]);
    assert_eq!((rc, stdout.as_str(), stderr.as_str()), (0, "", ""));
    let (rc, stdout, stderr) = run("jsonpath-find", &[&dot_chain(993), "{}"]);
    assert_eq!(rc, 2);
    assert_eq!(stdout, "", "stdout must be empty at the flip");
    assert_eq!(stderr, REC_ERR);
    let (rc, stdout, stderr) = run("jsonpath-find", &[&dot_chain(993), "{\"a\":1}"]);
    assert_eq!((rc, stdout.as_str(), stderr.as_str()), (2, "", REC_ERR));
}

#[test]
fn find_bracket_flips_992_993() {
    let (rc, stdout, stderr) = run("jsonpath-find", &[&bracket_chain(992), "{}"]);
    assert_eq!((rc, stdout.as_str(), stderr.as_str()), (0, "", ""));
    let (rc, stdout, stderr) = run("jsonpath-find", &[&bracket_chain(993), "{}"]);
    assert_eq!((rc, stdout.as_str(), stderr.as_str()), (2, "", REC_ERR));
    let (rc, stdout, stderr) = run("jsonpath-find", &[&bracket_chain(1000), "{}"]);
    assert_eq!((rc, stdout.as_str(), stderr.as_str()), (2, "", REC_ERR));
}

#[test]
fn parent_flips_993_994() {
    let (rc, stdout, stderr) = run("jsonpath-parent", &[&dot_chain(993), "{}"]);
    assert_eq!((rc, stdout.as_str(), stderr.as_str()), (0, "null\n", ""));
    let (rc, stdout, stderr) = run("jsonpath-parent", &[&dot_chain(994), "{}"]);
    assert_eq!(rc, 2);
    assert_eq!(stdout, "", "stdout must be empty at the flip");
    assert_eq!(stderr, REC_ERR);
}

#[test]
fn singular_flips_995_996() {
    let (rc, stdout, stderr) = run("jsonpath-singular", &[&dot_chain(995)]);
    assert_eq!((rc, stdout.as_str(), stderr.as_str()), (0, "true\n", ""));
    let (rc, stdout, stderr) = run("jsonpath-singular", &[&dot_chain(996)]);
    assert_eq!((rc, stdout.as_str(), stderr.as_str()), (2, "", REC_ERR));
}

#[test]
fn leaf_has_no_guard() {
    let (rc, stdout, stderr) = run("jsonpath-leaf", &[&dot_chain(10000)]);
    assert_eq!((rc, stdout.as_str(), stderr.as_str()), (0, "a\n", ""));
    let (rc, stdout, stderr) = run("jsonpath-leaf", &[&dot_chain(499)]);
    assert_eq!((rc, stdout.as_str(), stderr.as_str()), (0, "a\n", ""));
}

#[test]
fn errargs_redact_flips_997_998() {
    let arg = balanced_array(997);
    let (rc, stdout, stderr) = run("errargs-redact", &[&arg]);
    assert_eq!(rc, 0);
    assert_eq!(stderr, "");
    assert_eq!(stdout, format!("{arg}\n"));
    let arg = balanced_array(998);
    let (rc, stdout, stderr) = run("errargs-redact", &[&arg]);
    assert_eq!(rc, 2);
    assert_eq!(stdout, "", "stdout must be empty at the flip");
    assert_eq!(stderr, REC_ERR);
    let arg = balanced_array(1000);
    let (rc, stdout, stderr) = run("errargs-redact", &[&arg]);
    assert_eq!((rc, stdout.as_str(), stderr.as_str()), (2, "", REC_ERR));
}

#[test]
fn bounded_depth_inputs_succeed() {
    let (rc, stdout, stderr) = run("jsonpath-find", &[&dot_chain(991), "{}"]);
    assert_eq!((rc, stdout.as_str(), stderr.as_str()), (0, "", ""));
    // Dot depth 990 on {"a":1} returns empty stdout.
    let (rc, stdout, stderr) = run("jsonpath-find", &[&dot_chain(990), "{\"a\":1}"]);
    assert_eq!((rc, stdout.as_str(), stderr.as_str()), (0, "", ""));
    // Depth 300 path against 300-level document finds the leaf value.
    let mut doc = String::from("\"leaf\"");
    for _ in 0..300 {
        doc = format!("{{\"a\":{doc}}}");
    }
    let (rc, stdout, stderr) = run("jsonpath-find", &[&dot_chain(300), &doc]);
    assert_eq!((rc, stdout.as_str(), stderr.as_str()), (0, "\"leaf\"\n", ""));
    // Bracket chain within bound returns empty stdout.
    let (rc, stdout, stderr) = run("jsonpath-find", &[&bracket_chain(991), "{}"]);
    assert_eq!((rc, stdout.as_str(), stderr.as_str()), (0, "", ""));
    // `jsonpath-parent` at depth 992 returns null.
    let (rc, stdout, stderr) = run("jsonpath-parent", &[&dot_chain(992), "{}"]);
    assert_eq!((rc, stdout.as_str(), stderr.as_str()), (0, "null\n", ""));
    // `jsonpath-singular` at depth 994 returns true.
    let (rc, stdout, stderr) = run("jsonpath-singular", &[&dot_chain(994)]);
    assert_eq!((rc, stdout.as_str(), stderr.as_str()), (0, "true\n", ""));
    // Bounded `errargs-redact` arrays echo cleanly.
    for n in [995usize, 996] {
        let arg = balanced_array(n);
        let (rc, stdout, stderr) = run("errargs-redact", &[&arg]);
        assert_eq!(rc, 0);
        assert_eq!(stderr, "");
        assert_eq!(stdout, format!("{arg}\n"));
    }
}

#[test]
fn deeply_nested_inputs_return_error() {
    let mut doc = String::from("leaf");
    for _ in 0..300 {
        doc = format!("{{\"a\":{doc}}}");
    }
    let (rc, stdout, stderr) = run("jsonpath-find", &[&dot_chain(300), &doc]);
    assert_eq!(rc, 2);
    assert_eq!(stdout, "");
    assert_eq!(
        stderr,
        "ValueError: invalid document json: Expecting value: line 1 column 1501 (char 1500)\n"
    );
}
