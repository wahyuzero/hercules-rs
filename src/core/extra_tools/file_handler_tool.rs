#![forbid(unsafe_code)]

use std::io::Write as _;
use std::sync::OnceLock;

use serde_json::{Map, Value};

use crate::config::{get_global_conf, py_dirname, py_join, py_split_ext, py_exists, py_str_value};
use crate::core::memory::yaml_rt::{yaml_safe_load_rt, RtNode, RtScalar};
use crate::core::tool_registry::register_tool;
use crate::utils::path_guard::realpath_best_effort;
use crate::utils::py_json;

/// Upstream `_O_NOFOLLOW` — refuse opening a symlinked final component.
#[cfg(unix)]
const O_NOFOLLOW: i32 = 0o400000;
#[cfg(not(unix))]
const O_NOFOLLOW: i32 = 0;

/// Boundary error template formatted with `{path}`, `{resolved}`, and comma-joined `{roots}`.
const BOUNDARY_ERROR_TEMPLATE: &str = "Access denied: '{path}' resolves to '{resolved}' which is outside the workspace root and test-data directory. Allowed roots: {roots}.";

fn ensure_registered() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        register_tool(
            &["browser_nav_agent", "api_nav_agent"],
            "Writes data to a file with the specified file_path. Supported file formats: JSON (.json), YAML (.yaml/.yml), TXT (.txt) and LOG (.log). The provided data must be a string. For JSON and YAML files the string should represent a dict or list (parsed via json.loads or yaml.safe_load). For TXT and LOG files the string is written directly. Returns a success or error message. file_path must be inside the workspace root or the test-data directory; absolute paths or traversals outside it are rejected.",
            "persist_findings",
        );
        register_tool(
            &["browser_nav_agent", "api_nav_agent"],
            "Reads data from a file at the given file_path. For JSON and YAML files, returns the parsed Python object; for TXT and LOG files, returns the raw text content. Returns an error message if the operation fails. file_path must be inside the workspace root or the test-data directory; absolute paths or traversals outside it are rejected.",
            "recall_findings",
        );
        register_tool(
            &["browser_nav_agent", "api_nav_agent"],
            "Appends data to an existing file at the specified file_path. The provided data must be a string. For JSON and YAML files, the string must represent a dict or list. If the file contains a list, the new data is appended (or extended if the new data is a list); if the file contains a dict, the new data (must be a dict) is merged. For TXT and LOG files, the new data is appended directly. Returns a success message or an error message if the operation fails. file_path must be inside the workspace root or the test-data directory; absolute paths or traversals outside it are rejected.",
            "augment_findings",
        );
    });
}


fn isabs(path: &str) -> bool {
    path.starts_with('/')
}

/// `os.path.normpath` (POSIX): `//` collapses (leading run kept), `.` and
/// empty components dropped, `..` pops, relative leading `..` stays.
fn normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let absolute = path.starts_with('/');
    let mut stack: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                if let Some(top) = stack.last() {
                    if *top != ".." {
                        stack.pop();
                        continue;
                    }
                }
                if !absolute {
                    stack.push("..");
                }
            }
            other => stack.push(other),
        }
    }
    let joined = stack.join("/");
    if absolute {
        format!("/{}", joined)
    } else if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

/// `os.path.abspath` (cwd join + normpath, no symlink resolution).
fn py_abspath(path: &str) -> String {
    if isabs(path) {
        normpath(path)
    } else {
        normpath(&format!("{}/{}", py_getcwd(), path))
    }
}

/// `os.path.lexists` — broken symlinks count.
fn py_lexists(path: &str) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn py_commonpath(a: &str, b: &str) -> Option<String> {
    let abs_a = a.starts_with('/');
    let abs_b = b.starts_with('/');
    if abs_a != abs_b {
        return None;
    }
    let comps_a: Vec<&str> = a.split('/').filter(|c| !c.is_empty()).collect();
    let comps_b: Vec<&str> = b.split('/').filter(|c| !c.is_empty()).collect();
    let mut common: Vec<&str> = Vec::new();
    for (x, y) in comps_a.iter().zip(comps_b.iter()) {
        if x != y {
            break;
        }
        common.push(x);
    }
    if abs_a {
        Some(format!("/{}", common.join("/")))
    } else if common.is_empty() {
        None
    } else {
        Some(common.join("/"))
    }
}

/// `os.path.relpath(path, start)` for absolute inputs: `../` per non-common
/// start component, then the remainder.
fn py_relpath(path: &str, start: &str) -> String {
    let comps = |p: &str| -> Vec<String> { p.split('/').filter(|c| !c.is_empty()).map(String::from).collect() };
    let a = comps(path);
    let b = comps(start);
    let mut i = 0usize;
    while i < a.len() && i < b.len() && a[i] == b[i] {
        i += 1;
    }
    let mut parts: Vec<String> = Vec::new();
    for _ in i..b.len() {
        parts.push("..".to_string());
    }
    for comp in &a[i..] {
        parts.push(comp.clone());
    }
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

fn py_getcwd() -> String {
    std::env::current_dir()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| ".".to_string())
}


/// Upstream `_workspace_root`: realpath of PROJECT_SOURCE_ROOT.
fn workspace_root() -> String {
    let conf = get_global_conf();
    let guard = conf.lock().unwrap_or_else(|p| p.into_inner());
    let root = guard
        .get_project_source_root()
        .unwrap_or_else(|_| ".".to_string());
    realpath_best_effort(&root)
}

/// Upstream `_allowed_roots`: workspace root plus the realpath of the
/// configured TEST_DATA_PATH (read-only: the configured value is str()'ed
/// and realpath'ed WITHOUT creating the directory; every read failure keeps
/// the workspace root alone).
fn allowed_roots() -> Vec<String> {
    let mut roots = vec![workspace_root()];
    let test_data: Option<String> = {
        let conf = get_global_conf();
        let guard = conf.lock().unwrap_or_else(|p| p.into_inner());
        guard.get_config().get("TEST_DATA_PATH").map(py_str_value)
    };
    if let Some(test_data) = test_data {
        if !test_data.is_empty() {
            let real = realpath_best_effort(&test_data);
            if real != roots[0] {
                roots.push(real);
            }
        }
    }
    roots
}

/// Upstream `_within`: `commonpath([resolved, root]) == root`; the
/// ValueError branch (mixed abs/rel) reads as `false`.
fn within(resolved: &str, root: &str) -> bool {
    match py_commonpath(resolved, root) {
        Some(cp) => cp == root,
        None => false,
    }
}

/// Upstream `_resolve_in_workspace` — returns `(candidate, resolved)`.
/// `Err` carries the verbatim boundary `ValueError` text (the wrapper adds
/// `Error writing file: ` / `Error reading file: ` / `Error appending file: `).
fn resolve_in_workspace(file_path: &str) -> Result<(String, String), String> {
    let roots = allowed_roots();
    let confined_of = |path: &str| roots.iter().any(|root| within(&realpath_best_effort(path), root));

    let candidates: Vec<String> = if isabs(file_path) {
        vec![file_path.to_string()]
    } else {
        let mut c = vec![py_abspath(file_path), py_join(&roots[0], file_path)];
        for root in roots.iter().skip(1) {
            let joined = py_join(root, file_path);
            if py_exists(&joined) {
                c.push(joined);
            }
        }
        c
    };

    let confined: Vec<(String, String)> = candidates
        .iter()
        .filter(|c| confined_of(c))
        .map(|c| (c.clone(), realpath_best_effort(c)))
        .collect();
    for (candidate, resolved) in &confined {
        if py_lexists(candidate) {
            return Ok((candidate.clone(), resolved.clone()));
        }
    }
    if let Some(first) = confined.first() {
        return Ok(first.clone());
    }
    let fallback = if candidates.len() > 1 { &candidates[1] } else { &candidates[0] };
    let resolved = realpath_best_effort(fallback);
    let roots_text = roots
        .iter()
        .map(|root| format!("'{}'", root))
        .collect::<Vec<_>>()
        .join(", ");
    Err(BOUNDARY_ERROR_TEMPLATE
        .replace("{path}", file_path)
        .replace("{resolved}", &resolved)
        .replace("{roots}", &roots_text))
}

/// Upstream `_display_path`: relative path under cwd when nested inside it,
/// otherwise the absolute path.
fn display_path(candidate: &str) -> String {
    let cwd = py_getcwd();
    let absolute = py_abspath(candidate);
    if within(&absolute, &cwd) {
        py_relpath(&absolute, &cwd)
    } else {
        absolute
    }
}

// ---------------------------------------------------------------------------
// FS plumbing: _safe_write / _ensure_parent_dir / errno classes
// ---------------------------------------------------------------------------

fn py_os_error_for(e: &std::io::Error, path: &str) -> String {
    let errno = e.raw_os_error().unwrap_or(0);
    let (class, text): (&str, String) = match errno {
        2 => ("FileNotFoundError", "No such file or directory".to_string()),
        1 => ("PermissionError", "Operation not permitted".to_string()),
        13 => ("PermissionError", "Permission denied".to_string()),
        17 => ("FileExistsError", "File exists".to_string()),
        20 => ("NotADirectoryError", "Not a directory".to_string()),
        21 => ("IsADirectoryError", "Is a directory".to_string()),
        _ => {
            let display = e.to_string();
            let text = match display.find(" (os error ") {
                Some(pos) => display[..pos].to_string(),
                None => display,
            };
            ("OSError", text)
        }
    };
    let _ = class;
    format!("[Errno {}] {}: '{}'", errno, text, path)
}

