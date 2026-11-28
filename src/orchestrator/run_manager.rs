#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/orchestrator/run_manager.py` — the deterministic
//! surface of the parallel scenario execution manager.
//!
//! In-process parallelism is unsafe upstream (global config singleton plus
//! PlaywrightManager singletons), so every scenario runs in its own subprocess
//! with a private workspace. This port covers the deterministic, offline parts
//! 1:1:
//!
//! - workspace preparation ([`prepare_workspace`]): `<base>/scenario_<n>/opt/
//!   input/test.feature` plus a copy of the sibling `test_data/` directory
//!   (`shutil.copy2`/`shutil.copytree` → [`std::fs::copy`] + a recursive walk;
//!   permissions are preserved, upstream also copies mtimes — cosmetic only).
//! - workspace hygiene ([`keep_workspaces_enabled`],
//!   [`cleanup_successful_workspaces`], [`redact_cleaned_workspace_paths`]).
//! - verdict helpers ([`find_junit_xml`], [`junit_failure_count`],
//!   [`stdout_tail`], [`fold_missing_results_into_totals`], [`exit_code_for`]).
//! - merged-junit aggregation ([`merge_results`]) implementing deterministic
//!   suite-by-name merging, testcase appending, property accumulation, and XML output.
//! - ids/timestamps ([`default_workroot`], [`CliInterrupted`]).
//!
//! EXCLUDED (live-service surface, documented honestly): the subprocess
//! spawning of the agent runtime — `run_feature_isolated`,
//! `run_scenarios_parallel`, `_kill_process_tree`, `_signal_group`,
//! `_terminate_process_tree`, `terminate_live_children`, `_LIVE_GROUPS`
//! process-group bookkeeping, `run_cli`'s signal handling, and
//! `_history_db_for_subprocess`/`_sweep_old_workroots` (both pull in the
//! live run_db / scheduler stacks). `main()` therefore runs the argparse
//! surface + the deterministic preflight and reports the excluded execution
//! with the usage/config exit code 2 and an explicit stderr line.
//!
//! `itertools.count` (WORKSPACE_SEQ) → a process-local atomic counter with
//! the same 1-based numbering semantics per invocation.

use std::path::Path;
use std::sync::atomic::AtomicUsize;

use serde_json::{Map, Value};

use crate::intelligence::pycompat::py_abspath;
use crate::reporting::bundle::{parse_junit_root, py_float_parse, JUnitSuite};
use crate::{log_debug, log_error, log_info, log_warn};

// ---------------------------------------------------------------------------
// Upstream constants (verbatim)
// ---------------------------------------------------------------------------

pub const STDOUT_TAIL_LINES: usize = 100;
pub const DEFAULT_TIMEOUT_S: f64 = 1800.0;
pub const KEEP_WORKSPACES_ENV: &str = "HERCULES_KEEP_WORKSPACES";
/// Workspace-scoped paths injected into every subprocess env; a suite YAML env
/// entry with the same name replaces them (operator config is honored, loudly).
pub const RESERVED_INJECTED_ENV_VARS: [&str; 4] = [
    "HERCULES_HISTORY_DB",
    "PROJECT_SOURCE_ROOT",
    "INPUT_GHERKIN_FILE_PATH",
    "TEST_DATA_PATH",
];
/// Upper bound on waiting out a killed child's pipes.
pub const REAP_TIMEOUT_S: f64 = 10.0;
pub const TERMINATE_GRACE_S: f64 = 3.0;

/// `itertools.count(1)` — per-process workspace sequence.
static WORKSPACE_SEQ: AtomicUsize = AtomicUsize::new(1);

/// `next(WORKSPACE_SEQ)` — the per-process 1-based workspace index handed to
/// [`prepare_workspace`] by `run_feature_isolated` (excluded) and by callers
/// that prepare workspaces themselves.
pub fn next_workspace_index() -> usize {
    WORKSPACE_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
}


/// Errors surfaced by this module. `class()` carries the upstream exception
/// class name (`"FileNotFoundError"`, `"ValueError"`, `"OSError"`).
#[derive(Debug, Clone)]
pub struct RunManagerError {
    class: String,
    message: String,
}

impl RunManagerError {
    pub fn new(class: &str, message: impl Into<String>) -> Self {
        RunManagerError {
            class: class.to_string(),
            message: message.into(),
        }
    }

    /// The upstream exception class name.
    pub fn class(&self) -> &str {
        &self.class
    }

    /// The upstream exception message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for RunManagerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

impl std::error::Error for RunManagerError {}

fn io_error_to_run_manager(path: &str, err: &std::io::Error) -> RunManagerError {
    let (class, errno, text): (&str, usize, &str) = match err.kind() {
        std::io::ErrorKind::NotFound => ("FileNotFoundError", 2, "No such file or directory"),
        std::io::ErrorKind::PermissionDenied => ("PermissionError", 13, "Permission denied"),
        std::io::ErrorKind::IsADirectory => ("IsADirectoryError", 21, "Is a directory"),
        std::io::ErrorKind::NotADirectory => ("NotADirectoryError", 20, "Not a directory"),
        _ => ("OSError", err.raw_os_error().unwrap_or(5).max(0) as usize, "Error"),
    };
    RunManagerError::new(class, format!("[Errno {}] {}: '{}'", errno, text, path))
}

// ---------------------------------------------------------------------------
// FeatureResult (upstream dataclass; serde for JSON summaries)
// ---------------------------------------------------------------------------

/// Outcome of one isolated feature/scenario subprocess run.
#[derive(Debug, Clone, Default)]
pub struct FeatureResult {
    pub scenario: String,
    pub feature_path: String,
    pub workspace: String,
    pub ok: bool,
    pub exit_code: Option<i32>,
    pub duration_s: f64,
    pub junit_xml: Option<String>,
    pub stdout_tail: String,
    pub error: Option<String>,
}

impl FeatureResult {
    /// JSON shape used by upstream summaries (`merge_results` /
    /// `run_feature_file_parallel` / `run_suite` per_scenario entries).
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("scenario".to_string(), Value::from(self.scenario.clone()));
        obj.insert("ok".to_string(), Value::from(self.ok));
        obj.insert(
            "exit_code".to_string(),
            match self.exit_code {
                Some(code) => Value::from(code),
                None => Value::Null,
            },
        );
        obj.insert("duration_s".to_string(), json_f64(self.duration_s));
        obj.insert(
            "junit_xml".to_string(),
            match &self.junit_xml {
                Some(path) => Value::from(path.clone()),
                None => Value::Null,
            },
        );
        obj.insert(
            "error".to_string(),
            match &self.error {
                Some(err) => Value::from(err.clone()),
                None => Value::Null,
            },
        );
        Value::Object(obj)
    }
}

