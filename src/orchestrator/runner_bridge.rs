#![forbid(unsafe_code)]

use crate::intelligence::pycompat::{py_repr_str, py_truthy, py_type_name};
use crate::intelligence::test_plan::TestPlan;
use serde_json::{Map, Value};

#[derive(Debug, Clone)]
pub struct RunnerBridgeError {
    class: String,
    message: String,
}

impl RunnerBridgeError {
    fn new(class: &str, message: impl Into<String>) -> Self {
        Self { class: class.to_string(), message: message.into() }
    }

    pub fn class(&self) -> &str {
        &self.class
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    fn attribute(message: impl Into<String>) -> Self {
        Self::new("AttributeError", message)
    }

    fn type_error(message: impl Into<String>) -> Self {
        Self::new("TypeError", message)
    }

    fn value_error(message: impl Into<String>) -> Self {
        Self::new("ValueError", message)
    }
}

pub fn py_abspath(path: &str) -> String {
    let joined = if path.starts_with('/') {
        path.to_string()
    } else {
        let cwd = std::env::current_dir()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        if path.is_empty() {
            cwd
        } else if cwd.ends_with('/') {
            format!("{cwd}{path}")
        } else {
            format!("{cwd}/{path}")
        }
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    // posixpath.normpath keeps exactly two leading slashes ("/x" -> "/x").
    let prefix = if joined.starts_with("//") && !joined.starts_with("///") { "//" } else { "/" };
    format!("{}{}", prefix, parts.join("/"))
}

fn os_error_for(err: &std::io::Error, path: &str) -> RunnerBridgeError {
    let class = match err.raw_os_error() {
        Some(2) => "FileNotFoundError",
        Some(20) => "NotADirectoryError",
        Some(17) => "FileExistsError",
        Some(13) => "PermissionError",
        Some(30) => "ReadOnlyFilesystemError",
        _ => "OSError",
    };
    RunnerBridgeError::new(
        class,
        format!("[Errno {}] {}: '{}'", err.raw_os_error().unwrap_or(0), os_strerror(err.raw_os_error().unwrap_or(0)), path),
    )
}

fn os_strerror(errno: i32) -> &'static str {
    match errno {
        2 => "No such file or directory",
        13 => "Permission denied",
        17 => "File exists",
        20 => "Not a directory",
        21 => "Is a directory",
        30 => "Read-only file system",
        _ => "os error",
    }
}

/// Port of `write_plan_scenarios_feature` (runner_bridge.py L135-153):
/// compile a test plan (optionally restricted to `test_ids`) into a Gherkin
/// feature file and return the absolute path of the written file.
///
/// `test_ids` represents an optional `list[str]`: truthy values filter cases,
/// while `null`/`[]`/`""` skip filtering.
pub fn write_plan_scenarios_feature(
    plan: &TestPlan,
    test_ids: &Value,
    out_path: &str,
) -> Result<String, RunnerBridgeError> {
    let mut filtered = plan.clone();
    if py_truthy(test_ids) {
        filtered = crate::intelligence::coverage::filter_plan_by_test_ids(&filtered, test_ids);
    }
    let gherkin = crate::intelligence::test_plan::compile_plan_to_gherkin(&filtered, None);
    let abs_path = py_abspath(out_path);
    let parent = match abs_path.rfind('/') {
        // os.path.dirname: "/" -> "/", "/tmp/x.feature" -> "/tmp".
        Some(0) => "/".to_string(),
        Some(idx) => abs_path[..idx].to_string(),
        None => String::new(),
    };
    if !parent.is_empty() {
        std::fs::create_dir_all(&parent).map_err(|e| os_error_for(&e, &parent))?;
    }
    std::fs::write(&abs_path, gherkin.as_bytes()).map_err(|e| os_error_for(&e, &abs_path))?;
    Ok(abs_path)
}

/// Totals keys in the result insertion order (runner_bridge.py L156/L177).
const TOTAL_KEYS: [&str; 4] = ["total", "passed", "failed", "errors"];

/// Perform signed decimal addition on arbitrary-precision integer strings.
fn big_add_str(a: &str, b: &str) -> String {
    let (neg_a, mag_a) = split_signed(a);
    let (neg_b, mag_b) = split_signed(b);
    let (out_neg, mag) = if neg_a == neg_b {
        (neg_a, add_mag(&mag_a, &mag_b))
    } else {
        match cmp_mag(&mag_a, &mag_b) {
            std::cmp::Ordering::Equal => (false, "0".to_string()),
            std::cmp::Ordering::Greater => (neg_a, sub_mag(&mag_a, &mag_b)),
            std::cmp::Ordering::Less => (neg_b, sub_mag(&mag_b, &mag_a)),
        }
    };
    let mag = mag.trim_start_matches('0');
    let mag = if mag.is_empty() { "0" } else { mag };
    if out_neg && mag != "0" {
        format!("-{mag}")
    } else {
        mag.to_string()
    }
}

fn split_signed(s: &str) -> (bool, &str) {
    match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    }
}