fn py_makedirs(path: &str) -> Result<(), String> {
    if path.contains('\0') {
        return Err("embedded null byte".to_string());
    }
    let (mut head, mut tail) = match path.rfind('/') {
        Some(pos) => (path[..pos].to_string(), path[pos + 1..].to_string()),
        None => (String::new(), path.to_string()),
    };
    if tail.is_empty() {
        match head.rfind('/') {
            Some(pos) => {
                tail = head[pos + 1..].to_string();
                head = head[..pos].to_string();
            }
            None => {
                tail = head.clone();
                head = String::new();
            }
        }
    }
    if !head.is_empty() && !tail.is_empty() && std::fs::metadata(&head).is_err() {
        let _ = py_makedirs(&head);
    }
    match std::fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(err) => {
            if std::fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false) {
                Ok(())
            } else {
                Err(py_os_error_for(&err, path))
            }
        }
    }
}

fn ensure_parent_dir(file_path: &str) -> Result<(), String> {
    let parent = py_dirname(file_path);
    if parent.is_empty() {
        return Ok(());
    }
    py_makedirs(&parent)
}

/// Upstream `_safe_write`: open with `O_WRONLY|O_CREAT` plus `O_TRUNC`
/// (mode "w") or `O_APPEND` (mode "a") plus `O_NOFOLLOW`, mode 0o644, then
/// hand the file to `writer`. A symlinked final component is refused with
/// ELOOP (`[Errno 40] Too many levels of symbolic links`) on POSIX instead
/// of being followed.
fn safe_write(file_path: &str, append: bool, writer: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>) -> Result<(), String> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).append(append).truncate(!append);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(O_NOFOLLOW);
    }
    let mut file = options.open(file_path).map_err(|e| py_os_error_for(&e, file_path))?;
    writer(&mut file).map_err(|e| py_os_error_for(&e, file_path))
}

// ---------------------------------------------------------------------------
// json.dump(parsed, f, indent=4) — ensure_ascii=True, insertion order
// ---------------------------------------------------------------------------

/// `json.dumps(value, indent=4)` (ensure_ascii=True, separators
/// `(",", ": ")`): 4-space indent, insertion order, `\uXXXX` escapes for
/// every non-ASCII character, NaN/Infinity tokens verbatim.
pub fn json_dump_indent(value: &Value) -> String {
    let mut out = String::new();
    json_write_indent(value, 0, &mut out);
    out
}

fn json_pad(level: usize, out: &mut String) {
    for _ in 0..4 * level {
        out.push(' ');
    }
}

fn json_write_indent(value: &Value, level: usize, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => out.push_str(&py_json::py_repr_number(n)),
        Value::String(s) => write_string_ascii(s, out),
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push_str("[\n");
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(",\n");
                }
                json_pad(level + 1, out);
                json_write_indent(item, level + 1, out);
            }
            out.push('\n');
            json_pad(level, out);
            out.push(']');
        }
        Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push_str("{\n");
            for (i, (k, val)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(",\n");
                }
                json_pad(level + 1, out);
                write_string_ascii(k, out);
                out.push_str(": ");
                json_write_indent(val, level + 1, out);
            }
            out.push('\n');
            json_pad(level, out);
            out.push('}');
        }
    }
}

/// `json.dumps(ensure_ascii=True)` string escaping: the named control
/// escapes, `\uXXXX` (lowercase hex) for every other non-ASCII / control
/// character, surrogate pairs beyond BMP. Lone-surrogate markers (py_json
/// storage) render as their `\udXXX` escape text, like CPython.
fn write_string_ascii(s: &str, out: &mut String) {
    out.push('"');
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == '\0' {
            if let Some(cp) = py_json::is_marker_at(&chars, i) {
                out.push_str(&format!("\\u{:04x}", cp));
                i += 6;
                continue;
            }
            out.push_str("\\u0000");
            i += 1;
            continue;
        }
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c if (0x20..=0x7e).contains(&(c as u32)) => out.push(c),
            c => {
                let cp = c as u32;
                if cp <= 0xFFFF {
                    out.push_str(&format!("\\u{:04x}", cp));
                } else {
                    let v = cp - 0x1_0000;
                    let hi = 0xD800 + (v >> 10);
                    let lo = 0xDC00 + (v & 0x3FF);
                    out.push_str(&format!("\\u{:04x}\\u{:04x}", hi, lo));
                }
            }
        }
        i += 1;
    }
    out.push('"');
}

// ---------------------------------------------------------------------------
// yaml.safe_dump(parsed, f) — block style, sort_keys=True, allow_unicode=False
// ---------------------------------------------------------------------------

/// RtNode → Value (recall rendering + JSON-view merges; timestamps carry
/// their dump text as a string).
fn value_from_rt(node: &RtNode) -> Value {
    match node {
        RtNode::Scalar(RtScalar::Null) => Value::Null,
        RtNode::Scalar(RtScalar::Bool(b)) => Value::Bool(*b),
        RtNode::Scalar(RtScalar::Int(i)) => {
            Value::Number(py_json::number_from_raw(i.to_string()))
        }
        RtNode::Scalar(RtScalar::Float(f)) => {
            Value::Number(py_json::number_from_f64_py(*f))
        }
        RtNode::Scalar(RtScalar::Str(s)) => Value::String(s.clone()),
        RtNode::Scalar(RtScalar::Ts(t)) => Value::String(t.clone()),
        RtNode::Seq(items) => Value::Array(items.iter().map(value_from_rt).collect()),
        RtNode::Map(entries) => {
            let mut map = Map::new();
            for (k, v) in entries {
                let key = match k {
                    RtScalar::Str(s) => s.clone(),
                    RtScalar::Null => "null".to_string(),
                    RtScalar::Bool(b) => if *b { "true" } else { "false" }.to_string(),
                    RtScalar::Int(i) => i.to_string(),
                    RtScalar::Float(f) => py_json::py_repr_f64(*f),
                    RtScalar::Ts(t) => t.clone(),
                };
                map.insert(key, value_from_rt(v));
            }
            Value::Object(map)
        }
    }
}

/// pyyaml `represent_scalar`: `(text, tag_kind)` per the safe representer.
fn represent_scalar(scalar: &RtScalar) -> (String, &'static str) {
    match scalar {
        RtScalar::Null => ("null".to_string(), "null"),
        RtScalar::Bool(b) => (if *b { "true" } else { "false" }.to_string(), "bool"),
        RtScalar::Int(i) => (i.to_string(), "int"),
        RtScalar::Float(f) => (represent_float(*f), "float"),
        RtScalar::Str(s) => (s.clone(), "str"),
        RtScalar::Ts(t) => (t.clone(), "timestamp"),
    }
}

/// pyyaml `represent_float`: `.nan`/`.inf`/`-.inf`, else `repr(data).lower()`
/// with the `.0` fix before a bare `e` mantissa.
fn represent_float(data: f64) -> String {
    if data.is_nan() {
        return ".nan".to_string();
    }
    if data == f64::INFINITY {
        return ".inf".to_string();
    }
    if data == f64::NEG_INFINITY {
        return "-.inf".to_string();
    }
    let mut value = py_json::py_repr_f64(data).to_lowercase();
    if !value.contains('.') && value.contains('e') {
        value = value.replacen('e', ".0e", 1);
    }
    value
}

/// pyyaml resolver: the tag a plain scalar resolves to (`str` default).
fn detected_tag(text: &str) -> &'static str {
    if matches!(text, "" | "~" | "null" | "Null" | "NULL") {
        return "null";
    }
    if matches!(
        text,
        "yes" | "Yes" | "YES" | "no" | "No" | "NO" | "true" | "True" | "TRUE" | "false"
            | "False" | "FALSE" | "on" | "On" | "ON" | "off" | "Off" | "OFF"
    ) {
        return "bool";
    }
    if is_float_text(text) {
        return "float";
    }
    if is_int_text(text) {
        return "int";
    }
    if text == "<<" {
        return "merge";
    }
    if is_timestamp_text(text) {
        return "timestamp";
    }
    if text == "=" {
        return "value";
    }
    if matches!(text, "!" | "&" | "*") {
        return "yaml";
    }
    "str"
}

fn is_int_text(v: &str) -> bool {
    let body = v.strip_prefix(['-', '+']).unwrap_or(v);
    !body.is_empty() && body.chars().all(|c| c.is_ascii_digit())
}

fn split_sign(v: &str) -> (bool, &str) {
    match v.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, v.strip_prefix('+').unwrap_or(v)),
    }
}

fn split_exponent(body: &str) -> Option<(&str, &str)> {
    if let Some(pos) = body.rfind(['e', 'E']) {
        let exp = &body[pos + 1..];
        let valid = matches!(exp.chars().next(), Some('+') | Some('-'))
            && exp.len() > 1
            && exp[1..].chars().all(|c| c.is_ascii_digit());
        if valid {
            return Some((&body[..pos], exp));
        }
        return None;
    }
    Some((body, ""))
}

fn split_at_last_dot(body: &str) -> Option<(&str, &str)> {
    body.rfind('.').map(|i| (&body[..i], &body[i + 1..]))
}

fn is_underscore_digits(part: &str) -> bool {
    part.chars().all(|c| c.is_ascii_digit() || c == '_')
}

fn is_sexagesimal_int_digits(body: &str) -> bool {
    let mut parts = body.split(':');
    let first = match parts.next() {
        Some(p) => p,
        None => return false,
    };
    if first.is_empty()
        || !first.chars().next().map(|c| c.is_ascii_digit() && c != '0').unwrap_or(false)
        || !first.chars().all(|c| c.is_ascii_digit() || c == '_')
    {
        return false;
    }
    let mut count = 0;
    for part in parts {
        count += 1;
        if part.is_empty() || part.len() > 2 || !part.chars().all(|c| c.is_ascii_digit()) {
            return false;
        }
        if part.len() == 2 && part.chars().next().map(|c| c > '5').unwrap_or(false) {
            return false;
        }
    }
    count > 0
}