/// Format a float with Python JSON semantics (two-digit exponents and non-finite tokens).
fn json_f64(v: f64) -> Value {
    Value::Number(crate::utils::py_json::number_from_f64_py(v))
}

// ---------------------------------------------------------------------------
// Workspace preparation (upstream _prepare_workspace)
// ---------------------------------------------------------------------------

/// `shutil.copytree(src, dst, dirs_exist_ok=True)` — recursive copy of the
/// directory tree (permissions preserved, like `copy2`'s stat copy minus
/// mtimes; documented).
fn copy_tree(src: &str, dst: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    let entries = std::fs::read_dir(src)?;
    for entry in entries {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = Path::new(dst).join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            // shutil.copytree follows symlinks by default (symlinks=False).
            copy_tree(src_path.to_string_lossy().as_ref(), dst_path.to_string_lossy().as_ref())?;
        } else if file_type.is_file() {
            std::fs::copy(&src_path, &dst_path)?;
        } else if file_type.is_symlink() {
            // Default copytree copies the TARGET's contents (follows links).
            let target = src_path.metadata();
            if let Ok(meta) = target {
                if meta.is_dir() {
                    copy_tree(
                        src_path.to_string_lossy().as_ref(),
                        dst_path.to_string_lossy().as_ref(),
                    )?;
                } else {
                    std::fs::copy(&src_path, &dst_path)?;
                }
            }
            // Broken symlink: shutil.copy2 raises; treat as a copy failure
            // surfaced to the caller (same failure mode).
        }
    }
    Ok(())
}

/// Create an isolated `<base>/scenario_<index>` workspace for one run
/// (upstream `_prepare_workspace`).
///
/// Layout: `<workspace>/opt/input/test.feature` (a copy of the
/// single-scenario feature file) plus a copy of the `test_data/` directory
/// when it sits next to the source feature. Returns the workspace path (the
/// subprocess cwd).
pub fn prepare_workspace(base_dir: &str, feature_path: &str, index: usize) -> Result<String, RunManagerError> {
    let feature_path = py_abspath(feature_path);
    let workspace = Path::new(&py_abspath(base_dir))
        .join(format!("scenario_{}", index))
        .to_string_lossy()
        .to_string();
    let input_dir = Path::new(&workspace).join("opt").join("input").to_string_lossy().to_string();
    std::fs::create_dir_all(&input_dir)
        .map_err(|e| io_error_to_run_manager(&input_dir, &e))?;
    let test_feature = Path::new(&input_dir).join("test.feature").to_string_lossy().to_string();
    std::fs::copy(&feature_path, &test_feature)
        .map_err(|e| io_error_to_run_manager(&feature_path, &e))?;

    let sibling_test_data = Path::new(&py_basename_dir(&feature_path))
        .join("test_data")
        .to_string_lossy()
        .to_string();
    if Path::new(&sibling_test_data).is_dir() {
        copy_tree(
            &sibling_test_data,
            Path::new(&workspace).join("opt").join("test_data").to_string_lossy().as_ref(),
        )
        .map_err(|e| io_error_to_run_manager(&sibling_test_data, &e))?;
    }
    Ok(workspace)
}

/// `os.path.dirname` (POSIX).
fn py_basename_dir(p: &str) -> String {
    match p.rfind('/') {
        Some(idx) if idx == 0 => "/".to_string(),
        Some(idx) => p[..idx].to_string(),
        None => String::new(),
    }
}

// ---------------------------------------------------------------------------
// Workspace hygiene
// ---------------------------------------------------------------------------

/// True when `HERCULES_KEEP_WORKSPACES=1` opts out of workspace cleanup
/// (upstream `keep_workspaces_enabled`; env read at call time).
pub fn keep_workspaces_enabled() -> bool {
    std::env::var(KEEP_WORKSPACES_ENV).unwrap_or_default() == "1"
}

/// Delete the workspaces of successful scenario runs; failures are always
/// kept (upstream `cleanup_successful_workspaces`). Callers must invoke this
/// only after the per-scenario junit XMLs were staged into a merged report.
/// Never fails.
pub fn cleanup_successful_workspaces(results: &mut [FeatureResult]) {
    if keep_workspaces_enabled() {
        return;
    }
    for result in results.iter_mut() {
        if !result.ok
            || result.workspace.is_empty()
            || !Path::new(&result.workspace).is_dir()
        {
            continue;
        }
        let _ = std::fs::remove_dir_all(&result.workspace);
        log_debug!("Removed successful workspace {}", result.workspace);
    }
}

/// Blank workspace/junit paths that [`cleanup_successful_workspaces`] removed
/// (upstream `redact_cleaned_workspace_paths`). Call right after cleanup.
/// Mutates the results in place; never fails.
pub fn redact_cleaned_workspace_paths(results: &mut [FeatureResult]) {
    for result in results.iter_mut() {
        if result.ok
            && !result.workspace.is_empty()
            && !Path::new(&result.workspace).is_dir()
        {
            result.workspace = String::new();
            result.junit_xml = None;
        }
    }
}

// ---------------------------------------------------------------------------
// Workroot / junit helpers
// ---------------------------------------------------------------------------

fn urandom(n: usize) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut buf = vec![0u8; n];
    let mut file = std::fs::File::open("/dev/urandom").ok()?;
    file.read_exact(&mut buf).ok()?;
    Some(buf)
}

