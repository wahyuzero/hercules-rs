#![forbid(unsafe_code)]

use std::fmt;

use serde_json::{Map, Value};

use crate::core::memory::yaml_rt::{yaml_safe_load_rt, RtNode, RtScalar};
use crate::intelligence::pycompat::{
    py_char_len, py_float_repr, py_slice_chars, py_str, py_trim, py_trim_end, py_truthy,
    py_type_name,
};
use crate::utils::gherkin_helper::split_feature_file;
use crate::utils::py_json;
use crate::utils::test_builder::GherkinLlm;

pub const HTTP_METHODS: [&str; 8] = ["get", "put", "post", "delete", "options", "head", "patch", "trace"];
pub const MAX_ENDPOINTS: usize = 100;
pub const MAX_REF_DEPTH: usize = 20;
pub const MAX_SCHEMA_CHARS: usize = 2000;
pub const SCHEMA_TRUNCATION_MARKER: &str = " ...[truncated]";

/// Error carrying the upstream exception class (`ValueError`,
/// `FileNotFoundError`, `UnicodeDecodeError`, `TypeError`, `AttributeError`).
#[derive(Debug, Clone)]
pub struct OpenApiError {
    class: String,
    message: String,
}

impl OpenApiError {
    pub fn new(class: impl Into<String>, message: impl Into<String>) -> Self {
        OpenApiError { class: class.into(), message: message.into() }
    }

    pub fn class(&self) -> &str {
        &self.class
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for OpenApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

fn io_error(e: &std::io::Error, path: &str) -> OpenApiError {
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
    OpenApiError::new(class, format!("[Errno {}] {}: '{}'", errno, text, path))
}

/// `os.makedirs(path, exist_ok=True)` for the output subfolder: an existing
/// directory passes, an existing file raises `FileExistsError` (CPython's
/// exist_ok re-stats and only tolerates directories).
fn makedirs_exist_ok(path: &str) -> Result<(), OpenApiError> {
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.is_dir() {
            return Ok(());
        }
        return Err(OpenApiError::new("FileExistsError", format!("[Errno 17] File exists: '{}'", path)));
    }
    std::fs::create_dir_all(path).map_err(|e| io_error(&e, path))
}

/// Read a file like upstream `open(path, "r", encoding="utf-8-sig")`: one
/// leading UTF-8 BOM is stripped, the rest must be valid UTF-8. Decode
/// failures surface `UnicodeDecodeError` (NOT caught by upstream's parse
/// except-clause — the read happens before the `try`).
fn read_utf8_sig(path: &str) -> Result<String, OpenApiError> {
    let bytes = std::fs::read(path).map_err(|e| io_error(&e, path))?;
    let payload: &[u8] = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) { &bytes[3..] } else { &bytes[..] };
    match String::from_utf8(payload.to_vec()) {
        Ok(text) => Ok(text),
        Err(err) => {
            let pos = err.utf8_error().valid_up_to();
            let bad = err.as_bytes().get(pos).copied().unwrap_or(0);
            let detail = if err.utf8_error().error_len().is_none() {
                "unexpected end of data"
            } else if (0x80..=0xBF).contains(&bad) {
                "invalid continuation byte"
            } else {
                "invalid start byte"
            };
            Err(OpenApiError::new(
                "UnicodeDecodeError",
                format!("'utf-8' codec can't decode byte 0x{:02x} in position {}: {}", bad, pos, detail),
            ))
        }
    }
}

/// yaml_rt scalar → JSON value. Timestamp scalars carry their
/// `str(date)/str(datetime)` dump text — exactly what upstream's
/// `json.dumps(..., default=str)` renders for the constructed date/datetime.
fn scalar_to_value(s: &RtScalar) -> Value {
    match s {
        RtScalar::Null => Value::Null,
        RtScalar::Bool(b) => Value::Bool(*b),
        RtScalar::Int(i) => Value::Number(serde_json::Number::from(*i)),
        RtScalar::Float(f) => Value::Number(serde_json::Number::from_f64(*f).unwrap_or_else(|| serde_json::Number::from(0))),
        RtScalar::Str(text) => Value::String(text.clone()),
        RtScalar::Ts(text) => Value::String(text.clone()),
    }
}

/// Convert a YAML mapping scalar key using Python `json.dumps` key coercion rules.
fn key_text(s: &RtScalar) -> Result<String, OpenApiError> {
    match s {
        RtScalar::Str(text) => Ok(text.clone()),
        RtScalar::Bool(true) => Ok("true".to_string()),
        RtScalar::Bool(false) => Ok("false".to_string()),
        RtScalar::Null => Ok("null".to_string()),
        RtScalar::Int(i) => Ok(i.to_string()),
        RtScalar::Float(f) => Ok(py_float_repr(*f)),
        RtScalar::Ts(text) => {
            let kind = if text.contains(' ') { "datetime.datetime" } else { "datetime.date" };
            Err(OpenApiError::new(
                "TypeError",
                format!("keys must be str, int, float, bool or None, not '{}'", kind),
            ))
        }
    }
}

fn rt_to_value(node: &RtNode) -> Result<Value, OpenApiError> {
    match node {
        RtNode::Scalar(s) => Ok(scalar_to_value(s)),
        RtNode::Seq(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(rt_to_value(item)?);
            }
            Ok(Value::Array(out))
        }
        RtNode::Map(entries) => {
            let mut m = Map::new();
            for (k, v) in entries {
                // Python dict semantics: duplicate keys collapse (last value
                // wins, first insertion position kept — Map::insert does both).
                m.insert(key_text(k)?, rt_to_value(v)?);
            }
            Ok(Value::Object(m))
        }
    }
}

fn yaml_parse(content: &str) -> Result<Value, OpenApiError> {
    match yaml_safe_load_rt(content) {
        Ok(node) => rt_to_value(&node),
        Err(msg) => Err(OpenApiError::new("ValueError", msg)),
    }
}