fn is_float_text(v: &str) -> bool {
    let (_neg, body) = split_sign(v);
    // [-+]?\.(?:inf|Inf|INF)   and   \.(?:nan|NaN|NAN)
    if matches!(body, ".inf" | ".Inf" | ".INF" | ".nan" | ".NaN" | ".NAN") {
        return true;
    }
    // A trailing exponent must be a valid `[eE][-+][0-9]+` for ANY float
    // alternative to match (fullmatch, and 'e' can appear nowhere else).
    let (mantissa, _exponent) = match split_exponent(body) {
        Some(pair) => pair,
        None => return false,
    };
    // [-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*  (sexagesimal float)
    if let Some((base, frac)) = split_at_last_dot(mantissa) {
        if is_sexagesimal_int_digits(base) && is_underscore_digits(frac) {
            return true;
        }
    }
    // [-+]?(?:[0-9][0-9_]*)\.[0-9_]*(...)?
    if let Some((int_part, frac_part)) = split_at_last_dot(mantissa) {
        if !int_part.is_empty()
            && is_underscore_digits(int_part)
            && int_part.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false)
            && is_underscore_digits(frac_part)
        {
            return true;
        }
    }
    // \.[0-9][0-9_]*(...)?
    if mantissa.len() > 1 && mantissa.starts_with('.') {
        let frac = &mantissa[1..];
        if frac.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false) && is_underscore_digits(frac) {
            return true;
        }
    }
    false
}

/// pyyaml timestamp resolver regex alternatives (fullmatch); the dump text
/// comes from the loader's isoformat forms, so only those shapes matter.
fn is_timestamp_text(v: &str) -> bool {
    // yyyy-mm-dd [Tt ]hh:mm[:ss[.frac]][Z|[+-]hh(:mm)?]
    let bytes = v.as_bytes();
    if bytes.len() < 10 {
        return false;
    }
    let date_ok = bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(u8::is_ascii_digit);
    if !date_ok {
        return false;
    }
    if bytes.len() == 10 {
        return true;
    }
    match bytes[10] {
        b'T' | b't' | b' ' => {}
        _ => return false,
    }
    let rest = &v[11..];
    let (time, zone) = match rest.find(['Z', '+', '-']) {
        Some(pos) => (&rest[..pos], Some(&rest[pos..])),
        None => (rest, None),
    };
    let time_parts: Vec<&str> = time.split(':').collect();
    if time_parts.len() != 2 && time_parts.len() != 3 {
        return false;
    }
    if !time_parts[0].chars().all(|c| c.is_ascii_digit()) || time_parts[0].len() != 2 {
        return false;
    }
    if !time_parts[1].chars().all(|c| c.is_ascii_digit()) || time_parts[1].len() != 2 {
        return false;
    }
    if let Some(sec) = time_parts.get(2) {
        let sec_str: &str = sec;
        let (sec_digits, _frac) = match sec_str.find('.') {
            Some(pos) => (&sec_str[..pos], Some(&sec_str[pos + 1..])),
            None => (sec_str, None),
        };
        if sec_digits.len() != 2 || !sec_digits.chars().all(|c| c.is_ascii_digit()) {
            return false;
        }
    }
    if let Some(zone) = zone {
        if zone == "Z" {
            return true;
        }
        let zh = &zone[1..];
        let parts: Vec<&str> = zh.split(':').collect();
        if parts.len() > 2 || parts.iter().any(|p| p.is_empty()) {
            return false;
        }
        if !parts.iter().all(|p| p.chars().all(|c| c.is_ascii_digit())) {
            return false;
        }
    }
    true
}

/// pyyaml `tag_shorthand`: default-prefix shorthand (`!!`).
fn tag_shorthand(tag: &str) -> &'static str {
    match tag {
        "null" => "!!null",
        "bool" => "!!bool",
        "int" => "!!int",
        "float" => "!!float",
        "str" => "!!str",
        "timestamp" => "!!timestamp",
        _ => "!!str",
    }
}

fn is_line_break(c: char) -> bool {
    c == '\n' || c == '\u{85}' || c == '\u{2028}' || c == '\u{2029}'
}

/// pyyaml `ESCAPE_REPLACEMENTS` + the `\x`/`\u`/`\U` fallbacks.
fn escape_replacement(c: char) -> String {
    let cp = c as u32;
    let named: Option<&str> = match c {
        '\0' => Some("0"),
        '\u{07}' => Some("a"),
        '\u{08}' => Some("b"),
        '\t' => Some("t"),
        '\n' => Some("n"),
        '\u{0B}' => Some("v"),
        '\u{0C}' => Some("f"),
        '\r' => Some("r"),
        '\u{1B}' => Some("e"),
        '"' => Some("\""),
        '\\' => Some("\\"),
        '\u{85}' => Some("N"),
        '\u{A0}' => Some("_"),
        '\u{2028}' => Some("L"),
        '\u{2029}' => Some("P"),
        _ => None,
    };
    if let Some(body) = named {
        format!("\\{}", body)
    } else if cp <= 0xFF {
        format!("\\x{:02X}", cp)
    } else if cp <= 0xFFFF {
        format!("\\u{:04X}", cp)
    } else {
        format!("\\U{:08X}", cp)
    }
}

/// `ScalarAnalysis` flags the style chooser and writers consume.
struct ScalarAnalysis {
    empty: bool,
    multiline: bool,
    allow_block_plain: bool,
    allow_single_quoted: bool,
}

/// `analyze_scalar` (allow_unicode=False, block-context flags only — the
/// flow-plain flag is unused by this emitter).
fn analyze_scalar(scalar: &str) -> ScalarAnalysis {
    if scalar.is_empty() {
        return ScalarAnalysis {
            empty: true,
            multiline: false,
            allow_block_plain: true,
            allow_single_quoted: true,
        };
    }
    let chars: Vec<char> = scalar.chars().collect();
    let len = chars.len();
    let mut block_indicators = false;
    let mut line_breaks = false;
    let mut special_characters = false;
    let mut leading_space = false;
    let mut leading_break = false;
    let mut trailing_space = false;
    let mut trailing_break = false;
    let mut break_space = false;
    let mut space_break = false;

    if scalar.starts_with("---") || scalar.starts_with("...") {
        block_indicators = true;
    }
    let is_ws = |c: char| {
        matches!(c, '\0' | ' ' | '\t' | '\r' | '\n' | '\u{85}' | '\u{2028}' | '\u{2029}')
    };
    for index in 0..len {
        let ch = chars[index];
        let followed_by_whitespace = index + 1 >= len || is_ws(chars[index + 1]);
        if index == 0 {
            if matches!(
                ch,
                '#' | ',' | '[' | ']' | '{' | '}' | '&' | '*' | '!' | '|' | '>' | '\'' | '"'
                    | '%' | '@' | '`'
            ) {
                block_indicators = true;
            }
            if ch == '?' || ch == ':' {
                if followed_by_whitespace {
                    block_indicators = true;
                }
            }
            if ch == '-' && followed_by_whitespace {
                block_indicators = true;
            }
        } else if ch == ':' && followed_by_whitespace {
            block_indicators = true;
        } else if ch == '#' && is_ws(chars[index - 1]) {
            block_indicators = true;
        }
        if is_line_break(ch) {
            line_breaks = true;
        }
        if ch != '\n' && !('\u{20}'..='\u{7E}').contains(&ch) {
            special_characters = true;
        }
        if ch == ' ' {
            if index == 0 {
                leading_space = true;
            }
            if index == len - 1 {
                trailing_space = true;
            }
            if index > 0 && is_line_break(chars[index - 1]) {
                break_space = true;
            }
        } else if is_line_break(ch) {
            if index == 0 {
                leading_break = true;
            }
            if index == len - 1 {
                trailing_break = true;
            }
            if index > 0 && chars[index - 1] == ' ' {
                space_break = true;
            }
        }
    }

    let mut allow_block_plain = true;
    let mut allow_single_quoted = true;
    if leading_space || leading_break || trailing_space || trailing_break {
        allow_block_plain = false;
    }
    if break_space {
        allow_block_plain = false;
        allow_single_quoted = false;
    }
    if space_break || special_characters {
        allow_block_plain = false;
        allow_single_quoted = false;
    }
    if line_breaks {
        allow_block_plain = false;
    }
    if block_indicators {
        allow_block_plain = false;
    }
    ScalarAnalysis {
        empty: false,
        multiline: line_breaks,
        allow_block_plain,
        allow_single_quoted,
    }
}