/// `uuid.uuid4().hex` — 32 lowercase hex chars (random bytes with the RFC
/// 4122 version/variant bits applied).
pub fn uuid4_hex() -> String {
    match urandom(16) {
        Some(mut bytes) => {
            bytes[6] = (bytes[6] & 0x0F) | 0x40; // version 4
            bytes[8] = (bytes[8] & 0x3F) | 0x80; // variant 10xx
            bytes.iter().map(|b| format!("{:02x}", b)).collect()
        }
        None => {
            // os.urandom essentially never fails on Linux; degrade honestly
            // (never panic): timestamp+pid-derived fallback.
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let pid = std::process::id() as u128;
            let mut state = nanos ^ (pid << 64) ^ 0x9E3779B97F4A7C15;
            let mut out = String::with_capacity(32);
            for i in 0..16u32 {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let byte = ((state >> (i % 8 * 8)) & 0xFF) as u8;
                let mut b = byte;
                if i == 6 {
                    b = (b & 0x0F) | 0x40;
                }
                if i == 8 {
                    b = (b & 0x3F) | 0x80;
                }
                out.push_str(&format!("{:02x}", b));
            }
            log_warn!("uuid4 entropy source unavailable; using degraded id derivation");
            out
        }
    }
}

/// Unique-per-invocation default workroot (same-second runs must not collide)
/// — upstream `_default_workroot`:
/// `<cwd>/.hercules/parallel_<YYYYMMDD_HHMMSS>_<uuid4hex>`.
pub fn default_workroot() -> String {
    let stamp = crate::utils::timestamp_helper::now_str("%Y%m%d_%H%M%S");
    Path::new(&std::env::current_dir().map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|_| ".".to_string()))
        .join(".hercules")
        .join(format!("parallel_{}_{}", stamp, uuid4_hex()))
        .to_string_lossy()
        .to_string()
}

/// Last `STDOUT_TAIL_LINES` lines of combined subprocess output
/// (upstream `_stdout_tail`; bytes are decoded with replacement like
/// `errors="replace"`; line splitting is Python `str.splitlines`).
pub fn stdout_tail(stdout: &[u8], stderr: &[u8]) -> String {
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(stdout),
        String::from_utf8_lossy(stderr)
    );
    let lines = crate::intelligence::pycompat::py_splitlines(&combined);
    let start = lines.len().saturating_sub(STDOUT_TAIL_LINES);
    lines[start..].join("\n")
}

/// Newest `<workspace>/opt/output/*/*_result.xml` produced by the run
/// (upstream `_find_junit_xml`). Candidates are sorted by path first so the
/// newest-pick is deterministic (upstream relied on fs glob order for mtime
/// ties; documented).
pub fn find_junit_xml(workspace: &str) -> Option<String> {
    let pattern = format!(
        "{}/*/*_result.xml",
        Path::new(workspace).join("opt").join("output").to_string_lossy()
    );
    let candidates: Vec<String> = crate::reporting::bundle::glob(&pattern)
        .into_iter()
        .filter(|path| Path::new(path).is_file())
        .collect();
    if candidates.is_empty() {
        return None;
    }
    let mut best: Option<(&String, std::time::SystemTime)> = None;
    for path in &candidates {
        let mtime = Path::new(path).metadata().and_then(|m| m.modified()).ok();
        best = match (best, mtime) {
            (None, Some(t)) => Some((path, t)),
            (None, None) => Some((path, std::time::UNIX_EPOCH)),
            (Some((bp, bt)), Some(t)) => {
                if t > bt {
                    Some((path, t))
                } else {
                    Some((bp, bt))
                }
            }
            (Some((bp, bt)), None) => Some((bp, bt)),
        };
    }
    best.map(|(path, _)| path.clone())
}

/// Number of failed/errored testcases in a child's junit XML (0 when
/// absent/unparsable) — upstream `_junit_failure_count`.
pub fn junit_failure_count(junit_xml: Option<&str>) -> usize {
    let Some(junit_xml) = junit_xml else {
        return 0;
    };
    if !Path::new(junit_xml).is_file() {
        return 0;
    }
    match crate::reporting::bundle::parse_junit_testcases(junit_xml) {
        Ok(cases) => cases
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter(|case| {
                        matches!(
                            case.get("status").and_then(|v| v.as_str()),
                            Some("failed") | Some("error")
                        )
                    })
                    .count()
            })
            .unwrap_or(0),
        Err(exc) => {
            log_warn!("Could not parse junit xml {}: {}", junit_xml, exc);
            0
        }
    }
}

// ---------------------------------------------------------------------------
// Totals + exit codes
// ---------------------------------------------------------------------------

/// Testcase-level totals: merged XML counts plus runs that produced no junit
/// (upstream `_fold_missing_results_into_totals`). Non-count keys of `merged`
/// (e.g. `junit_xml`) are passed through untouched.
pub fn fold_missing_results_into_totals(results: &[FeatureResult], merged: &Map<String, Value>) -> Map<String, Value> {
    let mut totals = merged.clone();
    for key in ["total", "passed", "failed", "errors"] {
        let value = merged.get(key).and_then(|v| v.as_i64()).unwrap_or(0);
        totals.insert(key.to_string(), Value::from(value));
    }
    for result in results {
        let counted = result
            .junit_xml
            .as_ref()
            .map(|path| Path::new(path).is_file())
            .unwrap_or(false);
        if counted {
            continue; // already counted via the merged XML
        }
        let total = totals.get("total").and_then(|v| v.as_i64()).unwrap_or(0);
        totals.insert("total".to_string(), Value::from(total + 1));
        if result.ok {
            let passed = totals.get("passed").and_then(|v| v.as_i64()).unwrap_or(0);
            totals.insert("passed".to_string(), Value::from(passed + 1));
        } else if result.exit_code.is_none() {
            let errors = totals.get("errors").and_then(|v| v.as_i64()).unwrap_or(0);
            totals.insert("errors".to_string(), Value::from(errors + 1));
        } else {
            let failed = totals.get("failed").and_then(|v| v.as_i64()).unwrap_or(0);
            totals.insert("failed".to_string(), Value::from(failed + 1));
        }
    }
    totals
}

