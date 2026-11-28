
#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use oxidized_hercules::orchestrator::suites::{
    append_suite_state, check_suite_config, cleanup_compiled_plans, load_suites, resolve_suite,
    SUITE_STATE_FILENAME,
};
use serde_json::json;

/// Unique-prefixed /tmp workspace with drop cleanup (EMLINK discipline).
struct TempRoot {
    path: String,
}
static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

impl TempRoot {
    fn new(tag: &str) -> TempRoot {
        let n = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = format!(
            "{}/orch_suites_{}_{}",
            std::env::temp_dir().display(),
            std::process::id(),
            tag
        );
        let _ = std::fs::create_dir_all(format!("{}{}", path, n));
        TempRoot { path: format!("{}{}", path, n) }
    }

    fn write(&self, name: &str, content: &str) -> String {
        let path = format!("{}/{}", self.path, name);
        std::fs::write(&path, content).expect("write fixture");
        path
    }

    fn feature(&self, name: &str) -> String {
        self.write(name, "Feature: demo\n  Scenario: ok\n    Given a thing\n")
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn err_text<E: std::fmt::Display>(e: E) -> String {
    format!("{}", e)
}


#[test]
fn check_suite_config_accepts_valid_and_rejects_unknown_cycle_empty() {
    let ws = TempRoot::new("csc");
    let feat = ws.feature("a.feature");
    let cfg = ws.write(
        "suites.yaml",
        &format!(
            "smoke:\n  description: Quick smoke checks\n  tests: [{}]\nregression:\n  tests: [{}]\n  depends_on: [smoke]\n",
            feat, feat
        ),
    );

    check_suite_config("smoke", &cfg).expect("valid suite must pass");
    check_suite_config("regression", &cfg).expect("suite with dependency must pass");

    let err = check_suite_config("nope", &cfg).unwrap_err();
    assert_eq!(
        err_text(&err),
        "ValueError: Unknown suite 'nope'. Known suites: regression, smoke."
    );

    let cyc = ws.write(
        "cycle.yaml",
        &format!(
            "a:\n  tests: [{}]\n  depends_on: [b]\nb:\n  tests: [{}]\n  depends_on: [a]\n",
            feat, feat
        ),
    );
    let err = check_suite_config("a", &cyc).unwrap_err();
    assert_eq!(
        err_text(&err),
        "ValueError: Dependency cycle detected involving suite 'a' (chain: ['a', 'b'])."
    );

    let empty = ws.write("empty.yaml", "empty:\n  tests: []\n");
    let err = check_suite_config("empty", &empty).unwrap_err();
    assert_eq!(err_text(&err), "ValueError: Suite 'empty' resolved to zero feature files.");

    let empty2 = ws.write("empty2.yaml", "");
    let err = check_suite_config("nope", &empty2).unwrap_err();
    assert_eq!(
        err_text(&err),
        format!("ValueError: Suites config {} is empty; define at least one suite.", empty2)
    );

    let missing = format!("{}/missing.yaml", ws.path);
    let err = check_suite_config("smoke", &missing).unwrap_err();
    assert_eq!(
        err_text(&err),
        format!("FileNotFoundError: Suites config not found: {}", missing)
    );
}


#[test]
fn resolve_suite_checks_cycle_unknown_missing_entry_and_empty_dir_messages() {
    let ws = TempRoot::new("rs");
    let feat = ws.feature("a.feature");
    let cfg = ws.write(
        "suites.yaml",
        &format!(
            "smoke:\n  tests: [{}]\nregression:\n  tests: [{}]\n  depends_on: [smoke]\n",
            feat, feat
        ),
    );

    let suites = load_suites(&cfg).expect("suites yaml loads");

    // Cycle detection in suite dependencies.
    let cyc = ws.write(
        "cycle.yaml",
        &format!(
            "a:\n  tests: [{}]\n  depends_on: [b]\nb:\n  tests: [{}]\n  depends_on: [a]\n",
            feat, feat
        ),
    );
    let cyc_suites = load_suites(&cyc).expect("cycle yaml loads");
    let err = resolve_suite(
        "a",
        &cyc_suites,
        &HashSet::<String>::new(),
        &mut Vec::<String>::new(),
        true,
        &mut std::collections::HashMap::<String, Vec<String>>::new(),
        None,
    )
    .unwrap_err();
    assert_eq!(
        err_text(&err),
        "ValueError: Dependency cycle detected involving suite 'a' (chain: ['a', 'b'])."
    );

    // Unknown suite name error.
    let err = resolve_suite(
        "nope",
        &suites,
        &HashSet::<String>::new(),
        &mut Vec::<String>::new(),
        true,
        &mut std::collections::HashMap::<String, Vec<String>>::new(),
        None,
    )
    .unwrap_err();
    assert_eq!(
        err_text(&err),
        "ValueError: Unknown suite 'nope'. Known suites: regression, smoke."
    );

    // Missing suite entry path error.
    let miss = ws.write("miss.yaml", "s:\n  tests: [gone.feature]\n");
    let miss_suites = load_suites(&miss).expect("missing-entry yaml loads");
    let err = resolve_suite(
        "s",
        &miss_suites,
        &HashSet::<String>::new(),
        &mut Vec::<String>::new(),
        true,
        &mut std::collections::HashMap::<String, Vec<String>>::new(),
        None,
    )
    .unwrap_err();
    assert_eq!(err_text(&err), "ValueError: Suite tests entry not found: gone.feature");

    // Empty test directory error.
    std::fs::create_dir_all(format!("{}/nofeat", ws.path)).expect("mkdir");
    let dirm = ws.write("dirm.yaml", &format!("s:\n  tests: [{}/nofeat]\n", ws.path));
    let dirm_suites = load_suites(&dirm).expect("dir yaml loads");
    let err = resolve_suite(
        "s",
        &dirm_suites,
        &HashSet::<String>::new(),
        &mut Vec::<String>::new(),
        true,
        &mut std::collections::HashMap::<String, Vec<String>>::new(),
        None,
    )
    .unwrap_err();
    assert_eq!(
        err_text(&err),
        format!(
            "ValueError: Suite tests entry '{}/nofeat' is a directory containing no .feature files.",
            ws.path
        )
    );
}


#[test]
fn append_suite_state_writes_expected_jsonl_line_bytes() {
    let ws = TempRoot::new("as");

    append_suite_state(
        &ws.path,
        "smoke",
        &json!({"total": 2, "passed": 2, "failed": 0, "errors": 0, "retries_used": 0}),
    );
    let state_file = format!("{}/{}", ws.path, SUITE_STATE_FILENAME);
    let bytes = std::fs::read(&state_file).expect("suite_state file exists");
    assert_eq!(
        String::from_utf8(bytes).expect("utf8"),
        "{\"suite\": \"smoke\", \"total\": 2, \"passed\": 2, \"failed\": 0, \"errors\": 0, \"retries_used\": 0}\n"
    );

    append_suite_state(&ws.path, "weird", &json!({"n": 123, "s": "x", "b": true, "f": 1.5}));
    let content = std::fs::read_to_string(&state_file).expect("read back");
    let second = content.lines().nth(1).expect("second line");
    assert_eq!(second, "{\"suite\": \"weird\", \"n\": 123, \"s\": \"x\", \"b\": true, \"f\": 1.5}");
}

/// Upstream `test_append_suite_state_concurrent_appends_stay_intact` contract
/// (2 concurrent writers): every appended line stays whole and valid JSON.
#[test]
fn append_suite_state_concurrent_appends_stay_intact() {
    let ws = TempRoot::new("asconc");
    let workroot = ws.path.clone();
    let seq = std::sync::Arc::new(AtomicUsize::new(0));

    let handles: Vec<_> = (0..2)
        .map(|_| {
            let workroot = workroot.clone();
            let seq = seq.clone();
            std::thread::spawn(move || {
                for _ in 0..8 {
                    let index = seq.fetch_add(1, Ordering::SeqCst);
                    append_suite_state(
                        &workroot,
                        &format!("suite_{}", index),
                        &json!({"total": 1, "passed": 1, "failed": 0, "errors": 0, "retries_used": 0}),
                    );
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().expect("writer thread");
    }

    let state_file = format!("{}/{}", workroot, SUITE_STATE_FILENAME);
    let content = std::fs::read_to_string(&state_file).expect("state file");
    let lines: Vec<&str> = content.lines().collect();
    assert_eq!(lines.len(), 16, "append-only JSONL: one whole record per completion");
    let mut suites: Vec<String> = lines
        .iter()
        .map(|line| {
            let record: serde_json::Value =
                serde_json::from_str(line).expect("every line is valid JSON (no interleaving)");
            record["suite"].as_str().expect("suite key").to_string()
        })
        .collect();
    suites.sort();
    let mut expected: Vec<String> = (0..16).map(|i| format!("suite_{}", i)).collect();
    expected.sort();
    assert_eq!(suites, expected);
}


#[test]
fn suites_cli_main_exit_codes_match_expected() {
    let ws = TempRoot::new("cli");
    let feat = ws.feature("a.feature");
    let cfg = ws.write(
        "suites.yaml",
        &format!("smoke:\n  tests: [{}]\n", feat),
    );
    let argv_config = |name: &str, config: &str| -> Vec<String> {
        vec![name.to_string(), "--config".to_string(), config.to_string()]
    };

    // Missing config, unknown suite, and offline CLI execution return exit status 2.
    assert_eq!(
        oxidized_hercules::orchestrator::suites::main(&argv_config("smoke", &format!("{}/missing.yaml", ws.path))),
        2
    );
    assert_eq!(oxidized_hercules::orchestrator::suites::main(&argv_config("nope", &cfg)), 2);
    assert_eq!(oxidized_hercules::orchestrator::suites::main(&argv_config("smoke", &cfg)), 2);
}

// ---------------------------------------------------------------------------
// cleanup_compiled_plans — keep_workspaces opt-out is env-gated at call time
// (upstream HERCULES_KEEP_WORKSPACES=1). Single-threaded env mutation.
// ---------------------------------------------------------------------------

#[test]
fn cleanup_compiled_plans_removes_dirs_and_respects_keep_workspaces_opt_out() {
    let ws = TempRoot::new("ccp");
    let dir = format!("{}/compiled_plan_x", ws.path);
    std::fs::create_dir_all(&dir).expect("mkdir");
    cleanup_compiled_plans(&[dir.clone()]).expect("cleanup never fails");
    assert!(!std::path::Path::new(&dir).exists(), "compiled dir removed");

    // Opt-out keeps the tree.
    std::env::set_var("HERCULES_KEEP_WORKSPACES", "1");
    let kept = format!("{}/compiled_plan_keep", ws.path);
    std::fs::create_dir_all(&kept).expect("mkdir");
    cleanup_compiled_plans(&[kept.clone()]).expect("cleanup never fails");
    assert!(std::path::Path::new(&kept).exists(), "keep_workspaces opt-out preserves dir");
    std::env::remove_var("HERCULES_KEEP_WORKSPACES");
    cleanup_compiled_plans(&[kept.clone()]).expect("cleanup never fails");
    assert!(!std::path::Path::new(&kept).exists(), "removed after opt-out cleared");
}