fn add_mag(a: &str, b: &str) -> String {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut out = Vec::with_capacity(a.len().max(b.len()) + 1);
    let mut carry = 0u32;
    for i in 0..a.len().max(b.len()) {
        let da = a.len().checked_sub(i + 1).map(|p| (a[p] - b'0') as u32).unwrap_or(0);
        let db = b.len().checked_sub(i + 1).map(|p| (b[p] - b'0') as u32).unwrap_or(0);
        let v = da + db + carry;
        out.push((v % 10) as u8 + b'0');
        carry = v / 10;
    }
    if carry > 0 {
        out.push(carry as u8 + b'0');
    }
    out.reverse();
    String::from_utf8(out).expect("decimal digits")
}

fn sub_mag(a: &str, b: &str) -> String {
    // requires cmp_mag(a, b) >= Equal
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut out = Vec::with_capacity(a.len());
    let mut borrow = 0i32;
    for i in 0..a.len() {
        let da = (a[a.len() - 1 - i] - b'0') as i32;
        let db = b.len().checked_sub(i + 1).map(|p| (b[p] - b'0') as i32).unwrap_or(0);
        let v = da - db - borrow;
        if v < 0 {
            out.push((v + 10) as u8 + b'0');
            borrow = 1;
        } else {
            out.push(v as u8 + b'0');
            borrow = 0;
        }
    }
    while out.len() > 1 && *out.last().expect("non-empty") == b'0' {
        out.pop();
    }
    out.reverse();
    String::from_utf8(out).expect("decimal digits")
}