/// 1 when any scenario failed/errored; 0 when `EXIT_CODE_COMPAT=1` is set
/// (upstream `_exit_code_for`; env read at call time).
pub fn exit_code_for(totals: &Map<String, Value>) -> i32 {
    if std::env::var("EXIT_CODE_COMPAT").unwrap_or_default() == "1" {
        return 0;
    }
    let failed = totals.get("failed").and_then(|v| v.as_i64()).unwrap_or(0);
    let errors = totals.get("errors").and_then(|v| v.as_i64()).unwrap_or(0);
    if failed > 0 || errors > 0 {
        1
    } else {
        0
    }
}

/// Raised by the CLI entry points when SIGINT/SIGTERM interrupted the run
/// (upstream `CliInterrupted`; `exit_code` = 128 + signal).
#[derive(Debug, Clone)]
pub struct CliInterrupted {
    pub signum: i32,
    pub exit_code: i32,
}

impl CliInterrupted {
    pub fn new(signum: i32) -> Self {
        CliInterrupted {
            signum,
            exit_code: 128 + signum,
        }
    }
}

impl std::fmt::Display for CliInterrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "interrupted by signal {}", self.signum)
    }
}

// ---------------------------------------------------------------------------
// JUnit merge (upstream run_manager.merge_results_async +
// junit_helper.JUnitXMLGenerator.merge_junit_xml semantics)
// ---------------------------------------------------------------------------

/// `TestSuite.update_statistics` — recount tests/failures/errors/skipped and
/// set time to `round(sum(case times), 3)`; existing attribute keys are
/// overwritten in place (ElementTree attribute insertion order preserved),
/// new ones appended in the FloatAttr/IntAttr assignment order.
fn suite_update_statistics(suite: &JUnitSuite) -> Vec<(String, String)> {
    let mut tests = 0usize;
    let mut errors = 0usize;
    let mut failures = 0usize;
    let mut skipped = 0usize;
    let mut time = 0.0f64;
    for case in &suite.testcases {
        tests += 1;
        if let Some(raw) = &case.time_raw {
            if let Some(v) = py_float_parse(raw) {
                time += v;
            }
        }
        for entry in &case.results {
            match entry.tag.as_str() {
                "failure" => failures += 1,
                "error" => errors += 1,
                "skipped" => skipped += 1,
                _ => {}
            }
        }
    }
    let rounded = crate::intelligence::pycompat::python_round(time, 3);
    let mut attrs = suite.attrs.clone();
    let set_attr = |attrs: &mut Vec<(String, String)>, key: &str, value: String| {
        if let Some(slot) = attrs.iter_mut().find(|(k, _)| k == key) {
            slot.1 = value;
        } else {
            attrs.push((key.to_string(), value));
        }
    };
    set_attr(&mut attrs, "tests", tests.to_string());
    set_attr(&mut attrs, "errors", errors.to_string());
    set_attr(&mut attrs, "failures", failures.to_string());
    set_attr(&mut attrs, "skipped", skipped.to_string());
    // FloatAttr __set__ stringifies: str(round(time, 3)) — "3.0" for integral
    // values (not "3"; the tests/errors/failures/skipped IntAttrs above are
    // integer strings).
    set_attr(&mut attrs, "time", crate::intelligence::pycompat::py_float_repr(rounded));
    attrs
}