/// `json.loads(content)` with the CPython JSON semantics of the py_json
/// `Failed to parse OpenAPI spec '<path>': <json error>` ValueError.
fn json_parse(content: &str, path: &str) -> Result<Value, OpenApiError> {
    match py_json::parse(content) {
        Ok(v) => Ok(v),
        Err(err) => Err(OpenApiError::new(
            "ValueError",
            format!("Failed to parse OpenAPI spec '{}': {}", path, py_json::decode_error_text(&err, content)),
        )),
    }
}

/// Read an OpenAPI specification from a YAML or JSON file, inferring format
/// by extension and falling back from JSON to YAML on unknown extensions.
pub fn read_spec(path: &str) -> Result<Value, OpenApiError> {
    let basename = match path.rfind('/') {
        Some(idx) => &path[idx + 1..],
        None => path,
    };
    // os.path.splitext(path)[1].lower(): the last dot AFTER the last slash,
    // and a leading dot of the basename is not an extension.
    let extension: String = match basename.rfind('.') {
        Some(idx) if idx > 0 => basename[idx..].to_lowercase(),
        _ => String::new(),
    };
    let content = read_utf8_sig(path)?;
    let parsed: Value = match extension.as_str() {
        ".json" => json_parse(&content, path)?,
        ".yaml" | ".yml" => yaml_parse(&content)?,
        _ => match json_parse(&content, path) {
            Ok(v) => v,
            Err(_) => yaml_parse(&content)?,
        },
    };
    let obj = match parsed {
        Value::Object(m) => m,
        other => {
            return Err(OpenApiError::new(
                "ValueError",
                format!(
                    "OpenAPI spec '{}' must contain a mapping at the top level, got {}.",
                    path,
                    py_type_name(&other)
                ),
            ))
        }
    };
    if !obj.contains_key("openapi") && !obj.contains_key("swagger") {
        return Err(OpenApiError::new(
            "ValueError",
            format!("OpenAPI spec '{}' is missing the required 'openapi' or 'swagger' version key.", path),
        ));
    }
    Ok(Value::Object(obj))
}

/// Resolve a local JSON pointer (e.g. `#/components/schemas/User`) using ASCII array indices.
fn resolve_pointer<'a>(spec: &'a Value, pointer: &str) -> Option<&'a Value> {
    let mut node = spec;
    let p = pointer.trim_start_matches('#');
    let p = p.trim_start_matches('/');
    if p.is_empty() {
        return None;
    }
    for raw_token in p.split('/') {
        let token = raw_token.replace("~1", "/").replace("~0", "~");
        match node {
            Value::Object(m) => match m.get(&token) {
                Some(next) => node = next,
                None => return None,
            },
            Value::Array(items) => {
                if !token.is_empty() && token.chars().all(|c| c.is_ascii_digit()) {
                    match token.parse::<usize>() {
                        Ok(idx) if idx < items.len() => node = &items[idx],
                        _ => return None,
                    }
                } else {
                    return None;
                }
            }
            _ => return None,
        }
    }
    Some(node)
}

