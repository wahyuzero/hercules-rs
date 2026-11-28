
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicUsize, Ordering};
use oxidized_hercules::orchestrator::run_manager::{prepare_workspace, stdout_tail};

/// Unique-prefixed /tmp workspace with drop cleanup (EMLINK discipline).
struct TempRoot {
    path: String,
}
static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

impl TempRoot {
    fn new(tag: &str) -> TempRoot {
        let n = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = format!(
            "{}/runmgr_{}_{}",
            std::env::temp_dir().display(),
            std::process::id(),
            tag
        );
        let _ = std::fs::create_dir_all(format!("{}{}", path, n));
        TempRoot { path: format!("{}{}", path, n) }
    }

    fn feature(&self, name: &str) -> String {
        let path = format!("{}/{}", self.path, name);
        std::fs::write(&path, "Feature: demo\n  Scenario: ok\n    Given a thing\n")
            .expect("write feature");
        path
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

// ---------------------------------------------------------------------------
// shape contract from upstream test_prepare_workspace_* (test_run_manager.py)
// ---------------------------------------------------------------------------

#[test]
fn prepare_workspace_copies_feature_and_sibling_test_data() {
    let ws = TempRoot::new("pw");
    let feature = ws.feature("demo.feature");
    let test_data = format!("{}/test_data", ws.path);
    std::fs::create_dir_all(&test_data).expect("mkdir test_data");
    std::fs::write(format!("{}/users.json", test_data), "{\"user\": \"alice\"}").expect("users.json");

    let workspace = prepare_workspace(&format!("{}/runs", ws.path), &feature, 3).expect("workspace");

    // pw-result: <base>/scenario_3
    assert_eq!(workspace, format!("{}/runs/scenario_3", ws.path));
    let copied = format!("{}/opt/input/test.feature", workspace);
    let content = std::fs::read_to_string(&copied).expect("copied feature");
    assert!(content.contains("Feature: demo"), "copied feature content");
    assert!(
        std::path::Path::new(&format!("{}/opt/test_data/users.json", workspace)).is_file(),
        "sibling test_data copied into workspace opt/test_data"
    );
}

#[test]
fn prepare_workspace_without_test_data_leaves_no_test_data_dir() {
    let ws = TempRoot::new("pw2");
    let feature = ws.feature("demo.feature");

    let workspace = prepare_workspace(&ws.path, &feature, 0).expect("workspace");

    // Upstream test_prepare_workspace_without_test_data: opt/input exists,
    // opt/test_data does not.
    assert!(std::path::Path::new(&format!("{}/opt/input", workspace)).is_dir());
    assert!(!std::path::Path::new(&format!("{}/opt/test_data", workspace)).exists());
}

// ---------------------------------------------------------------------------
// (120 stdout lines L00..L119 + stderr "to stderr\n" → last-100 window)
// ---------------------------------------------------------------------------

const EXPECTED_TAIL: &str = concat!(
    "L22\nL23\nL24\nL25\nL26\nL27\nL28\nL29\nL30\nL31\nL32\nL33\nL34\nL35\nL36\nL37\nL38\nL39\nL40\n",
    "L41\nL42\nL43\nL44\nL45\nL46\nL47\nL48\nL49\nL50\nL51\nL52\nL53\nL54\nL55\nL56\nL57\nL58\nL59\nL60\n",
    "L61\nL62\nL63\nL64\nL65\nL66\nL67\nL68\nL69\nL70\nL71\nL72\nL73\nL74\nL75\nL76\nL77\nL78\nL79\nL80\n",
    "L81\nL82\nL83\nL84\nL85\nL86\nL87\nL88\nL89\nL90\nL91\nL92\nL93\nL94\nL95\nL96\nL97\nL98\nL99\nL100\n",
    "L101\nL102\nL103\nL104\nL105\nL106\nL107\nL108\nL109\nL110\nL111\nL112\nL113\nL114\nL115\nL116\nL117\nL118\nL119\n",
    "\n",
    "to stderr"
);

#[test]
fn stdout_tail_checks_last_100_lines_with_stderr_join() {
    let stdout: String = (0..120).map(|i| format!("L{:02}\n", i)).collect();
    let out = stdout_tail(stdout.as_bytes(), b"to stderr\n");
    assert_eq!(out, EXPECTED_TAIL);
}

#[test]
fn stdout_tail_empty_inputs_yield_empty_string() {
    assert_eq!(stdout_tail(b"", b""), "");
}