/// `choose_scalar_style` for the block emitter (no canonical, represented
/// style None, flow_level 0 → the block-plain allowance decides).
fn choose_scalar_style(
    analysis: &ScalarAnalysis,
    implicit0: bool,
    simple_key_context: bool,
) -> ScalarStyle {
    if implicit0
        && !(simple_key_context && (analysis.empty || analysis.multiline))
        && analysis.allow_block_plain
    {
        return ScalarStyle::Plain;
    }
    if analysis.allow_single_quoted && !(simple_key_context && analysis.multiline) {
        return ScalarStyle::Single;
    }
    ScalarStyle::Double
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScalarStyle {
    Plain,
    Single,
    Double,
}

/// pyyaml `sorted(mapping.items())` under `sort_keys=True`: numeric keys
/// (bool/int/float) compare numerically, str keys codepoint-wise; any
/// incomparable mix (the Python TypeError) keeps insertion order.
fn sorted_mapping_entries(map: &[(RtScalar, RtNode)]) -> Vec<(RtScalar, RtNode)> {
    let mut pairs: Vec<(RtScalar, RtNode)> = map.to_vec();
    if pairs.is_empty() {
        return pairs;
    }
    let all_numeric = pairs.iter().all(|(k, _)| {
        matches!(k, RtScalar::Int(_) | RtScalar::Float(_) | RtScalar::Bool(_))
    });
    if all_numeric {
        let has_nan = pairs
            .iter()
            .any(|(k, _)| matches!(k, RtScalar::Float(f) if f.is_nan()));
        if !has_nan {
            pairs.sort_by(|a, b| {
                let (x, y) = (
                    a.0.py_num().unwrap_or(f64::NAN),
                    b.0.py_num().unwrap_or(f64::NAN),
                );
                x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal)
            });
        }
        return pairs;
    }
    let all_str = pairs.iter().all(|(k, _)| matches!(k, RtScalar::Str(_)));
    if all_str {
        pairs.sort_by(|a, b| match (&a.0, &b.0) {
            (RtScalar::Str(x), RtScalar::Str(y)) => x.cmp(y),
            _ => std::cmp::Ordering::Equal,
        });
    }
    pairs
}

/// Block-style emitter — safe-Rust port of the pyyaml 6.0.3 Emitter under
/// `safe_dump` defaults (`default_flow_style=False, sort_keys=True,
/// allow_unicode=False, indent=2, width=80`). Flow contexts stay reachable
/// only for empty collections (safe_dump emits `{}`/`[]` for them).
struct BlockEmitter {
    out: String,
    column: usize,
    whitespace: bool,
    indention: bool,
    indent: Option<usize>,
    indents: Vec<Option<usize>>,
    flow_level: usize,
    best_width: usize,
    best_indent: usize,
    root_plain: bool,
}

impl Default for BlockEmitter {
    fn default() -> Self {
        Self {
            out: String::new(),
            column: 0,
            whitespace: true,
            indention: true,
            indent: None,
            indents: Vec::new(),
            flow_level: 0,
            best_width: 80,
            best_indent: 2,
            root_plain: false,
        }
    }
}

impl BlockEmitter {
    fn write_indicator(&mut self, indicator: &str, need_whitespace: bool, whitespace: bool, indention: bool) {
        let data = if self.whitespace || !need_whitespace {
            indicator.to_string()
        } else {
            format!(" {}", indicator)
        };
        self.whitespace = whitespace;
        self.indention = self.indention && indention;
        self.column += data.chars().count();
        self.out.push_str(&data);
    }

    fn write_line_break(&mut self, data: Option<char>) {
        self.whitespace = true;
        self.indention = true;
        self.column = 0;
        self.out.push(data.unwrap_or('\n'));
    }

    fn write_indent(&mut self) {
        let indent = self.indent.unwrap_or(0);
        if !self.indention || self.column > indent || (self.column == indent && !self.whitespace) {
            self.write_line_break(None);
        }
        if self.column < indent {
            self.whitespace = true;
            for _ in 0..indent - self.column {
                self.out.push(' ');
            }
            self.column = indent;
        }
    }

    /// pyyaml `increase_indent(flow, indentless)`.
    fn increase_indent(&mut self, flow: bool, indentless: bool) {
        self.indents.push(self.indent);
        match self.indent {
            None => {
                self.indent = Some(if flow { self.best_indent } else { 0 });
            }
            Some(cur) => {
                if !indentless {
                    self.indent = Some(cur + self.best_indent);
                }
            }
        }
    }

    /// `expect_node` — flow vs block dispatch (safe_dump:
    /// `default_flow_style=False`, empty collections flow).
    fn expect_node(&mut self, node: &RtNode, root: bool, mapping_context: bool, simple_key: bool) {
        match node {
            RtNode::Scalar(scalar) => {
                self.increase_indent(true, false);
                self.process_scalar(scalar, root, simple_key);
                self.indent = self.indents.pop().flatten();
            }
            RtNode::Seq(items) => {
                if self.flow_level > 0 || items.is_empty() {
                    self.expect_flow_sequence(items);
                } else {
                    let indentless = mapping_context && !self.indention;
                    self.increase_indent(false, indentless);
                    for item in items {
                        self.write_indent();
                        self.write_indicator("-", true, false, true);
                        self.expect_node(item, false, false, false);
                    }
                    self.indent = self.indents.pop().flatten();
                }
            }
            RtNode::Map(_) => {
                if self.flow_level > 0 || matches!(node, RtNode::Map(m) if m.is_empty()) {
                    self.expect_flow_mapping(node);
                } else {
                    self.expect_block_mapping(node);
                }
            }
        }
    }

    fn expect_block_mapping(&mut self, node: &RtNode) {
        let entries = match node {
            RtNode::Map(map) => sorted_mapping_entries(map),
            _ => return,
        };
        self.increase_indent(false, false);
        for (key, val) in entries {
            self.write_indent();
            if self.check_simple_key(&key) {
                self.expect_node(&RtNode::Scalar(key.clone()), false, true, true);
                self.write_indicator(":", false, false, false);
                self.expect_node(&val, false, true, false);
            } else {
                self.write_indicator("?", true, false, true);
                self.expect_node(&RtNode::Scalar(key.clone()), false, true, false);
                self.write_indent();
                self.write_indicator(":", true, false, true);
                self.expect_node(&val, false, true, false);
            }
        }
        self.indent = self.indents.pop().flatten();
    }

    fn expect_flow_sequence(&mut self, items: &[RtNode]) {
        self.write_indicator("[", true, true, false);
        self.flow_level += 1;
        self.increase_indent(true, false);
        if items.is_empty() {
            self.indent = self.indents.pop().flatten();
            self.flow_level -= 1;
            self.write_indicator("]", false, false, false);
            return;
        }
        for (idx, item) in items.iter().enumerate() {
            if idx == 0 {
                if self.column > self.best_width {
                    self.write_indent();
                }
            } else {
                self.write_indicator(",", false, false, false);
                if self.column > self.best_width {
                    self.write_indent();
                }
            }
            self.expect_node(item, false, false, false);
        }
        self.indent = self.indents.pop().flatten();
        self.flow_level -= 1;
        self.write_indicator("]", false, false, false);
    }

    fn expect_flow_mapping(&mut self, node: &RtNode) {
        let map = match node {
            RtNode::Map(map) => map,
            _ => return,
        };
        self.write_indicator("{", true, true, false);
        self.flow_level += 1;
        self.increase_indent(true, false);
        let entries = sorted_mapping_entries(map);
        if entries.is_empty() {
            self.indent = self.indents.pop().flatten();
            self.flow_level -= 1;
            self.write_indicator("}", false, false, false);
            return;
        }
        for (idx, (key, val)) in entries.iter().enumerate() {
            if idx == 0 {
                if self.column > self.best_width {
                    self.write_indent();
                }
            } else {
                self.write_indicator(",", false, false, false);
                if self.column > self.best_width {
                    self.write_indent();
                }
            }
            if self.check_simple_key(key) {
                self.expect_node(&RtNode::Scalar(key.clone()), false, false, true);
                self.write_indicator(":", false, false, false);
            } else {
                self.write_indicator("?", true, false, false);
                self.expect_node(&RtNode::Scalar(key.clone()), false, false, false);
                if self.column > self.best_width {
                    self.write_indent();
                }
                self.write_indicator(":", true, false, false);
            }
            self.expect_node(val, false, false, false);
        }
        self.indent = self.indents.pop().flatten();
        self.flow_level -= 1;
        self.write_indicator("}", false, false, false);
    }

    /// `check_simple_key` for a scalar key (tags are implicit → no tag
    /// length contribution): short, non-empty, non-multiline.
    fn check_simple_key(&self, key: &RtScalar) -> bool {
        let (text, _tag) = represent_scalar(key);
        let analysis = analyze_scalar(&text);
        5 + text.chars().count() < 128 && !analysis.empty && !analysis.multiline
    }

    fn process_scalar(&mut self, scalar: &RtScalar, root: bool, simple_key_context: bool) {
        let (text, tag) = represent_scalar(scalar);
        let analysis = analyze_scalar(&text);
        let implicit0 = tag == detected_tag(&text);
        let implicit1 = tag == "str";
        let style = choose_scalar_style(&analysis, implicit0, simple_key_context);
        if !((style == ScalarStyle::Plain && implicit0) || implicit1) {
            self.write_indicator(tag_shorthand(tag), true, false, false);
        }
        let split = !simple_key_context;
        match style {
            ScalarStyle::Double => self.write_double_quoted(&text, split),
            ScalarStyle::Single => self.write_single_quoted(&text, split),
            ScalarStyle::Plain => {
                if root {
                    self.root_plain = true;
                }
                self.write_plain(&text, split);
            }
        }
    }

    /// `write_plain` — width fold at a single interior space.
    fn write_plain(&mut self, text: &str, split: bool) {
        if text.is_empty() {
            return;
        }
        if !self.whitespace {
            self.out.push(' ');
            self.column += 1;
        }
        self.whitespace = false;
        self.indention = false;
        let chars: Vec<char> = text.chars().collect();
        let len = chars.len();
        let mut spaces = false;
        let mut start = 0usize;
        let mut end = 0usize;
        while end <= len {
            let ch = if end < len { Some(chars[end]) } else { None };
            if spaces {
                if ch.map(|c| c != ' ').unwrap_or(true) {
                    if start + 1 == end && self.column > self.best_width && split {
                        self.write_indent();
                        self.whitespace = false;
                        self.indention = false;
                    } else {
                        let data: String = chars[start..end].iter().collect();
                        self.column += data.chars().count();
                        self.out.push_str(&data);
                    }
                    start = end;
                }
            } else if ch.map(|c| c == ' ').unwrap_or(true) {
                if start < end {
                    let data: String = chars[start..end].iter().collect();
                    self.column += data.chars().count();
                    self.out.push_str(&data);
                    start = end;
                }
            }
            spaces = ch == Some(' ');
            end += 1;
        }
    }