/// Resolve JSON `$ref` targets recursively up to `_MAX_REF_DEPTH`, preserving
/// cyclic references without exponential expansion.
fn resolve_local_refs(node: &Value, spec: &Value, depth: usize, active_refs: &[String]) -> Value {
    if depth > MAX_REF_DEPTH {
        return node.clone();
    }
    match node {
        Value::Object(m) => {
            let ref_target = match m.get("$ref") {
                Some(Value::String(r)) if r.starts_with("#/") => Some(r.clone()),
                _ => None,
            };
            if let Some(r) = ref_target {
                if active_refs.iter().any(|a| a == &r) {
                    return node.clone();
                }
                return match resolve_pointer(spec, &r) {
                    None => node.clone(),
                    Some(target) => {
                        let mut next_active = active_refs.to_vec();
                        next_active.push(r);
                        resolve_local_refs(target, spec, depth + 1, &next_active)
                    }
                };
            }
            let mut out = Map::new();
            for (k, v) in m {
                out.insert(k.clone(), resolve_local_refs(v, spec, depth, active_refs));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(
            items.iter().map(|item| resolve_local_refs(item, spec, depth, active_refs)).collect(),
        ),
        _ => node.clone(),
    }
}

/// Upstream `_merge_parameters(path_item, operation)` — path-item level
/// parameters plus operation parameters; operation wins on the
/// `(str(name), str(in))` collision, first-seen key order is kept (Python
/// dict semantics: overwriting a key keeps its position).
fn merge_parameters(path_item: &Value, operation: &Value) -> Vec<Value> {
    let mut keys: Vec<(String, String)> = Vec::new();
    let mut values: Vec<Value> = Vec::new();
    let empty = Value::Null;
    for source in [path_item.get("parameters").unwrap_or(&empty), operation.get("parameters").unwrap_or(&empty)] {
        if let Value::Array(params) = source {
            for parameter in params {
                if let Value::Object(p) = parameter {
                    let name = py_str(p.get("name").unwrap_or(&Value::Null));
                    let loc = py_str(p.get("in").unwrap_or(&Value::Null));
                    match keys.iter().position(|k| *k == (name.clone(), loc.clone())) {
                        Some(idx) => values[idx] = parameter.clone(),
                        None => {
                            keys.push((name, loc));
                            values.push(parameter.clone());
                        }
                    }
                }
            }
        }
    }
    values
}

/// Upstream `_endpoint_summary_text(operation, parameters)` — operation
/// summary plus a compact listing of the merged parameters.
fn endpoint_summary_text(operation: &Value, parameters: &[Value]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let summary_raw = operation.get("summary").cloned().unwrap_or(Value::Null);
    let summary_str = py_trim(&py_str(&or_empty(&summary_raw))).to_string();
    parts.push(summary_str);
    let mut rendered: Vec<String> = Vec::new();
    for parameter in parameters {
        let name_raw = parameter.get("name").cloned().unwrap_or(Value::Null);
        let name = py_trim(&py_str(&or_empty(&name_raw))).to_string();
        if name.is_empty() {
            continue;
        }
        let location_raw = parameter.get("in").cloned().unwrap_or(Value::Null);
        let location = py_trim(&py_str(&or_empty(&location_raw))).to_string();
        let required = parameter.get("required").cloned().unwrap_or(Value::Null);
        let flag = if py_truthy(&required) { ", required" } else { "" };
        if location.is_empty() {
            rendered.push(name);
        } else {
            rendered.push(format!("{} ({}{})", name, location, flag));
        }
    }
    if !rendered.is_empty() {
        parts.push(format!("Parameters: {}", rendered.join("; ")));
    }
    parts.iter().filter(|p| !p.is_empty()).cloned().collect::<Vec<String>>().join(" | ")
}

/// `x or ""` for the summary/name/location slots: falsy values collapse to
/// the empty string, truthy ones go through Python `str()`.
fn or_empty(v: &Value) -> Value {
    if py_truthy(v) {
        v.clone()
    } else {
        Value::String(String::new())
    }
}

/// Upstream `summarize_spec(spec)` — title, version, base URL and the
/// endpoint list (insertion order of `paths`, capped at 100).
pub fn summarize_spec(spec: &Value) -> Result<Value, OpenApiError> {
    let spec_obj = match spec {
        Value::Object(m) => m,
        // `spec.get(...)` on a non-dict: upstream AttributeError with the
        // Python type name.
        other => {
            return Err(OpenApiError::new(
                "AttributeError",
                format!("'{}' object has no attribute 'get'", py_type_name(other)),
            ))
        }
    };

    let info_or = spec_obj.get("info").cloned().unwrap_or(Value::Null);
    let empty_info = Map::new();
    let info = match &info_or {
        v if py_truthy(v) => match v {
            Value::Object(m) => m,
            _ => &empty_info,
        },
        _ => &empty_info,
    };

    let mut base_url = String::new();
    let servers_or = spec_obj.get("servers").cloned().unwrap_or(Value::Null);
    let mut handled_servers = false;
    if py_truthy(&servers_or) {
        // `servers[0]`: subscription of the first element (str → char,
        // non-subscriptable → TypeError, non-empty dict → KeyError 0).
        match &servers_or {
            Value::Array(items) => {
                if let Some(Value::Object(first_map)) = items.first() {
                    let url = first_map.get("url").cloned().unwrap_or(Value::Null);
                    if py_truthy(&url) {
                        base_url = py_str(&url);
                        handled_servers = true;
                    }
                }
            }
            Value::String(_) => {
            }
            Value::Object(_) => return Err(OpenApiError::new("KeyError", "0")),
            other => {
                return Err(OpenApiError::new(
                    "TypeError",
                    format!("'{}' object is not subscriptable", py_type_name(other)),
                ))
            }
        }
    }
    if !handled_servers {
        let host = spec_obj.get("host").cloned().unwrap_or(Value::Null);
        if py_truthy(&host) {
            let schemes_or = spec_obj.get("schemes").cloned().unwrap_or(Value::Null);
            let first_scheme: Value = if py_truthy(&schemes_or) {
                match &schemes_or {
                    Value::Array(items) if !items.is_empty() => items[0].clone(),
                    Value::String(s) => match s.chars().next() {
                        Some(c) => Value::String(c.to_string()),
                        None => Value::Null,
                    },
                    Value::Array(_) => Value::Null,
                    Value::Object(_) => return Err(OpenApiError::new("KeyError", "0")),
                    other => {
                        return Err(OpenApiError::new(
                            "TypeError",
                            format!("'{}' object is not subscriptable", py_type_name(other)),
                        ))
                    }
                }
            } else {
                Value::String("https".to_string())
            };
            let base_path_or = spec_obj.get("basePath").cloned().unwrap_or(Value::Null);
            let base_path = if py_truthy(&base_path_or) { py_str(&base_path_or) } else { String::new() };
            base_url = format!("{}://{}{}", py_str(&first_scheme), py_str(&host), base_path);
        }
    }

    let mut endpoints: Vec<Value> = Vec::new();
    let paths_or = spec_obj.get("paths").cloned().unwrap_or(Value::Null);
    if let Value::Object(paths) = &paths_or {
        for (path, raw_path_item) in paths {
            if !matches!(raw_path_item, Value::Object(_)) {
                continue;
            }
            let path_item = resolve_local_refs(raw_path_item, spec, 0, &[]);
            let path_item_map = match &path_item {
                Value::Object(m) => m,
                _ => continue,
            };
            for (method, operation) in path_item_map {
                if !HTTP_METHODS.contains(&method.to_lowercase().as_str())
                    || !matches!(operation, Value::Object(_))
                {
                    continue;
                }
                if endpoints.len() >= MAX_ENDPOINTS {
                    break;
                }
                let mut request_body_schema: Value = Value::Object(Map::new());
                let request_body = operation.get("requestBody").cloned().unwrap_or(Value::Null);
                if matches!(request_body, Value::Object(_)) {
                    let content = request_body.get("content").cloned().unwrap_or(Value::Null);
                    if py_truthy(&content) {
                        request_body_schema = content;
                    }
                } else {
                    // Swagger 2.0: request body arrives as an `in: body` parameter.
                    let params_or = operation.get("parameters").cloned().unwrap_or(Value::Null);
                    if py_truthy(&params_or) {
                        match &params_or {
                            Value::Array(params) => {
                                for param in params {
                                    if let Value::Object(p) = param {
                                        if p.get("in").and_then(|v| v.as_str()) == Some("body") {
                                            let schema = p.get("schema").cloned().unwrap_or(Value::Null);
                                            request_body_schema = if py_truthy(&schema) { schema } else { Value::Object(Map::new()) };
                                            break;
                                        }
                                    }
                                }
                            }
                            Value::String(_) | Value::Object(_) => {}
                            other => {
                                return Err(OpenApiError::new(
                                    "TypeError",
                                    format!("'{}' object is not iterable", py_type_name(other)),
                                ))
                            }
                        }
                    }
                }
                let parameters_or = operation.get("parameters").cloned().unwrap_or(Value::Null);
                let parameters =
                    if py_truthy(&parameters_or) { parameters_or } else { Value::Array(Vec::new()) };
                let method_upper = method.to_uppercase();
                endpoints.push(serde_json::json!({
                    "method": method_upper,
                    "path": path,
                    "operation_id": operation.get("operationId").cloned().unwrap_or(Value::String(String::new())),
                    "summary": endpoint_summary_text(operation, &merge_parameters(&path_item, operation)),
                    "parameters": parameters,
                    "request_body_schema": request_body_schema,
                }));
            }
        }
    }

    Ok(serde_json::json!({
        "title": info.get("title").cloned().unwrap_or(Value::String(String::new())),
        "version": info.get("version").cloned().unwrap_or(Value::String(String::new())),
        "base_url": base_url,
        "endpoints": endpoints,
    }))
}

/// Upstream `_bounded_schema_block(schema)` — cap the serialized size of a
/// request-body schema for the prompt (see the module docs for the bounded
/// sink equivalence).
fn bounded_schema_block(schema: &Value) -> Value {
    let full = crate::cli_scripts::helpers::dump_indent(schema, true, false);
    if py_char_len(&full) <= MAX_SCHEMA_CHARS {
        return schema.clone();
    }
    let cut = py_slice_chars(&full, 0, MAX_SCHEMA_CHARS);
    Value::String(format!("{}{}", py_trim_end(&cut), SCHEMA_TRUNCATION_MARKER))
}

/// Upstream `_bounded_spec_summary(spec_summary)` — copy of the summary with
/// each endpoint's schema block size-capped (insertion order preserved). The
/// non-mapping summary/item → `'<T>' object is not a mapping`; a truthy
/// non-iterable `endpoints` → `'<T>' object is not iterable`.
fn bounded_spec_summary(spec_summary: &Value) -> Result<Value, OpenApiError> {
    let summary_map = match spec_summary {
        Value::Object(m) => m.clone(),
        other => {
            return Err(OpenApiError::new(
                "TypeError",
                format!("'{}' object is not a mapping", py_type_name(other)),
            ))
        }
    };
    let endpoints = summary_map.get("endpoints").cloned().unwrap_or(Value::Null);
    let endpoint_list: Vec<Value> = if py_truthy(&endpoints) {
        match &endpoints {
            Value::Array(items) => items.clone(),
            // str/dict iterate over chars/keys (str items fail the splat);
            // other truthy values are not iterable at all.
            Value::String(_) | Value::Object(_) => {
                return Err(OpenApiError::new("TypeError", "'str' object is not a mapping"))
            }
            other => {
                return Err(OpenApiError::new(
                    "TypeError",
                    format!("'{}' object is not iterable", py_type_name(other)),
                ))
            }
        }
    } else {
        Vec::new()
    };
    let mut new_endpoints: Vec<Value> = Vec::new();
    for endpoint in &endpoint_list {
        match endpoint {
            Value::Object(m) => {
                let mut ep = m.clone();
                let schema = m.get("request_body_schema").cloned().unwrap_or(Value::Null);
                ep.insert("request_body_schema".to_string(), bounded_schema_block(&schema));
                new_endpoints.push(Value::Object(ep));
            }
            other => {
                return Err(OpenApiError::new(
                    "TypeError",
                    format!("'{}' object is not a mapping", py_type_name(other)),
                ))
            }
        }
    }
    let mut out = summary_map;
    out.insert("endpoints".to_string(), Value::Array(new_endpoints));
    Ok(Value::Object(out))
}

pub fn build_prompt(spec_summary: &Value, number_of_testcase: &str) -> Result<String, OpenApiError> {
    let bounded = bounded_spec_summary(spec_summary)?;
    let spec_json = crate::cli_scripts::helpers::dump_indent(&bounded, true, false);
    let mut out = String::new();
    out.push_str("Analyse the following API specification summary and produce functional API test scenarios in Gherkin format.\n");
    out.push('\n');
    out.push_str("Requirements:\n");
    out.push_str(&format!("- Target about {} scenarios in total across all features.\n", number_of_testcase));
    out.push_str("- Write ONE Feature per endpoint-group (all scenarios for the same group of endpoints share one Feature).\n");
    out.push_str("- Each Scenario must have:\n");
    out.push_str("  * 'Given': a realistic precondition (the service is available at the base URL, required auth/token is set up).\n");
    out.push_str("  * 'When': a concrete call to the endpoint with its HTTP method and path, including a sample request body when applicable. Use angle-bracket placeholders (e.g. <user_id>) for dynamic values.\n");
    out.push_str("  * 'Then': the expected HTTP status plus concrete response assertions (status code, field values, data types, null handling).\n");
    out.push_str("- For every critical endpoint include positive scenarios and at least one negative scenario (4xx / validation failures such as missing fields, wrong types, invalid or unknown ids).\n");
    out.push_str("- Validate data correctness, data types, null value handling and adherence to the specification. Cover functional, positive, negative, error handling and integration cases.\n");
    out.push_str("- NEVER use markdown fences (```) or headings. Output ONLY the Gherkin text, no commentary, no explanation.\n");
    out.push('\n');
    out.push_str("Example output format:\n");
    out.push('\n');
    out.push_str("Feature: User management\n");
    out.push_str("    Scenario: Create_user_successfully\n");
    out.push_str("        Given the service is available\n");
    out.push_str("        When I send a POST request to \"/users\" with body {\"name\": \"<name>\"}\n");
    out.push_str("        Then the response status is 201\n");
    out.push('\n');
    out.push_str("OpenAPI specification summary:\n");
    out.push_str(&spec_json);
    Ok(out)
}

/// Upstream `generate_feature_text(spec_path, number_of_testcase, llm)` —
/// read → summarize → prompt → LLM → `clean_gherkin_output`. The LLM
/// response normalization (`getattr(response, "content", response)` → str)
/// is the trait's contract: `GherkinLlm::ainvoke` returns the assistant text.
pub fn generate_feature_text(
    spec_path: &str,
    number_of_testcase: &str,
    llm: &dyn GherkinLlm,
) -> Result<String, OpenApiError> {
    let spec = read_spec(spec_path)?;
    let summary = summarize_spec(&spec)?;
    let prompt = build_prompt(&summary, number_of_testcase)?;
    let content = llm.ainvoke(&prompt).map_err(|err| match err {
        crate::utils::test_builder::TestBuilderError::Llm(msg) => OpenApiError::new("ValueError", msg),
        other => OpenApiError::new("ValueError", format!("{}", other)),
    })?;
    Ok(crate::utils::gherkin_generator::clean_gherkin_output(&content))
}

/// Upstream `generate_api_tests(input_files, output_dir, number_of_testcase,
/// llm)` — per spec: feature text → `{out}/{basename}/` split files.
/// The combined file is written, split, then removed even when the split
/// fails (upstream try/finally).
pub fn generate_api_tests(
    input_files: &[String],
    output_dir: &str,
    number_of_testcase: &str,
    llm: &dyn GherkinLlm,
) -> Result<Vec<String>, OpenApiError> {
    let mut written: Vec<String> = Vec::new();
    for spec_path in input_files {
        let feature_text = generate_feature_text(spec_path, number_of_testcase, llm)?;
        let base_name = py_splitext_stem(py_basename(spec_path));
        let subfolder = py_join(output_dir, base_name);
        makedirs_exist_ok(&subfolder)?;
        let combined_file = py_join(&subfolder, &format!("_combined_{}.feature", base_name));
        if let Err(e) = std::fs::write(&combined_file, "") {
            return Err(io_error(&e, &combined_file));
        }
        if let Some(spot) = py_json::find_surrogate_mark(&feature_text) {
            return Err(OpenApiError::new("UnicodeEncodeError", py_json::unicode_encode_error_text(spot)));
        }
        if let Err(e) = std::fs::write(&combined_file, &feature_text) {
            return Err(io_error(&e, &combined_file));
        }
        let split = match split_feature_file(&combined_file, &subfolder, false) {
            Ok(v) => v,
            Err(e) => {
                let _ = std::fs::remove_file(&combined_file);
                return Err(OpenApiError::new(e.class(), e.message().to_string()));
            }
        };
        let _ = std::fs::remove_file(&combined_file);
        if let Value::Array(entries) = split {
            for entry in entries {
                if let Value::Object(item) = entry {
                    if let Some(Value::String(path)) = item.get("output_file") {
                        written.push(path.clone());
                    }
                }
            }
        }
    }
    Ok(written)
}

pub fn main_entry(argv: &[String], llm: &dyn GherkinLlm) -> (Vec<String>, i32) {
    let mut input_files: Vec<String> = Vec::new();
    let mut output: Option<String> = None;
    let mut testcase_raw: Option<String> = None;
    let mut only_positional = false;
    let is_negative_number = |s: &str| -> bool {
        let body = match s.strip_prefix('-') {
            Some(b) => b,
            None => return false,
        };
        if body.is_empty() {
            return false;
        }
        if body.chars().all(|c| c.is_ascii_digit()) {
            return true; // ^-\d+$
        }
        match body.find('.') {
            Some(pos) => {
                let (int_part, frac_part) = (&body[..pos], &body[pos + 1..]);
                int_part.chars().all(|c| c.is_ascii_digit())
                    && !frac_part.is_empty()
                    && frac_part.chars().all(|c| c.is_ascii_digit())
            }
            None => false,
        }
    };
    let mut i = 0usize;
    while i < argv.len() {
        let arg = &argv[i];
        if only_positional || arg == "--" {
            if arg == "--" && !only_positional {
                only_positional = true;
                i += 1;
                continue;
            }
            input_files.push(arg.clone());
            i += 1;
            continue;
        }
        if arg.starts_with("--") {
            let (name, inline_value): (String, Option<String>) = match arg[2..].find('=') {
                Some(pos) => (format!("--{}", &arg[2..2 + pos]), Some(arg[2 + pos + 1..].to_string())),
                None => (arg.clone(), None),
            };
            let known = ["--output", "--number_of_testcase"];
            let name = if known.contains(&name.as_str()) {
                name
            } else {
                let hits: Vec<&str> = known.iter().copied().filter(|o| o.starts_with(name.as_str())).collect();
                match hits[..] {
                    [only] => only.to_string(),
                    _ => return (Vec::new(), 2),
                }
            };
            let value = match inline_value {
                Some(v) => v,
                None => {
                    let next_ok = i + 1 < argv.len()
                        && (!argv[i + 1].starts_with('-') || is_negative_number(&argv[i + 1]));
                    if next_ok {
                        i += 1;
                        argv[i].clone()
                    } else {
                        return (Vec::new(), 2);
                    }
                }
            };
            match name.as_str() {
                "--output" => output = Some(value),
                "--number_of_testcase" => testcase_raw = Some(value),
                _ => return (Vec::new(), 2),
            }
            i += 1;
            continue;
        }
        if arg == "-" {
            input_files.push(arg.clone());
            i += 1;
            continue;
        }
        if arg.starts_with('-') && !is_negative_number(arg) {
            return (Vec::new(), 2);
        }
        input_files.push(arg.clone());
        i += 1;
    }
    if input_files.is_empty() || output.is_none() {
        return (Vec::new(), 2);
    }
    let number_of_testcase: String = match &testcase_raw {
        Some(raw) => match crate::orchestrator::scheduler::python_int_from_str_checked(raw) {
            Ok(big) => big.to_decimal_string(),
            Err(_) => return (Vec::new(), 2),
        },
        None => "20".to_string(),
    };
    let output = output.unwrap_or_default();
    match generate_api_tests(&input_files, &output, &number_of_testcase, llm) {
        Ok(written) => {
            let mut items = written;
            items.push(format!("Generated {} feature file(s) in {}", items.len(), output));
            (items, 0)
        }
        Err(e) => (vec![format!("Error generating API tests: {}", e.message())], 1),
    }
}

/// `os.path.basename` (POSIX).
fn py_basename(p: &str) -> &str {
    match p.rfind('/') {
        Some(idx) => &p[idx + 1..],
        None => p,
    }
}

/// `os.path.splitext(basename)[0]` (leading-dot basenames keep their name).
fn py_splitext_stem(basename: &str) -> &str {
    match basename.rfind('.') {
        Some(idx) if idx > 0 => &basename[..idx],
        _ => basename,
    }
}

/// `os.path.join(base, name)` (POSIX, two arguments).
fn py_join(base: &str, name: &str) -> String {
    if name.starts_with('/') {
        return name.to_string();
    }
    if base.is_empty() {
        return name.to_string();
    }
    if base.ends_with('/') {
        format!("{}{}", base, name)
    } else {
        format!("{}/{}", base, name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct FixedLlm(&'static str);

    impl GherkinLlm for FixedLlm {
        fn ainvoke(&self, _prompt: &str) -> Result<String, crate::utils::test_builder::TestBuilderError> {
            Ok(self.0.to_string())
        }
    }

    struct RaisingLlm(&'static str);

    impl GherkinLlm for RaisingLlm {
        fn ainvoke(&self, _prompt: &str) -> Result<String, crate::utils::test_builder::TestBuilderError> {
            Err(crate::utils::test_builder::TestBuilderError::Llm(self.0.to_string()))
        }
    }

    fn write_tmp(name: &str, content: &str) -> String {
        let dir = std::env::temp_dir().join("oi_importer_tests");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(name);
        std::fs::write(&path, content).unwrap();
        path.to_string_lossy().to_string()
    }

    #[test]
    fn read_spec_json_with_bom() {
        let path = write_tmp("bom.json", "\u{feff}{\"openapi\": \"3.0.0\"}");
        let spec = read_spec(&path).unwrap();
        assert_eq!(spec.get("openapi"), Some(&json!("3.0.0")));
    }

    #[test]
    fn read_spec_error_messages_match_spec() {
        let arr = write_tmp("arr.json", "[1]");
        let err = read_spec(&arr).unwrap_err();
        assert_eq!(err.class(), "ValueError");
        assert!(err.message().ends_with("must contain a mapping at the top level, got list."));

        let nokey = write_tmp("nokey.json", "{\"a\": 1}");
        let err = read_spec(&nokey).unwrap_err();
        assert!(err.message().ends_with("is missing the required 'openapi' or 'swagger' version key."));

        let broken = write_tmp("broken.json", "{\"a\": ");
        let err = read_spec(&broken).unwrap_err();
        assert!(err.message().starts_with("Failed to parse OpenAPI spec '"));
        assert!(err.message().ends_with("Expecting value: line 1 column 7 (char 6)"));

        let err = read_spec("/nonexistent_dir_xyz/missing.yaml").unwrap_err();
        assert_eq!(err.class(), "FileNotFoundError");
        assert_eq!(err.message(), "[Errno 2] No such file or directory: '/nonexistent_dir_xyz/missing.yaml'");
    }

    #[test]
    fn read_spec_unknown_extension_falls_back_to_yaml() {
        let path = write_tmp("spec.txt", "openapi: 3.0.0\ninfo:\n  title: Y\n");
        let spec = read_spec(&path).unwrap();
        assert_eq!(spec["info"]["title"], json!("Y"));
    }

    #[test]
    fn summarize_oas3_merges_parameters_and_resolves_refs() {
        let spec = json!({
            "openapi": "3.0.0", "info": {"title": "T", "version": "1"},
            "servers": [{"url": "https://api.example.com/v1"}],
            "paths": {
                "/users": {
                    "get": {"operationId": "listUsers", "summary": "List users",
                            "parameters": [{"name": "limit", "in": "query", "required": false}]},
                    "post": {"operationId": "createUser",
                             "requestBody": {"content": {"application/json": {"schema": {"$ref": "#/components/schemas/User"}}}}},
                    "parameters": [{"name": "trace_id", "in": "header", "required": true}]
                }
            },
            "components": {"schemas": {"User": {"type": "object", "properties": {"id": {"type": "integer"}}}}}
        });
        let s = summarize_spec(&spec).unwrap();
        assert_eq!(s.get("base_url"), Some(&json!("https://api.example.com/v1")));
        let endpoints = s.get("endpoints").unwrap().as_array().unwrap();
        assert_eq!(endpoints.len(), 2);
        assert_eq!(endpoints[0]["method"], json!("GET"));
        assert_eq!(
            endpoints[0]["summary"],
            json!("List users | Parameters: trace_id (header, required); limit (query)")
        );
        assert_eq!(endpoints[1]["request_body_schema"]["application/json"]["schema"]["type"], json!("object"));
    }

    #[test]
    fn summarize_swagger2_body_param_and_scheme_fallback() {
        let sw = json!({
            "swagger": "2.0", "info": {"title": "S", "version": "2"},
            "host": "api.example.com", "basePath": "/v2", "schemes": ["https", "http"],
            "paths": {"/pet": {"post": {"parameters": [{"name": "body", "in": "body", "schema": {"type": "object"}}]}}}
        });
        let s = summarize_spec(&sw).unwrap();
        assert_eq!(s.get("base_url"), Some(&json!("https://api.example.com/v2")));
        let endpoints = s.get("endpoints").unwrap().as_array().unwrap();
        assert_eq!(endpoints[0]["request_body_schema"], json!({"type": "object"}));

        let mut no_schemes = sw.clone();
        no_schemes.as_object_mut().unwrap().remove("schemes");
        let s = summarize_spec(&no_schemes).unwrap();
        assert_eq!(s.get("base_url"), Some(&json!("https://api.example.com/v2")));
    }

    #[test]
    fn summarize_keeps_cycles_unresolved() {
        let spec = json!({
            "openapi": "3.0.0",
            "paths": {},
            "components": {"schemas": {
                "A": {"type": "object", "properties": {"b": {"$ref": "#/components/schemas/B"}}},
                "B": {"type": "object", "properties": {"a": {"$ref": "#/components/schemas/A"}}}
            }}
        });
        let s = summarize_spec(&spec).unwrap();
        assert_eq!(s.get("endpoints"), Some(&json!([])));
        let resolved = resolve_local_refs(&spec["components"]["schemas"]["A"], &spec, 0, &[]);
        assert_eq!(
            resolved["properties"]["b"]["properties"]["a"]["properties"]["b"]["$ref"],
            json!("#/components/schemas/B")
        );
        assert_eq!(resolved["properties"]["b"]["properties"]["a"]["properties"]["b"].get("type"), None);
        assert_eq!(resolved["properties"]["b"]["properties"]["a"].get("type"), Some(&json!("object")));
    }

    #[test]
    fn resolve_pointer_escapes_and_indices() {
        let spec = json!({"components": {"schemas": {"a~b": {"type": "object"}}, "list": [1, 2]}});
        assert_eq!(resolve_pointer(&spec, "#/components/schemas/a~0b"), Some(&json!({"type": "object"})));
        assert_eq!(resolve_pointer(&spec, "#/components/list/1"), Some(&json!(2)));
        assert_eq!(resolve_pointer(&spec, "#/components/list/9"), None);
        assert_eq!(resolve_pointer(&spec, "#/"), None);
        assert_eq!(resolve_pointer(&spec, "#/nope"), None);
    }

    #[test]
    fn summarize_skips_non_http_keys_and_caps_endpoints() {
        let spec = json!({
            "openapi": "3.0.0",
            "paths": {
                "parameters": [{"name": "shared", "in": "query"}],
                "x-extensions": {"a": 1},
                "/only": {"x-custom": {"a": 1}, "get": {"summary": "ok"}}
            }
        });
        let s = summarize_spec(&spec).unwrap();
        let endpoints = s.get("endpoints").unwrap().as_array().unwrap();
        assert_eq!(endpoints.len(), 1);
        assert_eq!(endpoints[0]["summary"], json!("ok"));

        let mut many = Map::new();
        many.insert("openapi".to_string(), json!("3.0.0"));
        let mut paths = Map::new();
        for i in 0..105 {
            paths.insert(format!("/p{}", i), json!({"get": {"summary": "s"}}));
        }
        many.insert("paths".to_string(), Value::Object(paths));
        let s = summarize_spec(&Value::Object(many)).unwrap();
        let endpoints = s.get("endpoints").unwrap().as_array().unwrap();
        assert_eq!(endpoints.len(), MAX_ENDPOINTS);
        assert_eq!(endpoints[0]["path"], json!("/p0"));
        assert_eq!(endpoints[99]["path"], json!("/p99"));
    }

    #[test]
    fn summarize_non_dict_raises_attribute_error() {
        let err = summarize_spec(&json!([1])).unwrap_err();
        assert_eq!(err.class(), "AttributeError");
        assert_eq!(err.message(), "'list' object has no attribute 'get'");
    }

    #[test]
    fn bounded_block_passes_small_and_truncates_big() {
        let small = json!({"type": "object"});
        assert_eq!(bounded_schema_block(&small), small);
        // Force the truncation branch with a schema guaranteed oversized.
        let huge: Value = json!({"type": "object", "properties": {
            "a": {"desc": "x".repeat(2200)}
        }});
        let out = bounded_schema_block(&huge);
        let text = out.as_str().unwrap();
        assert_eq!(py_char_len(text), MAX_SCHEMA_CHARS + SCHEMA_TRUNCATION_MARKER.len());
        assert!(text.ends_with(SCHEMA_TRUNCATION_MARKER));
        assert!(text.starts_with('{'));
    }

    #[test]
    fn bounded_spec_summary_type_errors_match_spec() {
        let err = bounded_spec_summary(&json!([1])).unwrap_err();
        assert_eq!(err.message(), "'list' object is not a mapping");
        let err = bounded_spec_summary(&json!({"endpoints": 5})).unwrap_err();
        assert_eq!(err.message(), "'int' object is not iterable");
        let err = bounded_spec_summary(&json!({"endpoints": [[1]]})).unwrap_err();
        assert_eq!(err.message(), "'list' object is not a mapping");
        let out = bounded_spec_summary(&json!({"title": "x", "endpoints": null})).unwrap();
        assert_eq!(out.get("endpoints"), Some(&json!([])));
    }

    #[test]
    fn build_prompt_matches_expected() {
        let summary = json!({
            "title": "T", "version": "1", "base_url": "https://api.example.com/v1",
            "endpoints": [
                {"method": "GET", "path": "/users", "operation_id": "listUsers",
                 "summary": "List users | Parameters: trace_id (header, required); limit (query)",
                 "parameters": [{"name": "limit", "in": "query", "required": false}],
                 "request_body_schema": {}},
                {"method": "POST", "path": "/users", "operation_id": "createUser",
                 "summary": "Parameters: trace_id (header, required)", "parameters": [],
                 "request_body_schema": {"application/json": {"schema": {"type": "object", "properties": {"id": {"type": "integer"}}}}}}
            ]
        });
        let prompt = build_prompt(&summary, "7").unwrap();
        assert!(prompt.starts_with("Analyse the following API specification summary and produce functional API test scenarios in Gherkin format.\n"));
        assert!(prompt.contains("- Target about 7 scenarios in total across all features.\n"));
        assert!(prompt.contains("        When I send a POST request to \"/users\" with body {\"name\": \"<name>\"}\n"));
    }

    #[test]
    fn generate_api_tests_writes_split_files_and_removes_combined() {
        let dir = std::env::temp_dir().join("oi_importer_tests").join("gen");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let spec_path = dir.join("spec.json");
        std::fs::write(&spec_path, "{\"openapi\": \"3.0.0\"}").unwrap();
        let out = dir.join("out");
        let written = generate_api_tests(
            &[spec_path.to_string_lossy().to_string()],
            out.to_string_lossy().as_ref(),
            "20",
            &FixedLlm("Feature: A\n    Scenario: One\n        Given x\n    Scenario: Two\n        Given y\n"),
        )
        .unwrap();
        assert_eq!(written.len(), 2);
        assert!(written[0].contains("spec/"));
        assert!(std::fs::metadata(&out).unwrap().is_dir());
        // The combined file must not survive.
        let combined = out.join("spec").join("_combined_spec.feature");
        assert!(!combined.exists());
        for path in &written {
            let content = std::fs::read_to_string(path).unwrap();
            assert!(content.contains("Feature: A"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn generate_api_tests_llm_failure_propagates_value_error() {
        let dir = std::env::temp_dir().join("oi_importer_tests").join("raise");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let spec_path = dir.join("spec.json");
        std::fs::write(&spec_path, "{\"openapi\": \"3.0.0\"}").unwrap();
        let err = generate_api_tests(
            &[spec_path.to_string_lossy().to_string()],
            dir.join("out").to_string_lossy().as_ref(),
            "20",
            &RaisingLlm("@raise"),
        )
        .unwrap_err();
        assert_eq!(err.class(), "ValueError");
        assert_eq!(err.message(), "@raise");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn main_entry_argparse_errors_return_usage_status() {
        let dir = std::env::temp_dir().join("oi_importer_tests").join("main");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let spec_path = dir.join("spec.json");
        std::fs::write(&spec_path, "{\"openapi\": \"3.0.0\"}").unwrap();
        let spec_arg = spec_path.to_string_lossy().to_string();
        let llm = FixedLlm("Feature: A\n    Scenario: One\n        Given x\n");
        // missing --output
        let (items, rc) = main_entry(&[spec_arg.clone()], &llm);
        assert_eq!(rc, 2);
        assert!(items.is_empty());
        // no input files
        let (items, rc) = main_entry(&["--output".to_string(), "out".to_string()], &llm);
        assert_eq!(rc, 2);
        assert!(items.is_empty());
        let (items, rc) = main_entry(
            &["--output".to_string(), "--number_of_testcase".to_string(), "5".to_string(), "a.json".to_string()],
            &llm,
        );
        assert_eq!(rc, 2);
        assert!(items.is_empty());
        let (items, rc) = main_entry(
            &["--bogus".to_string(), "a.json".to_string(), "--output".to_string(), "out".to_string()],
            &llm,
        );
        assert_eq!(rc, 2);
        assert!(items.is_empty());
        let (items, rc) = main_entry(
            &["-abc".to_string(), "a.json".to_string(), "--output".to_string(), "out".to_string()],
            &llm,
        );
        assert_eq!(rc, 2);
        assert!(items.is_empty());
        let (items, rc) = main_entry(
            &[spec_arg.clone(), "--output".to_string(), "out".to_string(), "--number_of_testcase".to_string(), "7.5".to_string()],
            &llm,
        );
        assert_eq!(rc, 2);
        assert!(items.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }


    static CHDIR_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());


struct CwdGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    old: std::path::PathBuf,
}
impl CwdGuard {
    fn enter(dir: &std::path::Path) -> CwdGuard {
        let lock = CHDIR_GUARD.lock().unwrap_or_else(|p| p.into_inner());
        let old = std::env::current_dir().unwrap();
        std::env::set_current_dir(dir).unwrap();
        CwdGuard { _lock: lock, old }
    }
}
impl Drop for CwdGuard {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.old);
    }
}


    #[test]
    fn main_entry_success_lists_written_files() {
        let dir = std::env::temp_dir().join("oi_importer_tests").join("mainok");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let spec_path = dir.join("spec.json");
        std::fs::write(&spec_path, "{\"openapi\": \"3.0.0\"}").unwrap();
        let _cwd_guard = CwdGuard::enter(std::path::Path::new(&dir));
        let (items, rc) = main_entry(
            &[
                "spec.json".to_string(),
                "--output".to_string(),
                "out".to_string(),
                "--number_of_testcase".to_string(),
                "17".to_string(),
            ],
            &FixedLlm("Feature: A\n    Scenario: One\n        Given x\n"),
        );
        assert_eq!(rc, 0);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0], "out/spec/One.feature");
        assert_eq!(items[1], "Generated 1 feature file(s) in out");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn main_entry_argparse_abbreviations_and_negative_numbers() {
        let dir = std::env::temp_dir().join("oi_importer_tests").join("abbrev");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let spec_path = dir.join("spec.json");
        std::fs::write(&spec_path, "{\"openapi\": \"3.0.0\"}").unwrap();
        let spec_arg = spec_path.to_string_lossy().to_string();
        let llm = FixedLlm("Feature: A\n    Scenario: One\n        Given x\n");
        let _cwd_guard = CwdGuard::enter(std::path::Path::new(&dir));
        let (items, rc) = main_entry(
            &[spec_arg.clone(), "--out".to_string(), "out".to_string()],
            &llm,
        );
        assert_eq!(rc, 0);
        assert_eq!(items.len(), 2);
        // -5 / -.5 / -5.5 stay positional (negative-number matcher).
        for neg in ["-5", "-.5", "-5.5"] {
            let (items, rc) = main_entry(&[neg.to_string(), "--output".to_string(), "out".to_string()], &llm);
            assert_eq!(rc, 1, "-shape {neg} is positional → FileNotFoundError exit code 1");
            assert!(items[0].starts_with("Error generating API tests: [Errno 2]"));
        }
        for opt in ["-5.", "-5.5.5", "-5x"] {
            let (_, rc) = main_entry(&[opt.to_string(), "--output".to_string(), "out".to_string()], &llm);
            assert_eq!(rc, 2, "-shape {opt} is option-shaped → usage exit code 2");
        }
        // Ambiguous/no-candidate prefixes are usage errors.
        let (_, rc) = main_entry(&[spec_arg.clone(), "--zzz".to_string(), "out".to_string()], &llm);
        assert_eq!(rc, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn main_entry_file_error_prints_error_line() {
        let dir = std::env::temp_dir().join("oi_importer_tests").join("mainerr");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let _cwd_guard = CwdGuard::enter(std::path::Path::new(&dir));
        let (items, rc) = main_entry(
            &["missing.yaml".to_string(), "--output".to_string(), "out".to_string()],
            &FixedLlm("Feature: A\n    Scenario: One\n        Given x\n"),
        );
        assert_eq!(rc, 1);
        assert_eq!(items, vec!["Error generating API tests: [Errno 2] No such file or directory: 'missing.yaml'"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn splitext_stem_and_basename() {
        assert_eq!(py_splitext_stem("spec.yaml"), "spec");
        assert_eq!(py_splitext_stem("spec.tar.gz"), "spec.tar");
        assert_eq!(py_splitext_stem(".bashrc"), ".bashrc");
        assert_eq!(py_basename("/a/b/spec.yaml"), "spec.yaml");
        assert_eq!(py_basename("spec.yaml"), "spec.yaml");
        assert_eq!(py_join("out", "spec"), "out/spec");
        assert_eq!(py_join("", "spec"), "spec");
        assert_eq!(py_join("out/", "spec"), "out/spec");
        assert_eq!(py_join("out", "/abs"), "/abs");
    }
}