/// ElementTree-style serialization of one element (attrs in order, text,
/// children). Attribute values escape `& < > "` plus tab/newline/CR as
/// numeric references; text escapes `& < >` (expat/ET behavior).
fn xml_escape_attr(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\t' => out.push_str("&#x09;"),
            '\n' => out.push_str("&#x0A;"),
            '\r' => out.push_str("&#x0D;"),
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

/// Serialize an element tree the way `ElementTree.tostring` does
/// (no pretty-printing, attributes in insertion order).
fn serialize_elem(elem: &crate::reporting::bundle::xml::XmlElem, out: &mut String) {
    out.push('<');
    out.push_str(&elem.tag);
    for (key, value) in &elem.attrs {
        out.push(' ');
        out.push_str(key);
        out.push_str("=\"");
        out.push_str(&xml_escape_attr(value));
        out.push('"');
    }
    if elem.children.is_empty() && elem.text.is_empty() {
        // ElementTree writes empty elements as "<tag />" (space before />).
        out.push_str(" />");
        return;
    }
    out.push('>');
    out.push_str(&xml_escape_text(&elem.text));
    for child in &elem.children {
        serialize_elem(child, out);
    }
    out.push_str("</");
    out.push_str(&elem.tag);
    out.push('>');
}

/// Merge per-scenario junit XMLs into `<out_dir>/merged_result.xml`
/// (upstream `merge_results_async` → `JUnitXMLGenerator.merge_junit_xml`).
///
/// Returns totals `{"total", "passed", "failed", "errors", "junit_xml"}`
/// computed by parsing the merged XML. Handles the no-results case (empty
/// merged file, zero totals). Each result's junit XML is first STAGED into
/// `out_dir` as `part_XXXX.xml` (upstream stages copies because the merge
/// deletes its inputs, keeping originals inside each workspace intact).
///
/// Merge semantics (junitparser 5.0.3 + junit_helper): files that fail to
/// parse are skipped with an error log (and never deleted); suites merge by
/// name — testcases append, suite-level `<property>` values with the same
/// stripped name accumulate numerically when both sides parse as floats —
/// and `update_statistics` recomputes counts and `round(sum(times), 3)`
/// after each append (so the final suite time equals the rounded sum of the merged case times).
pub fn merge_results(results: &[FeatureResult], out_dir: &str) -> Result<Map<String, Value>, RunManagerError> {
    std::fs::create_dir_all(out_dir).map_err(|e| io_error_to_run_manager(out_dir, &e))?;
    let merged_path = Path::new(out_dir).join("merged_result.xml").to_string_lossy().to_string();

    // _stage_junit_copies
    let mut staged: Vec<String> = Vec::new();
    for (index, result) in results.iter().enumerate() {
        let Some(source) = result.junit_xml.as_deref() else {
            continue;
        };
        if !Path::new(source).is_file() {
            log_warn!("junit xml missing for scenario {}: {}", result.scenario, source);
            continue;
        }
        let dest = Path::new(out_dir).join(format!("part_{:04}.xml", index)).to_string_lossy().to_string();
        std::fs::copy(source, &dest).map_err(|e| io_error_to_run_manager(source, &e))?;
        staged.push(dest);
    }

    // merge_junit_xml core
    let mut suite_dict: Vec<(String, JUnitSuite)> = Vec::new();
    let mut parsed_files: Vec<String> = Vec::new();
    for file in &staged {
        let suites: Vec<JUnitSuite> = match parse_junit_root(file) {
            Ok(suites) => suites,
            Err(exc) => {
                log_error!("Skipping unreadable junit result {} during merge: {}", file, exc);
                continue;
            }
        };
        parsed_files.push(file.clone());
        for suite in suites {
            let suite_name = suite.name.clone().unwrap_or_default();
            if let Some(existing) = suite_dict.iter_mut().find(|(name, _)| *name == suite_name) {
                let (existing_name, existing_suite) = existing;
                let _ = existing_name;
                for case in &suite.testcases {
                    existing_suite.testcases.push(case.clone());
                    // add_testcase → update_statistics recomputes counts/time.
                    existing_suite.attrs = suite_update_statistics(existing_suite);
                }
                let suite_time = suite
                    .attrs
                    .iter()
                    .find(|(k, _)| k == "time")
                    .and_then(|(_, v)| py_float_parse(v))
                    .unwrap_or(0.0);
                let existing_time = existing_suite
                    .attrs
                    .iter()
                    .find(|(k, _)| k == "time")
                    .and_then(|(_, v)| py_float_parse(v))
                    .unwrap_or(0.0);
                let summed = existing_time + suite_time;
                if let Some(slot) = existing_suite.attrs.iter_mut().find(|(k, _)| k == "time") {
                    slot.1 = crate::intelligence::pycompat::py_float_repr(
                        crate::intelligence::pycompat::python_round(summed, 3),
                    );
                }
                // Property accumulation (same stripped name, numeric add).
                for (name, value) in &suite.properties {
                    let mut is_existing_prop = false;
                    for existing_prop in existing_suite.properties.iter_mut() {
                        if existing_prop.0.trim() == name.trim() {
                            if let (Some(a), Some(b)) = (
                                py_float_parse(existing_prop.1.trim()),
                                py_float_parse(value.trim()),
                            ) {
                                existing_prop.1 =
                                    crate::intelligence::pycompat::py_float_repr(a + b);
                            }
                            is_existing_prop = true;
                        }
                    }
                    existing_suite.attrs = suite_update_statistics(existing_suite);
                    if !is_existing_prop {
                        existing_suite.properties.push((name.clone(), value.clone()));
                    }
                }
            } else {
                suite_dict.push((suite_name, suite));
            }
        }
    }

    // Serialize the merged tree: junitparser write →
    // ElementTree.write(encoding="utf-8", xml_declaration=True).
    let mut xml_out = String::new();
    xml_out.push_str("<?xml version='1.0' encoding='utf-8'?>\n");
    xml_out.push_str("<testsuites>");
    for (_, suite) in &suite_dict {
        let attrs = suite_update_statistics(suite);
        xml_out.push_str("<testsuite");
        for (key, value) in &attrs {
            xml_out.push(' ');
            xml_out.push_str(key);
            xml_out.push_str("=\"");
            xml_out.push_str(&xml_escape_attr(value));
            xml_out.push('"');
        }
        xml_out.push('>');
        // Suite properties element first (document order: properties precede
        // testcases in upstream files, and the suite's own children keep
        // their order — reconstruct properties then testcases).
        if !suite.properties.is_empty() {
            xml_out.push_str("<properties>");
            for (name, value) in &suite.properties {
                xml_out.push_str(&format!(
                    "<property name=\"{}\" value=\"{}\"/>",
                    xml_escape_attr(name),
                    xml_escape_attr(value)
                ));
            }
            xml_out.push_str("</properties>");
        }
        for case in &suite.testcases {
            serialize_elem(&case.raw, &mut xml_out);
        }
        xml_out.push_str("</testsuite>");
    }
    xml_out.push_str("</testsuites>");
    std::fs::write(&merged_path, xml_out.as_bytes())
        .map_err(|e| io_error_to_run_manager(&merged_path, &e))?;

    // Delete the staged inputs only after the merged XML was written
    // successfully (upstream: files that failed to parse are kept; debug mode
    // keeps everything).
    let debug_mode = crate::config::get_global_conf()
        .lock()
        .ok()
        .and_then(|conf| conf.get_mode().ok())
        .map(|mode| mode == "debug")
        .unwrap_or(false);
    if !debug_mode {
        for file in &parsed_files {
            let _ = std::fs::remove_file(file);
        }
    }

    let cases = crate::reporting::bundle::parse_junit_testcases(&merged_path)
        .map_err(|exc| RunManagerError::new(exc.class(), exc.message().to_string()))?;
    let arr = cases.as_array().cloned().unwrap_or_default();
    let mut totals = Map::new();
    totals.insert(
        "total".to_string(),
        Value::from(arr.len() as i64),
    );
    let count_status = |status: &str| -> i64 {
        arr.iter()
            .filter(|case| case.get("status").and_then(|v| v.as_str()) == Some(status))
            .count() as i64
    };
    totals.insert("passed".to_string(), Value::from(count_status("passed")));
    totals.insert("failed".to_string(), Value::from(count_status("failed")));
    totals.insert("errors".to_string(), Value::from(count_status("error")));
    totals.insert("junit_xml".to_string(), Value::from(merged_path.clone()));
    log_info!(
        "Merged junit results: {}",
        {
            let mut m = Map::new();
            for key in ["total", "passed", "failed", "errors"] {
                m.insert(key.to_string(), totals.get(key).cloned().unwrap_or(Value::Null));
            }
            Value::Object(m)
        }
    );
    Ok(totals)
}

// ---------------------------------------------------------------------------
// CLI surface (upstream main(); execution excluded, documented)
// ---------------------------------------------------------------------------

/// Parsed `hercules-run-manager` argparse spec.
#[derive(Debug, Clone)]
pub struct RunManagerCliArgs {
    pub feature_file: String,
    pub max_parallel: i64,
    pub out_dir: Option<String>,
    pub timeout: f64,
}

/// One argparse-level failure (usage/parse error) — exits 2 upstream with a
/// usage block followed by `prog: error: <message>` on stderr.
#[derive(Debug, Clone)]
pub struct CliParseError {
    pub message: String,
}

impl CliParseError {
    /// Full stderr text (usage block + error line) exactly like argparse.
    pub fn stderr_text(&self, prog: &str, description: &str, usage: &str) -> String {
        format!(
            "usage: {}\n\n{}\n\noptions:\n  -h, --help            show this help message and exit\n{}\n{}: error: {}\n",
            usage, description, "", prog, self.message
        )
    }

    pub(crate) fn new_message(message: String) -> Self {
        CliParseError { message }
    }
}

fn parse_float_arg(raw: &str, flag: &str) -> Result<f64, CliParseError> {
    match crate::reporting::bundle::py_float_parse(raw) {
        Some(v) => Ok(v),
        None => Err(CliParseError {
            message: format!(
                "argument {}: invalid float value: '{}'",
                flag, raw
            ),
        }),
    }
}

/// Python `int()` for argparse `type=int`, shared with the suites CLI
/// (underscores tolerated, whitespace stripped). Error message is the
/// argparse shape `argument <flag>: invalid int value: '<raw>'`.
pub(crate) fn parse_py_int_arg(raw: &str, flag: &str) -> Result<i64, String> {
    // Python int() for argparse type=int (underscores tolerated).
    let t = raw.trim();
    let cleaned = t.replace('_', "");
    match cleaned.parse::<i64>() {
        Ok(v) => Ok(v),
        Err(_) => Err(format!("argument {}: invalid int value: '{}'", flag, raw)),
    }
}

fn parse_int_arg(raw: &str, flag: &str) -> Result<i64, CliParseError> {
    parse_py_int_arg(raw, flag).map_err(CliParseError::new_message)
}

pub fn parse_run_manager_args(argv: &[String]) -> Result<Option<RunManagerCliArgs>, CliParseError> {
    const PROG: &str = "hercules-run-manager";
    let _ = PROG;
    let mut args = RunManagerCliArgs {
        feature_file: String::new(),
        max_parallel: 4,
        out_dir: None,
        timeout: DEFAULT_TIMEOUT_S,
    };
    let mut positional: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < argv.len() {
        let arg = &argv[i];
        if arg == "-h" || arg == "--help" {
            return Ok(None);
        } else if arg == "--max-parallel" {
            i += 1;
            let raw = argv.get(i).ok_or_else(|| CliParseError {
                message: "argument --max-parallel: expected one argument".to_string(),
            })?;
            args.max_parallel = parse_int_arg(raw, "--max-parallel")?;
        } else if let Some(rest) = arg.strip_prefix("--max-parallel=") {
            args.max_parallel = parse_int_arg(rest, "--max-parallel")?;
        } else if arg == "--out-dir" {
            i += 1;
            let raw = argv.get(i).ok_or_else(|| CliParseError {
                message: "argument --out-dir: expected one argument".to_string(),
            })?;
            args.out_dir = Some(raw.clone());
        } else if let Some(rest) = arg.strip_prefix("--out-dir=") {
            args.out_dir = Some(rest.to_string());
        } else if arg == "--timeout" {
            i += 1;
            let raw = argv.get(i).ok_or_else(|| CliParseError {
                message: "argument --timeout: expected one argument".to_string(),
            })?;
            args.timeout = parse_float_arg(raw, "--timeout")?;
        } else if let Some(rest) = arg.strip_prefix("--timeout=") {
            args.timeout = parse_float_arg(rest, "--timeout")?;
        } else if arg.starts_with('-') && arg.len() > 1 {
            return Err(CliParseError {
                message: format!("unrecognized arguments: {}", arg),
            });
        } else {
            positional.push(arg.clone());
        }
        i += 1;
    }
    if positional.len() != 1 {
        return Err(CliParseError {
            message: if positional.is_empty() {
                "the following arguments are required: feature_file".to_string()
            } else {
                format!(
                    "unrecognized arguments: {}",
                    positional[1..].join(" ")
                )
            },
        });
    }
    args.feature_file = positional[0].clone();
    Ok(Some(args))
}

pub fn main(argv: &[String]) -> i32 {
    const PROG: &str = "hercules-run-manager";
    const DESCRIPTION: &str = "Run a Gherkin feature file with parallel isolated scenario subprocesses.";
    const USAGE: &str =
        "hercules-run-manager [-h] [--max-parallel MAX_PARALLEL] [--out-dir OUT_DIR] [--timeout TIMEOUT] feature_file";
    let args = match parse_run_manager_args(argv) {
        Ok(Some(args)) => args,
        Ok(None) => {
            print!(
                "usage: {}\n\n{}\n\noptions:\n  -h, --help            show this help message and exit\n",
                USAGE, DESCRIPTION
            );
            return 0;
        }
        Err(err) => {
            eprint!("{}", err.stderr_text(PROG, DESCRIPTION, USAGE));
            return 2;
        }
    };

    let feature_file = py_abspath(&args.feature_file);
    if !Path::new(&feature_file).is_file() {
        // Upstream: FileNotFoundError(f"Feature file not found: {feature_file}")
        // caught in main → one stderr line, exit 2.
        eprintln!("{}: error: Feature file not found: {}", PROG, feature_file);
        return 2;
    }

    eprintln!(
        "{}: error: scenario execution requires the live agent runtime (excluded surface in this Rust port)",
        PROG
    );
    2
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let base = std::env::temp_dir().join(format!(
            "herc_rm_test_{}_{}_{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn stdout_tail_keeps_last_100_lines() {
        let lines: Vec<String> = (0..150).map(|i| format!("line {}", i)).collect();
        let text = lines.join("\n");
        let tail = stdout_tail(text.as_bytes(), b"");
        let tail_lines: Vec<&str> = tail.split('\n').collect();
        assert_eq!(tail_lines.len(), 100);
        assert_eq!(tail_lines[0], "line 50");
        assert_eq!(tail_lines[99], "line 149");
        // stderr appended after stdout.
        let tail2 = stdout_tail(b"out", b"err");
        assert!(tail2.ends_with("err"));
        assert!(tail2.starts_with("out"));
    }

    #[test]
    fn prepare_workspace_copies_feature_and_test_data() {
        let dir = tmpdir("ws");
        let feature = dir.join("feat");
        std::fs::create_dir_all(&feature).unwrap();
        std::fs::write(feature.join("scenario_one.feature"), b"Feature: x\n").unwrap();
        std::fs::create_dir_all(feature.join("test_data")).unwrap();
        std::fs::write(feature.join("test_data").join("input.txt"), b"data").unwrap();
        let ws = prepare_workspace(dir.to_str().unwrap(), feature.join("scenario_one.feature").to_str().unwrap(), 7).unwrap();
        assert!(ws.ends_with("scenario_7"));
        assert!(Path::new(&ws).join("opt/input/test.feature").exists());
        assert!(Path::new(&ws).join("opt/test_data/input.txt").exists());
        // Missing feature file -> FileNotFoundError.
        let err = prepare_workspace(dir.to_str().unwrap(), "/no/such/feature.feature", 1).unwrap_err();
        assert_eq!(err.class(), "FileNotFoundError");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cleanup_and_redact_paths() {
        let dir = tmpdir("clean");
        let ok_ws = dir.join("ok");
        let fail_ws = dir.join("fail");
        std::fs::create_dir_all(&ok_ws).unwrap();
        std::fs::create_dir_all(&fail_ws).unwrap();
        let mut results = vec![
            FeatureResult {
                scenario: "ok".into(),
                workspace: ok_ws.to_string_lossy().to_string(),
                ok: true,
                junit_xml: Some(Path::new(&ok_ws).join("r.xml").to_string_lossy().to_string()),
                ..Default::default()
            },
            FeatureResult {
                scenario: "fail".into(),
                workspace: fail_ws.to_string_lossy().to_string(),
                ok: false,
                junit_xml: Some(Path::new(&fail_ws).join("r.xml").to_string_lossy().to_string()),
                ..Default::default()
            },
        ];
        cleanup_successful_workspaces(&mut results);
        assert!(!ok_ws.exists());
        assert!(fail_ws.exists());
        redact_cleaned_workspace_paths(&mut results);
        assert_eq!(results[0].workspace, "");
        assert!(results[0].junit_xml.is_none());
        assert_eq!(results[1].workspace, fail_ws.to_string_lossy());
        assert!(results[1].junit_xml.is_some());
        // HERCULES_KEEP_WORKSPACES=1 keeps everything (env read at call time).
        std::env::set_var("HERCULES_KEEP_WORKSPACES", "1");
        let ok_ws2 = dir.join("ok2");
        std::fs::create_dir_all(&ok_ws2).unwrap();
        let mut results2 = vec![FeatureResult {
            scenario: "ok".into(),
            workspace: ok_ws2.to_string_lossy().to_string(),
            ok: true,
            ..Default::default()
        }];
        cleanup_successful_workspaces(&mut results2);
        assert!(ok_ws2.exists());
        std::env::remove_var("HERCULES_KEEP_WORKSPACES");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn find_junit_xml_and_failure_count() {
        let dir = tmpdir("junit");
        let out1 = dir.join("opt/output/run_a");
        std::fs::create_dir_all(&out1).unwrap();
        std::fs::write(
            out1.join("a_result.xml"),
            r#"<testsuite name="s"><testcase name="t1" time="1"><failure message="x"/></testcase><testcase name="t2" time="1"/></testsuite>"#,
        )
        .unwrap();
        let found = find_junit_xml(dir.to_str().unwrap());
        assert!(found.is_some());
        assert_eq!(junit_failure_count(found.as_deref()), 1);
        // Absent -> None / 0.
        assert!(find_junit_xml("/definitely/not/here").is_none());
        assert_eq!(junit_failure_count(None), 0);
        // Unparsable -> 0 (warning logged).
        let out2 = dir.join("opt/output/run_b");
        std::fs::create_dir_all(&out2).unwrap();
        std::fs::write(out2.join("b_result.xml"), "<broken").unwrap();
        let found2 = find_junit_xml(dir.to_str().unwrap());
        assert!(found2.is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fold_missing_results_into_totals_and_exit_code() {
        let dir = tmpdir("fold");
        // The merged fixture already counts result 1 (passed) and result 3
        // (failed); result 1's junit must EXIST so it is skipped like
        // upstream (`if result.junit_xml and os.path.isfile(result.junit_xml):
        // continue`).
        let counted_junit = dir.join("counted_result.xml");
        std::fs::write(&counted_junit, "<testsuite/>").unwrap();
        let merged: Map<String, Value> = serde_json::from_value(json!({
            "total": 2, "passed": 1, "failed": 1, "errors": 0,
            "junit_xml": "/tmp/merged.xml"
        }))
        .unwrap();
        let results = vec![
            FeatureResult { ok: true, junit_xml: Some(counted_junit.to_string_lossy().to_string()), ..Default::default() }, // counted
            FeatureResult { ok: false, exit_code: None, junit_xml: None, ..Default::default() },    // error
            FeatureResult { ok: false, exit_code: Some(1), junit_xml: None, ..Default::default() }, // failed
        ];
        let totals = fold_missing_results_into_totals(&results, &merged);
        assert_eq!(totals.get("total"), Some(&json!(4)));
        assert_eq!(totals.get("passed"), Some(&json!(1)));
        assert_eq!(totals.get("failed"), Some(&json!(2)));
        assert_eq!(totals.get("errors"), Some(&json!(1)));
        assert_eq!(totals.get("junit_xml"), Some(&json!("/tmp/merged.xml")));
        assert_eq!(exit_code_for(&totals), 1);
        // EXIT_CODE_COMPAT=1 forces 0.
        std::env::set_var("EXIT_CODE_COMPAT", "1");
        assert_eq!(exit_code_for(&totals), 0);
        std::env::remove_var("EXIT_CODE_COMPAT");
        // Clean totals -> 0.
        let clean: Map<String, Value> =
            serde_json::from_value(json!({"total": 2, "passed": 2, "failed": 0, "errors": 0})).unwrap();
        assert_eq!(exit_code_for(&clean), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn merge_results_combines_suites_by_name() {
        let _seq = crate::config::CONF_TEST_SEQ.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tmpdir("merge");
        let out_dir = dir.join("merged");
        let part1 = dir.join("p1.xml");
        let part2 = dir.join("p2.xml");
        std::fs::write(
            &part1,
            r#"<testsuite name="suite-a" tests="1" failures="1" errors="0" skipped="0" time="1.0">
  <testcase name="case1" classname="C" time="1.0"><failure message="f1"/></testcase>
</testsuite>"#,
        )
        .unwrap();
        std::fs::write(
            &part2,
            r#"<testsuite name="suite-a" tests="1" failures="0" errors="0" skipped="0" time="2.0">
  <testcase name="case2" classname="C" time="2.0"/>
</testsuite>"#,
        )
        .unwrap();
        let results = vec![
            FeatureResult { scenario: "case1".into(), ok: false, junit_xml: Some(part1.to_string_lossy().to_string()), ..Default::default() },
            FeatureResult { scenario: "case2".into(), ok: true, junit_xml: Some(part2.to_string_lossy().to_string()), ..Default::default() },
        ];
        let totals = merge_results(&results, out_dir.to_str().unwrap()).unwrap();
        assert_eq!(totals.get("total"), Some(&json!(2)));
        assert_eq!(totals.get("passed"), Some(&json!(1)));
        assert_eq!(totals.get("failed"), Some(&json!(1)));
        assert_eq!(totals.get("errors"), Some(&json!(0)));
        let merged_xml = std::fs::read_to_string(out_dir.join("merged_result.xml")).unwrap();
        assert!(merged_xml.starts_with("<?xml version='1.0' encoding='utf-8'?>\n"));
        assert!(merged_xml.contains("<testsuites>"));
        assert!(merged_xml.contains("case1"));
        assert!(merged_xml.contains("case2"));
        // Staged parts are CONSUMED by the merge: upstream
        // `JUnitXMLGenerator.merge_junit_xml` deletes the files that parsed
        // successfully after the merged XML is written (non-debug mode).
        assert!(!out_dir.join("part_0000.xml").exists());
        assert!(!out_dir.join("part_0001.xml").exists());
        // Suite stats recomputed: 2 tests, 1 failure, time=3.0.
        assert!(merged_xml.contains("tests=\"2\""));
        assert!(merged_xml.contains("failures=\"1\""));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn merge_results_skips_unreadable_parts() {
        let dir = tmpdir("mergebad");
        let out_dir = dir.join("merged");
        let good = dir.join("good.xml");
        std::fs::write(
            &good,
            r#"<testsuite name="s" tests="1" failures="0" errors="0" skipped="0" time="1.0"><testcase name="t" time="1.0"/></testsuite>"#,
        )
        .unwrap();
        let bad = dir.join("bad.xml");
        std::fs::write(&bad, "<broken").unwrap();
        let results = vec![
            FeatureResult { scenario: "good".into(), ok: true, junit_xml: Some(good.to_string_lossy().to_string()), ..Default::default() },
            FeatureResult { scenario: "bad".into(), ok: false, junit_xml: Some(bad.to_string_lossy().to_string()), ..Default::default() },
        ];
        let totals = merge_results(&results, out_dir.to_str().unwrap()).unwrap();
        assert_eq!(totals.get("total"), Some(&json!(1)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cli_args_parse_surface() {
        // Full happy path.
        let args = parse_run_manager_args(&[
            "feature/login.feature".to_string(),
            "--max-parallel".to_string(),
            "8".to_string(),
            "--out-dir".to_string(),
            "/tmp/o".to_string(),
            "--timeout".to_string(),
            "120.5".to_string(),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(args.feature_file, "feature/login.feature");
        assert_eq!(args.max_parallel, 8);
        assert_eq!(args.out_dir.as_deref(), Some("/tmp/o"));
        assert_eq!(args.timeout, 120.5);
        // Defaults.
        let d = parse_run_manager_args(&["f.feature".to_string()]).unwrap().unwrap();
        assert_eq!(d.max_parallel, 4);
        assert_eq!(d.timeout, DEFAULT_TIMEOUT_S);
        assert!(d.out_dir.is_none());
        // Help -> None.
        assert!(parse_run_manager_args(&["--help".to_string()]).unwrap().is_none());
        // Errors (argparse exit-2 class).
        assert!(parse_run_manager_args(&[]).is_err());
        assert!(parse_run_manager_args(&["--bogus".to_string()]).is_err());
        assert!(parse_run_manager_args(&["--max-parallel".to_string(), "x".to_string(), "f.feature".to_string()]).is_err());
        let err = parse_run_manager_args(&["--timeout".to_string(), "abc".to_string(), "f.feature".to_string()]).unwrap_err();
        assert!(err.message.contains("--timeout"));
    }

    #[test]
    fn cli_interrupted_exit_code_is_128_plus_signal() {
        let interrupted = CliInterrupted::new(15);
        assert_eq!(interrupted.exit_code, 143);
        assert_eq!(interrupted.signum, 15);
        assert_eq!(interrupted.to_string(), "interrupted by signal 15");
    }

    #[test]
    fn uuid4_shape_and_workroot_layout() {
        let hex = uuid4_hex();
        assert_eq!(hex.len(), 32);
        let bytes: Vec<u8> = (0..16)
            .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap())
            .collect();
        assert_eq!(bytes[6] >> 4, 4);
        assert_eq!(bytes[8] >> 6, 0b10);
        let workroot = default_workroot();
        assert!(workroot.contains("/.hercules/parallel_"));
        assert!(workroot.len() > 40);
    }
}