    /// `write_single_quoted` — folds at single interior spaces, keeps line
    /// breaks (with the upstream double-break quirk for a lone `\n`).
    fn write_single_quoted(&mut self, text: &str, split: bool) {
        self.write_indicator("'", true, false, false);
        let chars: Vec<char> = text.chars().collect();
        let len = chars.len();
        let mut spaces = false;
        let mut breaks = false;
        let mut start = 0usize;
        let mut end = 0usize;
        while end <= len {
            let ch = if end < len { Some(chars[end]) } else { None };
            if spaces {
                if ch.map(|c| c != ' ').unwrap_or(true) {
                    if start + 1 == end
                        && self.column > self.best_width
                        && split
                        && start != 0
                        && end != len
                    {
                        self.write_indent();
                    } else {
                        let data: String = chars[start..end].iter().collect();
                        self.column += data.chars().count();
                        self.out.push_str(&data);
                    }
                    start = end;
                }
            } else if breaks {
                if ch.map(|c| !is_line_break(c)).unwrap_or(true) {
                    if chars[start] == '\n' {
                        self.write_line_break(None);
                    }
                    for br in &chars[start..end] {
                        if *br == '\n' {
                            self.write_line_break(None);
                        } else {
                            self.write_line_break(Some(*br));
                        }
                    }
                    self.write_indent();
                    start = end;
                }
            } else if ch
                .map(|c| c == ' ' || is_line_break(c) || c == '\'')
                .unwrap_or(true)
            {
                if start < end {
                    let data: String = chars[start..end].iter().collect();
                    self.column += data.chars().count();
                    self.out.push_str(&data);
                    start = end;
                }
            }
            if ch == Some('\'') {
                self.out.push_str("''");
                self.column += 2;
                start = end + 1;
            }
            spaces = ch == Some(' ');
            breaks = ch.map(is_line_break).unwrap_or(false);
            end += 1;
        }
        self.write_indicator("'", false, false, false);
    }

    fn write_double_quoted(&mut self, text: &str, split: bool) {
        self.write_indicator("\"", true, false, false);
        let chars: Vec<char> = text.chars().collect();
        let len = chars.len();
        let mut start = 0usize;
        let mut end = 0usize;
        while end <= len {
            let ch = if end < len { Some(chars[end]) } else { None };
            let needs_escape = ch
                .map(|c| {
                    c == '"'
                        || c == '\\'
                        || is_line_break(c)
                        || c == '\u{FEFF}'
                        || !('\u{20}'..='\u{7E}').contains(&c)
                })
                .unwrap_or(true);
            if needs_escape {
                if start < end {
                    let data: String = chars[start..end].iter().collect();
                    self.column += data.chars().count();
                    self.out.push_str(&data);
                    start = end;
                }
                if let Some(c) = ch {
                    let data = escape_replacement(c);
                    self.column += data.chars().count();
                    self.out.push_str(&data);
                    start = end + 1;
                }
            }
            if 0 < end
                && end < len - 1
                && (ch == Some(' ') || start >= end)
                && (self.column as isize + (end as isize - start as isize)) > self.best_width as isize
                && split
            {
                let mut data: String = if start < end {
                    chars[start..end].iter().collect()
                } else {
                    String::new()
                };
                data.push('\\');
                if start < end {
                    start = end;
                }
                self.column += data.chars().count();
                self.out.push_str(&data);
                self.write_indent();
                self.whitespace = false;
                self.indention = false;
                if chars.get(start) == Some(&' ') {
                    self.out.push('\\');
                    self.column += 1;
                }
            }
            end += 1;
        }
        self.write_indicator("\"", false, false, false);
    }
}

/// `yaml.safe_dump(node, f)` — block style, sort_keys=True,
/// allow_unicode=False; the emitted stream ends with the document-indent
/// newline (and the explicit `...` terminator after a plain root scalar).
pub fn yaml_safe_dump_block(node: &RtNode) -> String {
    let mut em = BlockEmitter::default();
    em.expect_node(node, true, false, false);
    em.write_indent();
    if em.root_plain {
        em.write_indicator("...", true, false, false);
        em.write_indent();
    }
    em.out
}

// ---------------------------------------------------------------------------
// Merge matrix (augment_findings)
// ---------------------------------------------------------------------------

/// JSON merge: existing list + list extends / dict appends (unreachable for
/// scalars — the caller rejects them); dict + dict updates in place; the
/// remaining mixes carry the upstream ValueError texts.
fn merge_json(existing: Value, new: Value) -> Result<Value, String> {
    match existing {
        Value::Array(mut items) => match new {
            Value::Array(new_items) => {
                items.extend(new_items);
                Ok(Value::Array(items))
            }
            other => {
                items.push(other);
                Ok(Value::Array(items))
            }
        },
        Value::Object(mut map) => match new {
            Value::Object(new_map) => {
                for (k, v) in new_map {
                    map.insert(k, v);
                }
                Ok(Value::Object(map))
            }
            _ => Err("Existing JSON file is a dict; new data must also be a dict to merge.".to_string()),
        },
        _ => Err("Existing JSON file content must be a dictionary or a list to append.".to_string()),
    }
}

/// YAML merge over the round-trip nodes (same matrix; dict updates use
/// Python key equality — `RtScalar::py_eq`).
fn merge_yaml(existing: RtNode, new: RtNode) -> Result<RtNode, String> {
    match existing {
        RtNode::Seq(mut items) => match new {
            RtNode::Seq(new_items) => {
                items.extend(new_items);
                Ok(RtNode::Seq(items))
            }
            other => {
                items.push(other);
                Ok(RtNode::Seq(items))
            }
        },
        RtNode::Map(mut entries) => match new {
            RtNode::Map(new_entries) => {
                for (nk, nv) in new_entries {
                    let mut replaced = false;
                    for entry in entries.iter_mut() {
                        if entry.0.py_eq(&nk) {
                            entry.1 = nv.clone();
                            replaced = true;
                            break;
                        }
                    }
                    if !replaced {
                        entries.push((nk, nv));
                    }
                }
                Ok(RtNode::Map(entries))
            }
            _ => Err("Existing YAML file is a dict; new data must also be a dict to merge.".to_string()),
        },
        _ => Err("Existing YAML file content must be a dictionary or a list to append.".to_string()),
    }
}

// ---------------------------------------------------------------------------
// Tools
// ---------------------------------------------------------------------------

/// Upstream `persist_findings` — NEVER raises: every failure renders as the
/// wrapper string (`Error writing file: <str(e)>`).
pub fn persist_findings(file_path: &str, data: &str) -> String {
    ensure_registered();
    let ext = py_split_ext(file_path).1.to_lowercase();
    let res: Result<String, String> = (|| {
        let (candidate, _resolved) = resolve_in_workspace(file_path)?;
        match ext.as_str() {
            ".json" => {
                let parsed = match py_json::parse(data) {
                    Ok(v) => v,
                    Err(err) => {
                        return Err(format!(
                            "Provided data is not valid JSON: {}",
                            py_json::decode_error_text(&err, data)
                        ))
                    }
                };
                if !matches!(parsed, Value::Object(_) | Value::Array(_)) {
                    return Err("For JSON files, data must represent a dictionary or a list.".to_string());
                }
                ensure_parent_dir(&candidate)?;
                safe_write(&candidate, false, |f| f.write_all(json_dump_indent(&parsed).as_bytes()))?;
            }
            ".yaml" | ".yml" => {
                let parsed = match yaml_safe_load_rt(data) {
                    Ok(node) => node,
                    Err(err) => return Err(format!("Provided data is not valid YAML: {}", err)),
                };
                if !matches!(parsed, RtNode::Map(_) | RtNode::Seq(_)) {
                    return Err("For YAML files, data must represent a dictionary or a list.".to_string());
                }
                ensure_parent_dir(&candidate)?;
                safe_write(&candidate, false, |f| f.write_all(yaml_safe_dump_block(&parsed).as_bytes()))?;
            }
            ".txt" | ".log" => {
                ensure_parent_dir(&candidate)?;
                safe_write(&candidate, false, |f| f.write_all(data.as_bytes()))?;
            }
            _ => return Err(format!("Unsupported file extension: {}", ext)),
        }
        Ok(format!("Successfully wrote data to {}", display_path(&candidate)))
    })();
    match res {
        Ok(msg) => msg,
        Err(e) => format!("Error writing file: {}", e),
    }
}