fn cmp_mag(a: &str, b: &str) -> std::cmp::Ordering {
    let (a, b) = (a.trim_start_matches('0'), b.trim_start_matches('0'));
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

/// Port of `describe_run` (runner_bridge.py L155-178): aggregate run
/// summaries into totals plus junit/report/bundle paths.
///
/// The input is the JSON spelling of the upstream `list[dict]` argument —
/// `summaries or []` iteration semantics (dict iterates its keys, a string
/// its characters, a scalar raises TypeError) and every coercion inside the
/// loop are reproduced so error-shape inputs raise the upstream exception
/// class and message.
pub fn describe_run(summaries: &Value) -> Result<Value, RunnerBridgeError> {
    let mut totals: [String; 4] = ["0".to_string(), "0".to_string(), "0".to_string(), "0".to_string()];
    let mut junit_xml: Option<Value> = None;
    let mut report_md: Option<Value> = None;
    let mut bundles: Vec<Value> = Vec::new();
    let mut feature_files: Vec<Value> = Vec::new();

    for summary in summarize_iter(summaries)? {
        // `summary.get(key, 0)` — the loop body needs a mapping; any other
        // element type raises the upstream AttributeError (dict iteration
        // yields string keys, so a dict summary hits the same error).
        if !summary.is_object() {
            return Err(RunnerBridgeError::attribute(format!(
                "'{}' object has no attribute 'get'",
                py_type_name(&summary)
            )));
        }
        for (index, key) in TOTAL_KEYS.iter().enumerate() {
            let raw = summary.get(key).cloned().unwrap_or(Value::Null);
            let value = if py_truthy(&raw) { raw } else { Value::Null };
            let coerced = py_int(&value)?;
            totals[index] = big_add_str(&totals[index], &coerced.to_decimal_string());
        }
        let junit = summary.get("junit_xml").cloned().unwrap_or(Value::Null);
        if py_truthy(&junit) {
            junit_xml = Some(junit);
        }
        let report = summary.get("report_md").cloned().unwrap_or(Value::Null);
        if py_truthy(&report) {
            report_md = Some(report);
        }
        let bundle_list = summary.get("bundles").cloned().unwrap_or(Value::Null);
        let iterable = if py_truthy(&bundle_list) { bundle_list } else { Value::Array(Vec::new()) };
        match iterable {
            Value::Array(items) => bundles.extend(items),
            Value::String(s) => {
                for ch in s.chars() {
                    bundles.push(Value::String(ch.to_string()));
                }
            }
            // `list.extend(dict)` iterates the dict's keys (insertion order).
            Value::Object(map) => bundles.extend(map.keys().map(|k| Value::String(k.clone()))),
            other => {
                return Err(RunnerBridgeError::type_error(format!(
                    "'{}' object is not iterable",
                    py_type_name(&other)
                )))
            }
        }
        let feature_file = summary.get("feature_file").cloned().unwrap_or(Value::Null);
        if py_truthy(&feature_file) {
            feature_files.push(feature_file);
        }
    }

    Ok(describe_result(totals, junit_xml, report_md, bundles, feature_files))
}

/// The result assembly, with the insertion order
/// (total/passed/failed/errors/junit_xml/report_md/bundles/feature_files)
/// verbatim next to the upstream return dict (runner_bridge.py L177-185).
fn describe_result(
    totals: [String; 4],
    junit_xml: Option<Value>,
    report_md: Option<Value>,
    bundles: Vec<Value>,
    feature_files: Vec<Value>,
) -> Value {
    let mut out = Map::new();
    for (index, key) in TOTAL_KEYS.iter().enumerate() {
        out.insert(
            key.to_string(),
            Value::Number(crate::utils::py_json::number_from_raw(totals[index].clone())),
        );
    }
    out.insert("junit_xml".to_string(), junit_xml.unwrap_or(Value::Null));
    out.insert("report_md".to_string(), report_md.unwrap_or(Value::Null));
    out.insert("bundles".to_string(), Value::Array(bundles));
    out.insert("feature_files".to_string(), Value::Array(feature_files));
    Value::Object(out)
}

/// `for summary in summaries or []` — iterable-or-empty semantics of the
/// upstream loop head.
fn summarize_iter(summaries: &Value) -> Result<Vec<Value>, RunnerBridgeError> {
    match summaries {
        Value::Null => Ok(Vec::new()),
        Value::Array(items) => Ok(items.clone()),
        Value::String(s) => Ok(s.chars().map(|c| Value::String(c.to_string())).collect()),
        Value::Object(map) => Ok(map.keys().map(|k| Value::String(k.clone())).collect()),
        other => Err(RunnerBridgeError::type_error(format!(
            "'{}' object is not iterable",
            py_type_name(other)
        ))),
    }
}

/// Extract an integer counter using `int(summary.get(key, 0) or 0)` semantics.
fn py_int(value: &Value) -> Result<crate::utils::py_json::big::Big, RunnerBridgeError> {
    use crate::utils::py_json::{big, number_f64_py, number_kind, number_raw, NumKind};
    match value {
        Value::Null => Ok(big::Big::zero()),
        Value::Bool(b) => Ok(if *b { big::Big::from_i64(1) } else { big::Big::zero() }),
        Value::Number(n) => match number_kind(n) {
            NumKind::Int => big::Big::parse_signed_digits(number_raw(n)).ok_or_else(|| {
                RunnerBridgeError::value_error(format!(
                    "invalid literal for int() with base 10: {}",
                    py_repr_str(number_raw(n))
                ))
            }),
            _ => {
                let f = number_f64_py(n).expect("float/special token parses to f64");
                if f.is_nan() {
                    return Err(RunnerBridgeError::value_error(
                        "cannot convert float NaN to integer",
                    ));
                }
                if f.is_infinite() {
                    return Err(RunnerBridgeError::new(
                        "OverflowError",
                        "cannot convert float infinity to integer",
                    ));
                }
                Ok(big::Big::from_f64_trunc(f).expect("finite float truncates"))
            }
        },
        Value::String(s) => crate::orchestrator::scheduler::python_int_from_str_checked(s)
            .map_err(|e| RunnerBridgeError::new(e.class(), e.message())),
        other => Err(RunnerBridgeError::type_error(format!(
            "int() argument must be a string, a bytes-like object or a real number, not '{}'",
            py_type_name(other)
        ))),
    }
}