/// Upstream `recall_findings` — NEVER raises: parsed JSON/YAML objects ride
/// through as [`Value`], TXT/LOG stay raw strings, failures render as
/// `Error reading file: <str(e)>`.
pub fn recall_findings(file_path: &str) -> Value {
    ensure_registered();
    let ext = py_split_ext(file_path).1.to_lowercase();
    let res: Result<Value, String> = (|| {
        let (_candidate, target) = resolve_in_workspace(file_path)?;
        let content = std::fs::read(target.as_str())
            .map_err(|e| py_os_error_for(&e, &target))?;
        let content = String::from_utf8(content)
            .map_err(|_| "UnicodeDecodeError: 'utf-8' codec can't decode byte in position: invalid continuation byte".to_string())?;
        match ext.as_str() {
            ".json" => py_json::parse(&content)
                .map_err(|err| py_json::decode_error_text(&err, &content)),
            ".yaml" | ".yml" => yaml_safe_load_rt(&content)
                .map(|node| value_from_rt(&node))
                .map_err(|err| format!("{}", err)),
            ".txt" | ".log" => Ok(Value::String(content)),
            _ => Err(format!("Unsupported file extension: {}", ext)),
        }
    })();
    match res {
        Ok(v) => v,
        Err(e) => Value::String(format!("Error reading file: {}", e)),
    }
}

/// Upstream `augment_findings` — NEVER raises: a missing target delegates to
/// [`persist_findings`] (so the success message is the WRITE one), existing
/// files go through the merge matrix, failures render as
/// `Error appending file: <str(e)>`.
pub fn augment_findings(file_path: &str, data: &str) -> String {
    ensure_registered();
    let ext = py_split_ext(file_path).1.to_lowercase();
    let res: Result<String, String> = (|| {
        let (candidate, target) = resolve_in_workspace(file_path)?;
        if !py_exists(&target) {
            // File does not exist; simply write the file (the delegate keeps
            // the ABSOLUTE candidate, per upstream).
            return Ok(persist_findings(&candidate, data));
        }
        match ext.as_str() {
            ".json" => {
                let existing_bytes = std::fs::read(target.as_str())
                    .map_err(|e| py_os_error_for(&e, &target))?;
                let existing_text = String::from_utf8(existing_bytes)
                    .map_err(|_| "UnicodeDecodeError: 'utf-8' codec can't decode byte in position: invalid continuation byte".to_string())?;
                let existing_data: Option<Value> = match py_json::parse(&existing_text) {
                    Ok(v) => Some(v),
                    // json.load(f): a JSONDecodeError makes existing None; any
                    // other read error propagates into the wrapper text.
                    Err(_) => None,
                };
                let new_data = match py_json::parse(data) {
                    Ok(v) => v,
                    Err(err) => {
                        return Err(format!(
                            "Provided data is not valid JSON: {}",
                            py_json::decode_error_text(&err, data)
                        ))
                    }
                };
                if !matches!(new_data, Value::Object(_) | Value::Array(_)) {
                    return Err("For JSON files, data must represent a dictionary or a list.".to_string());
                }
                let merged = match existing_data {
                    None => new_data,
                    Some(existing) => merge_json(existing, new_data)?,
                };
                safe_write(&candidate, false, |f| f.write_all(json_dump_indent(&merged).as_bytes()))?;
            }
            ".yaml" | ".yml" => {
                let existing_bytes = std::fs::read(target.as_str())
                    .map_err(|e| py_os_error_for(&e, &target))?;
                let existing_text = String::from_utf8(existing_bytes)
                    .map_err(|_| "UnicodeDecodeError: 'utf-8' codec can't decode byte in position: invalid continuation byte".to_string())?;
                let existing_data: Option<RtNode> = match yaml_safe_load_rt(&existing_text) {
                    Ok(node) => Some(node),
                    // yaml.safe_load(f): a YAMLError makes existing None.
                    Err(_) => None,
                };
                let new_data = match yaml_safe_load_rt(data) {
                    Ok(node) => node,
                    Err(err) => return Err(format!("Provided data is not valid YAML: {}", err)),
                };
                if !matches!(new_data, RtNode::Map(_) | RtNode::Seq(_)) {
                    return Err("For YAML files, data must represent a dictionary or a list.".to_string());
                }
                let merged = match existing_data {
                    None => new_data,
                    Some(existing) => merge_yaml(existing, new_data)?,
                };
                safe_write(&candidate, false, |f| f.write_all(yaml_safe_dump_block(&merged).as_bytes()))?;
            }
            ".txt" | ".log" => {
                safe_write(&candidate, true, |f| f.write_all(data.as_bytes()))?;
            }
            _ => return Err(format!("Unsupported file extension: {}", ext)),
        }
        Ok(format!("Successfully appended data to {}", display_path(&candidate)))
    })();
    match res {
        Ok(msg) => msg,
        Err(e) => format!("Error appending file: {}", e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    struct Fixture {
        ws: String,
        td: String,
        _lock: std::sync::MutexGuard<'static, ()>,
        /// CONF_TEST_SEQ serializes the conf mutation window against the
        /// config/run_manager tests AND the conf-READING tests (invariants
        /// poll test): the fixture repoints PROJECT_SOURCE_ROOT at a temp
        /// base that Drop removes, so a concurrent `global_proof_path()`
        /// read could otherwise land in a deleted directory (pre-existing
        /// flake, deterministic under `cargo test --lib -- core::invariants
        /// core::extra_tools::file_handler`).
        _conf_seq: std::sync::MutexGuard<'static, ()>,
    }

    fn fixture_lock() -> &'static std::sync::Mutex<()> {
        static CELL: OnceLock<std::sync::Mutex<()>> = OnceLock::new();
        CELL.get_or_init(|| std::sync::Mutex::new(()))
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            // Serialize fixture setup/teardown with config mutations to keep temp dirs valid.
            let conf_seq = crate::config::CONF_TEST_SEQ.lock().unwrap_or_else(|p| p.into_inner());
            let lock = fixture_lock().lock().unwrap_or_else(|p| p.into_inner());
            let base = format!(
                "{}/herc_fh_test_{}_{}",
                std::env::temp_dir().display(),
                std::process::id(),
                tag
            );
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(&base).expect("mkdir base");
            let ws = format!("{}/ws", base);
            let td = format!("{}/td", base);
            std::fs::create_dir_all(&ws).expect("mkdir ws");
            std::fs::create_dir_all(&td).expect("mkdir td");
            let mut keys = serde_json::Map::new();
            keys.insert("PROJECT_SOURCE_ROOT".to_string(), Value::String(ws.clone()));
            keys.insert("TEST_DATA_PATH".to_string(), Value::String(td.clone()));
            crate::config::set_global_conf_keys(&keys).expect("set conf");
            Fixture { ws, td, _lock: lock, _conf_seq: conf_seq }
        }

        fn seed(&self, rel: &str, content: &str) {
            let path = py_join(&self.ws, rel);
            let parent = py_dirname(&path);
            if !parent.is_empty() {
                py_makedirs(&parent).expect("seed parent");
            }
            std::fs::write(&path, content).expect("seed write");
        }

        fn read(&self, rel: &str) -> String {
            std::fs::read_to_string(py_join(&self.ws, rel)).expect("seed read")
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.ws);
            let _ = std::fs::remove_dir_all(&self.td);
        }
    }

    // ---- boundary resolution ------------------------------------------------

    #[test]
    fn allowed_roots_are_workspace_then_test_data() {
        let f = Fixture::new("roots");
        let roots = allowed_roots();
        assert_eq!(roots[0], f.ws);
        assert_eq!(roots[1], f.td);
    }

    #[test]
    fn resolve_confined_relative_path_prefers_cwd_abspath_when_lexists() {
        // A relative path under the cwd: the cwd abspath is candidate[0];
        // it is NOT confined (cwd is outside the fixture roots), so the
        // workspace candidate wins.
        let f = Fixture::new("resolve-rel");
        f.seed("sub/a.json", "{}");
        let (candidate, resolved) = resolve_in_workspace("sub/a.json").expect("resolve");
        assert_eq!(candidate, py_join(&f.ws, "sub/a.json"));
        assert_eq!(resolved, candidate);
    }

    #[test]
    fn resolve_falls_back_to_test_data_root_for_existing_files() {
        let f = Fixture::new("resolve-td");
        std::fs::write(py_join(&f.td, "t.json"), "[1,2]").expect("td seed");
        let (candidate, _resolved) = resolve_in_workspace("t.json").expect("resolve");
        assert_eq!(candidate, py_join(&f.td, "t.json"));
    }

    #[test]
    fn boundary_traversal_raises_value_error() {
        let f = Fixture::new("boundary-rel");
        let err = resolve_in_workspace("../etc/evil.json").unwrap_err();
        assert_eq!(
            err,
            format!(
                "Access denied: '../etc/evil.json' resolves to '{}' which is outside the workspace root and test-data directory. Allowed roots: '{}', '{}'.",
                py_join(&py_dirname(&f.ws), "etc/evil.json"),
                f.ws,
                f.td
            )
        );
        let err = resolve_in_workspace("/etc/evil.json").unwrap_err();
        assert!(err.starts_with("Access denied: '/etc/evil.json' resolves to '/etc/evil.json'"));
    }

    #[test]
    fn dangling_tail_symlinks_classify_like_cpython_realpath() {
        // FINAL symlink component resolves even when dangling — CPython's
        // os.path.realpath semantics — so a dangling in-workspace link reads
        // as ENOENT on the TARGET, and a link resolving outside the roots is
        // the boundary ValueError (not ENOENT on the candidate name).
        let f = Fixture::new("dangling");
        std::os::unix::fs::symlink(py_join(&f.ws, "missing.json"), py_join(&f.ws, "dang.json"))
            .expect("link");
        let (candidate, resolved) = resolve_in_workspace("dang.json").expect("confined");
        assert_eq!(candidate, py_join(&f.ws, "dang.json"));
        assert_eq!(resolved, py_join(&f.ws, "missing.json"));
        let out = recall_findings("dang.json");
        assert_eq!(
            out,
            format!(
                "Error reading file: [Errno 2] No such file or directory: '{}'",
                py_join(&f.ws, "missing.json")
            )
        );
        // Dangling link resolving OUTSIDE the roots → boundary ValueError
        // (previously misreported as ENOENT on the candidate).
        std::os::unix::fs::symlink("../../outside_missing.json", py_join(&f.ws, "out.json"))
            .expect("link");
        let err = resolve_in_workspace("out.json").unwrap_err();
        assert_eq!(
            err,
            format!(
                "Access denied: 'out.json' resolves to '{}' which is outside the workspace root and test-data directory. Allowed roots: '{}', '{}'.",
                py_join(&py_dirname(&py_dirname(&f.ws)), "outside_missing.json"),
                f.ws,
                f.td
            )
        );
        let out = persist_findings("out.json", "{}");
        assert_eq!(out, format!("Error writing file: {}", err));
        // Augment through a dangling out-link → the same boundary refusal.
        std::os::unix::fs::symlink("../../outside_a.json", py_join(&f.ws, "outa.json"))
            .expect("link");
        let err = resolve_in_workspace("outa.json").unwrap_err();
        assert!(err.starts_with("Access denied: 'outa.json' resolves to"));
        let out = augment_findings("outa.json", "{\"z\":9}");
        assert_eq!(out, format!("Error appending file: {}", err));
        // Control: a dangling-looking link whose target lands in the allowed
        // td root keeps the O_NOFOLLOW ELOOP write failure (the write
        // candidate stays the symlink itself).
        std::fs::write(py_join(&f.td, "t.json"), "TD").expect("td seed");
        std::os::unix::fs::symlink(py_join(&f.td, "t.json"), py_join(&f.ws, "in_td.json"))
            .expect("link");
        let out = persist_findings("in_td.json", "{}");
        assert_eq!(
            out,
            format!(
                "Error writing file: [Errno 40] Too many levels of symbolic links: '{}'",
                py_join(&f.ws, "in_td.json")
            )
        );
    }

    #[test]
    fn display_path_is_absolute_offline() {
        let f = Fixture::new("display");
        assert_eq!(display_path(&f.ws), f.ws);
    }

    // ---- persist -----------------------------------------------------------

    #[test]
    fn persist_writes_json_with_indent4_ensure_ascii() {
        let f = Fixture::new("persist-json");
        let out = persist_findings(&py_join(&f.ws, "fmt1.json"), r#"{"b":1,"a":[1,2],"nested":{"z":true,"n":null},"s":"h\u00e9llo"}"#);
        assert_eq!(out, format!("Successfully wrote data to {}", py_join(&f.ws, "fmt1.json")));
        assert_eq!(
            f.read("fmt1.json"),
            "{\n    \"b\": 1,\n    \"a\": [\n        1,\n        2\n    ],\n    \"nested\": {\n        \"z\": true,\n        \"n\": null\n    },\n    \"s\": \"h\\u00e9llo\"\n}"
        );
    }

    #[test]
    fn persist_bad_json_and_scalars_raise_expected_texts() {
        let f = Fixture::new("persist-bad");
        assert_eq!(
            persist_findings(&py_join(&f.ws, "sub/c.json"), "{bad"),
            "Error writing file: Provided data is not valid JSON: Expecting property name enclosed in double quotes: line 1 column 2 (char 1)"
        );
        assert_eq!(
            persist_findings(&py_join(&f.ws, "sub/d.json"), "42"),
            "Error writing file: For JSON files, data must represent a dictionary or a list."
        );
        assert_eq!(
            persist_findings(&py_join(&f.ws, "sub/e.exe"), "x"),
            "Error writing file: Unsupported file extension: .exe"
        );
        // Empty extension keeps the trailing space.
        assert_eq!(
            persist_findings(&py_join(&f.ws, "sub/noext"), "x"),
            "Error writing file: Unsupported file extension: "
        );
    }

    #[test]
    fn persist_rejects_symlinked_targets_with_eloop() {
        let f = Fixture::new("persist-eloop");
        let link = py_join(&f.ws, "sub/link.json");
        py_makedirs(&py_dirname(&link)).expect("parent");
        std::os::unix::fs::symlink(py_join(&f.ws, "real.json"), &link).expect("symlink");
        assert_eq!(
            persist_findings(&link, r#"{"x":1}"#),
            format!("Error writing file: [Errno 40] Too many levels of symbolic links: '{}'", link)
        );
    }

    #[test]
    fn persist_parent_file_collision_is_file_exists() {
        let f = Fixture::new("persist-enotdir");
        f.seed("sub", "iamfile");
        assert_eq!(
            persist_findings(&py_join(&f.ws, "sub/f.json"), r#"{"x":1}"#),
            format!("Error writing file: [Errno 17] File exists: '{}'", py_join(&f.ws, "sub"))
        );
    }

    #[test]
    fn persist_uppercase_extension_is_lowercased() {
        let f = Fixture::new("persist-upper");
        let out = persist_findings(&py_join(&f.ws, "sub/up.JSON"), r#"{"k":1}"#);
        assert_eq!(out, format!("Successfully wrote data to {}", py_join(&f.ws, "sub/up.JSON")));
    }

    // ---- recall -------------------------------------------------------------

    #[test]
    fn recall_returns_parsed_json_yaml_and_raw_text() {
        let f = Fixture::new("recall-ok");
        f.seed("sub/a.json", "{\"k\":1}");
        assert_eq!(py_json::dump(&recall_findings(&py_join(&f.ws, "sub/a.json"))), r#"{"k":1}"#);
        f.seed("sub/n.txt", "hello");
        assert_eq!(recall_findings(&py_join(&f.ws, "sub/n.txt")), Value::String("hello".to_string()));
        f.seed("sub/s.yaml", "n: 3");
        assert_eq!(py_json::dump(&recall_findings(&py_join(&f.ws, "sub/s.yaml"))), r#"{"n":3}"#);
    }

    #[test]
    fn recall_error_paths_carry_the_errno_class_text() {
        let f = Fixture::new("recall-err");
        assert_eq!(
            recall_findings(&py_join(&f.ws, "sub/missing.json")),
            Value::String(format!(
                "Error reading file: [Errno 2] No such file or directory: '{}'",
                py_join(&f.ws, "sub/missing.json")
            ))
        );
        std::fs::create_dir_all(py_join(&f.ws, "sub2")).expect("dir");
        assert_eq!(
            recall_findings(&py_join(&f.ws, "sub2")),
            Value::String(format!(
                "Error reading file: [Errno 21] Is a directory: '{}'",
                py_join(&f.ws, "sub2")
            ))
        );
        f.seed("sub/bad.json", "notjson");
        assert_eq!(
            recall_findings(&py_join(&f.ws, "sub/bad.json")),
            Value::String("Error reading file: Expecting value: line 1 column 1 (char 0)".to_string())
        );
        f.seed("sub/bad.exe", "x");
        assert_eq!(
            recall_findings(&py_join(&f.ws, "sub/bad.exe")),
            Value::String("Error reading file: Unsupported file extension: .exe".to_string())
        );
    }

    // ---- augment ------------------------------------------------------------

    #[test]
    fn augment_delegates_to_persist_when_missing() {
        let f = Fixture::new("aug-missing");
        let out = augment_findings(&py_join(&f.ws, "new.json"), r#"{"a":1}"#);
        assert_eq!(out, format!("Successfully wrote data to {}", py_join(&f.ws, "new.json")));
        assert_eq!(f.read("new.json"), "{\n    \"a\": 1\n}");
    }

    #[test]
    fn augment_merge_matrix_matches_upstream() {
        let f = Fixture::new("aug-matrix");
        // dict + dict → update.
        f.seed("d.json", "{\"k\":1}");
        assert_eq!(
            augment_findings(&py_join(&f.ws, "d.json"), r#"{"z":9}"#),
            format!("Successfully appended data to {}", py_join(&f.ws, "d.json"))
        );
        assert_eq!(f.read("d.json"), "{\n    \"k\": 1,\n    \"z\": 9\n}");
        // dict + list → ValueError.
        f.seed("d2.json", "{\"k\":1}");
        assert_eq!(
            augment_findings(&py_join(&f.ws, "d2.json"), "[2]"),
            "Error appending file: Existing JSON file is a dict; new data must also be a dict to merge."
        );
        // list + list → extend.
        f.seed("l.json", "[1]");
        augment_findings(&py_join(&f.ws, "l.json"), "[2,3]");
        assert_eq!(f.read("l.json"), "[\n    1,\n    2,\n    3\n]");
        // Scalars NEVER append — the non-dict/list check fires first
        f.seed("l2.json", "[1]");
        assert_eq!(
            augment_findings(&py_join(&f.ws, "l2.json"), "\"x\""),
            "Error appending file: For JSON files, data must represent a dictionary or a list."
        );
        // Corrupt existing → existing=None → replace.
        f.seed("badparse.json", "{oops");
        assert_eq!(
            augment_findings(&py_join(&f.ws, "badparse.json"), r#"{"a":1}"#),
            format!("Successfully appended data to {}", py_join(&f.ws, "badparse.json"))
        );
        assert_eq!(f.read("badparse.json"), "{\n    \"a\": 1\n}");
        // txt append is raw.
        f.seed("n.txt", "A");
        augment_findings(&py_join(&f.ws, "n.txt"), "B");
        assert_eq!(f.read("n.txt"), "AB");
        // .weird on a MISSING file delegates to persist → the WRITE error.
        assert_eq!(
            augment_findings(&py_join(&f.ws, "y.weird"), "x"),
            "Error writing file: Unsupported file extension: .weird"
        );
    }

    #[test]
    fn augment_yaml_merges_and_errors_match_upstream() {
        let f = Fixture::new("aug-yaml");
        f.seed("y.yaml", "a: 1\n");
        assert_eq!(
            augment_findings(&py_join(&f.ws, "y.yaml"), "{\"b\": 2}"),
            format!("Successfully appended data to {}", py_join(&f.ws, "y.yaml"))
        );
        f.seed("y2.yaml", "a: 1\n");
        assert_eq!(
            augment_findings(&py_join(&f.ws, "y2.yaml"), "[2]"),
            "Error appending file: Existing YAML file is a dict; new data must also be a dict to merge."
        );
    }

    // ---- yaml/json emitters --------------------------------------------------

    #[test]
    fn yaml_block_dump_checks_the_ref_output() {
        let doc = RtNode::Map(vec![
            (RtScalar::Str("b".into()), RtNode::Scalar(RtScalar::Int(1))),
            (RtScalar::Str("a".into()), RtNode::Seq(vec![
                RtNode::Scalar(RtScalar::Int(1)),
                RtNode::Scalar(RtScalar::Int(2)),
            ])),
            (RtScalar::Str("e".into()), RtNode::Map(vec![])),
            (RtScalar::Str("f".into()), RtNode::Seq(vec![])),
            (RtScalar::Str("s".into()), RtNode::Scalar(RtScalar::Str("h\u{e9}llo x".into()))),
            (RtScalar::Str("m".into()), RtNode::Scalar(RtScalar::Str("multi\nline".into()))),
            (RtScalar::Str("t".into()), RtNode::Scalar(RtScalar::Ts("2026-01-02".into()))),
        ]);
        assert_eq!(
            yaml_safe_dump_block(&doc),
            "a:\n- 1\n- 2\nb: 1\ne: {}\nf: []\nm: 'multi\n\n  line'\ns: \"h\\xE9llo x\"\nt: 2026-01-02\n"
        );
    }

    #[test]
    fn yaml_block_dump_quotes_tag_ambiguous_strings() {
        // '@at' single-quoted; ' leading' single-quoted; '#hash' single.
        let doc = RtNode::Map(vec![
            (RtScalar::Str("k2".into()), RtNode::Scalar(RtScalar::Str("true".into()))),
            (RtScalar::Str("k4".into()), RtNode::Scalar(RtScalar::Null)),
            (RtScalar::Str("k5".into()), RtNode::Scalar(RtScalar::Str("null".into()))),
            (RtScalar::Str("k6".into()), RtNode::Scalar(RtScalar::Str("43".into()))),
            (RtScalar::Str("k7".into()), RtNode::Scalar(RtScalar::Str("@at".into()))),
            (RtScalar::Str("k8".into()), RtNode::Scalar(RtScalar::Str(" leading".into()))),
            (RtScalar::Str("k9".into()), RtNode::Scalar(RtScalar::Str("x:y".into()))),
            (RtScalar::Str("k10".into()), RtNode::Scalar(RtScalar::Str("-dash".into()))),
            (RtScalar::Str("k11".into()), RtNode::Scalar(RtScalar::Str("#hash".into()))),
            (RtScalar::Str("k12".into()), RtNode::Scalar(RtScalar::Str("quote\"inside".into()))),
        ]);
        assert_eq!(
            yaml_safe_dump_block(&doc),
            "k10: -dash\nk11: '#hash'\nk12: quote\"inside\nk2: 'true'\nk4: null\nk5: 'null'\nk6: '43'\nk7: '@at'\nk8: ' leading'\nk9: x:y\n"
        );
    }

    #[test]
    fn yaml_block_dump_handles_nested_maps_and_seqs() {
        let doc = RtNode::Map(vec![
            (RtScalar::Str("a".into()), RtNode::Map(vec![
                (RtScalar::Str("c".into()), RtNode::Scalar(RtScalar::Int(2))),
                (RtScalar::Str("d".into()), RtNode::Seq(vec![RtNode::Scalar(RtScalar::Int(3))])),
            ])),
            (RtScalar::Str("b".into()), RtNode::Scalar(RtScalar::Str("top".into()))),
        ]);
        assert_eq!(
            yaml_safe_dump_block(&doc),
            "a:\n  c: 2\n  d:\n  - 3\nb: top\n"
        );
    }

    #[test]
    fn yaml_round_trip_load_and_dump_match() {
        // The loader is the shared yaml_rt safe_load; persist's dump must
        // re-read to the same value (recall re-parses what persist wrote).
        let doc = yaml_safe_load_rt("z: 1\na:\n  - 1\n  - c: 2\nb: hello\n").expect("load");
        let dumped = yaml_safe_dump_block(&doc);
        assert_eq!(dumped, "a:\n- 1\n- c: 2\nb: hello\nz: 1\n");
        let doc2 = yaml_safe_load_rt(&dumped).expect("reload");
        // The dump sorts keys, so equality holds on the re-dumped text.
        assert_eq!(yaml_safe_dump_block(&doc2), dumped);
    }

    #[test]
    fn json_indent_dump_matches_python_json_dump() {
        let v: Value = py_json::parse("  {\"k\":  \"spaced\"}  ").expect("parse");
        assert_eq!(json_dump_indent(&v), "{\n    \"k\": \"spaced\"\n}");
        let v: Value = py_json::parse(r#"[{"k":1},{"k2":"multi\nline"}]"#).expect("parse");
        assert_eq!(
            json_dump_indent(&v),
            "[\n    {\n        \"k\": 1\n    },\n    {\n        \"k2\": \"multi\\nline\"\n    }\n]"
        );
        // Non-ASCII escapes lowercase; astral chars become surrogate pairs.
        assert_eq!(json_dump_indent(&Value::String("\u{e9}".to_string())), "\"\\u00e9\"");
        assert_eq!(json_dump_indent(&Value::String("\u{1f600}".to_string())), "\"\\ud83d\\ude00\"");
        assert_eq!(json_dump_indent(&Value::Array(vec![])), "[]");
        assert_eq!(json_dump_indent(&Value::Object(serde_json::Map::new())), "{}");
    }

    // ---- os.path helpers -----------------------------------------------------

    #[test]
    fn normpath_and_abspath_match_posixpath() {
        assert_eq!(normpath("/a/b/../c"), "/a/c");
        assert_eq!(normpath("a/./b//"), "a/b");
        assert_eq!(normpath("../x"), "../x");
        assert_eq!(normpath(""), ".");
        assert_eq!(py_abspath("/already/abs"), "/already/abs");
    }

    #[test]
    fn commonpath_within_and_relpath_edges() {
        assert_eq!(py_commonpath("/a/b/c", "/a/b").as_deref(), Some("/a/b"));
        // Python commonpath(["/a/x", "/b/y"]) == "/" (the shared root).
        assert_eq!(py_commonpath("/a/x", "/b/y").as_deref(), Some("/"));
        // Python commonpath(["/a", "/ab"]) == "/" (component-wise, "a" != "ab").
        assert_eq!(py_commonpath("/a", "/ab").as_deref(), Some("/"));
        assert!(within("/a/b/c", "/a/b"));
        assert!(within("/a/b/../x", "/a/b"));
        assert_eq!(py_relpath("/a/b/c", "/a"), "b/c");
        assert_eq!(py_relpath("/a/b", "/x/y"), "../../a/b");
        assert_eq!(py_relpath("/a/b", "/a/b"), ".");
    }

    #[test]
    fn lexists_sees_broken_symlinks() {
        let base = format!("{}/herc_fh_lexists_{}", std::env::temp_dir().display(), std::process::id());
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("mkdir");
        let link = format!("{}/broken", base);
        std::os::unix::fs::symlink(format!("{}/missing-target", base), &link).expect("symlink");
        assert!(py_lexists(&link));
        assert!(!Path::new(&link).exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn py_os_error_for_maps_the_cpython_table() {
        assert_eq!(
            py_os_error_for(&std::io::Error::from_raw_os_error(2), "/x"),
            "[Errno 2] No such file or directory: '/x'"
        );
        assert_eq!(
            py_os_error_for(&std::io::Error::from_raw_os_error(21), "/x"),
            "[Errno 21] Is a directory: '/x'"
        );
        // ELOOP is NOT in the subclass table → plain OSError with libc text.
        assert_eq!(
            py_os_error_for(&std::io::Error::from_raw_os_error(40), "/x"),
            "[Errno 40] Too many levels of symbolic links: '/x'"
        );
    }

    #[test]
    fn py_makedirs_head_recursion_matches_os_makedirs() {
        let base = format!("{}/herc_fh_makedirs_{}", std::env::temp_dir().display(), std::process::id());
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("mkdir");
        py_makedirs(&format!("{}/a/b", base)).expect("nested");
        assert!(Path::new(&format!("{}/a/b", base)).is_dir());
        py_makedirs(&format!("{}/a/b", base)).expect("exist_ok");
        std::fs::write(format!("{}/f", base), "x").expect("write");
        let err = py_makedirs(&format!("{}/f", base)).unwrap_err();
        assert_eq!(err, format!("[Errno 17] File exists: '{}/f'", base));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn registration_is_idempotent_metadata() {
        let before = crate::core::tool_registry::tools_for_agent("browser_nav_agent");
        ensure_registered();
        ensure_registered();
        let after = crate::core::tool_registry::tools_for_agent("browser_nav_agent");
        assert_eq!(before.len(), after.len());
        let names: Vec<String> = after.iter().map(|(n, _)| n.clone()).collect();
        for expected in ["persist_findings", "recall_findings", "augment_findings"] {
            assert!(names.iter().any(|n| n == expected), "missing {}", expected);
        }
    }
}
