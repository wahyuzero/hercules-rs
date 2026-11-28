
use super::{dom, need, parse_json, py_join, ScriptError, ScriptResult};
use crate::core::memory::yaml_rt::{yaml_safe_load_rt, RtNode, RtScalar};
use serde_json::{Map, Value};

// ---------------------------------------------------------------------------
// YAML round-trip helpers
// ---------------------------------------------------------------------------

fn rt_to_value(node: &RtNode) -> Value {
    match node {
        RtNode::Scalar(s) => scalar_to_value(s),
        RtNode::Seq(items) => Value::Array(items.iter().map(rt_to_value).collect()),
        RtNode::Map(entries) => {
            let mut m = Map::new();
            for (k, v) in entries {
                m.insert(scalar_key_text(k), rt_to_value(v));
            }
            Value::Object(m)
        }
    }
}

fn scalar_to_value(s: &RtScalar) -> Value {
    match s {
        RtScalar::Null => Value::Null,
        RtScalar::Bool(b) => Value::Bool(*b),
        RtScalar::Int(i) => Value::Number(number_from_i64(*i)),
        RtScalar::Float(f) => Value::Number(number_from_f64(*f)),
        RtScalar::Str(text) => Value::String(text.clone()),
        RtScalar::Ts(text) => Value::String(text.clone()),
    }
}

fn scalar_key_text(s: &RtScalar) -> String {
    match s {
        RtScalar::Str(text) => text.clone(),
        RtScalar::Bool(true) => "True".to_string(),
        RtScalar::Bool(false) => "False".to_string(),
        RtScalar::Null => "None".to_string(),
        other => py_str_value(&scalar_to_value(other)),
    }
}

fn number_from_i64(i: i64) -> serde_json::Number {
    serde_json::Number::from(i)
}

fn number_from_f64(f: f64) -> serde_json::Number {
    serde_json::Number::from_f64(f).unwrap_or_else(|| serde_json::Number::from(0))
}

fn py_str_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => crate::utils::py_json::dump(other),
    }
}

/// PyYAML block emitter matching `safe_dump(data, sort_keys=False)`: preserves
/// insertion order and single-quotes strings with `''` doubling when needed.
pub(super) fn yaml_safe_dump_ordered(v: &Value) -> String {
    let mut out = String::new();
    match v {
        Value::Object(m) if !m.is_empty() => emit_map(m, 0, &mut out),
        Value::Array(items) if !items.is_empty() => emit_seq(items, 0, &mut out),
        other => {
            // bare scalar document: write_indent then the explicit `...` end
            out.push_str(&emit_scalar(other, true));
            out.push('\n');
            out.push_str("...\n");
            return out;
        }
    }
    out
}

fn emit_map(m: &Map<String, Value>, indent: usize, out: &mut String) {
    for (key, value) in m {
        out.push_str(&" ".repeat(indent));
        out.push_str(&emit_scalar(&Value::String(key.clone()), true));
        out.push(':');
        match value {
            Value::Object(inner) if !inner.is_empty() => {
                out.push('\n');
                emit_map(inner, indent + 2, out);
            }
            Value::Array(items) if !items.is_empty() => {
                // pyyaml block style: sequence items stay at the KEY indent
                out.push('\n');
                emit_seq(items, indent, out);
            }
            other => {
                out.push(' ');
                out.push_str(&emit_scalar(other, true));
                out.push('\n');
            }
        }
    }
}

fn emit_seq(items: &[Value], indent: usize, out: &mut String) {
    for item in items {
        out.push_str(&" ".repeat(indent));
        out.push('-');
        match item {
            Value::Object(inner) if !inner.is_empty() => {
                out.push(' ');
                let mut sub = String::new();
                emit_map(inner, 0, &mut sub);
                // re-indent the nested map to align after "- "
                for (idx, line) in sub.split_inclusive('\n').enumerate() {
                    if idx == 0 {
                        out.push_str(line.trim_end_matches('\n'));
                        out.push('\n');
                    } else {
                        out.push_str(&" ".repeat(indent + 2));
                        out.push_str(line);
                    }
                }
            }
            Value::Array(inner) if !inner.is_empty() => {
                out.push('\n');
                emit_seq(inner, indent + 2, out);
            }
            other => {
                out.push(' ');
                out.push_str(&emit_scalar(other, true));
                out.push('\n');
            }
        }
    }
}

/// Scalar rendering: plain when the text cannot be re-resolved to another
/// type and carries no indicator characters; single-quoted otherwise.
fn emit_scalar(v: &Value, _top: bool) -> String {
    match v {
        Value::Null => "null".to_string(),
        Value::Bool(true) => "true".to_string(),
        Value::Bool(false) => "false".to_string(),
        Value::Number(n) => {
            // floats keep their Python repr (2.0 stays "2.0")
            n.to_string()
        }
        Value::String(s) => {
            if needs_quote(s) {
                format!("'{}'", s.replace('\'', "''"))
            } else {
                s.clone()
            }
        }
        Value::Object(_) => "{}".to_string(),
        Value::Array(_) => "[]".to_string(),
    }
}

/// pyyaml resolver subset: would this string parse back as a non-string
/// scalar, or is it plain-unrepresentable (indicator chars, spaces, newlines)?
fn needs_quote(s: &str) -> bool {
    if s.is_empty() {
        return true;
    }
    // resolves to another type?
    match s {
        "~" | "null" | "Null" | "NULL" => return true,
        "true" | "True" | "TRUE" | "false" | "False" | "FALSE" | "yes" | "Yes" | "YES" | "no"
        | "No" | "NO" | "on" | "On" | "ON" | "off" | "Off" | "OFF" => return true,
        _ => {}
    }
    if pyyaml_int_like(s) || pyyaml_float_like(s) {
        return true;
    }
    // leading/trailing whitespace, newlines, indicator characters
    if s.starts_with(' ') || s.ends_with(' ') || s.contains('\n') || s.contains('\t') {
        return true;
    }
    let first = s.chars().next().unwrap_or(' ');
    if "#,[]{}&*!|>'\"%@`".contains(first) {
        return true;
    }
    if matches!(first, '-' | '?' | ':') && (s.len() == 1 || s[1..].starts_with(' ')) {
        return true;
    }
    if s.contains(": ") || s.contains(" #") || s.ends_with(':') {
        return true;
    }
    false
}

fn pyyaml_int_like(s: &str) -> bool {
    let body = s.strip_prefix(['-', '+']).unwrap_or(s);
    if body.is_empty() {
        return false;
    }
    if let Some(hex) = body.strip_prefix("0x") {
        return !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit() || c == '_');
    }
    if let Some(oct) = body.strip_prefix("0o") {
        return !oct.is_empty() && oct.chars().all(|c| ('0'..='7').contains(&c) || c == '_');
    }
    if let Some(bin) = body.strip_prefix("0b") {
        return !bin.is_empty() && bin.chars().all(|c| c == '0' || c == '1' || c == '_');
    }
    !body.is_empty()
        && body.chars().all(|c| c.is_ascii_digit() || c == '_')
        && body.chars().any(|c| c.is_ascii_digit())
}

fn pyyaml_float_like(s: &str) -> bool {
    let body = s.strip_prefix(['-', '+']).unwrap_or(s);
    // pyyaml float resolver requires a dot (plain "1e3" stays a string)
    let dot = match body.find('.') {
        Some(idx) => idx,
        None => return false,
    };
    let (int_part, frac_part) = (&body[..dot], &body[dot + 1..]);
    let int_ok = int_part.is_empty() || (int_part.chars().all(|c| c.is_ascii_digit() || c == '_') && int_part.chars().any(|c| c.is_ascii_digit()));
    if !int_ok {
        return false;
    }
    let (frac_digits, exp) = match frac_part.find(['e', 'E']) {
        Some(idx) => (&frac_part[..idx], Some(&frac_part[idx + 1..])),
        None => (frac_part, None),
    };
    let frac_ok = frac_digits.chars().all(|c| c.is_ascii_digit() || c == '_');
    if !frac_ok {
        return false;
    }
    match exp {
        None => true,
        Some(e) => {
            let e_body = e.strip_prefix(['-', '+']).unwrap_or(e);
            !e_body.is_empty() && e_body.chars().all(|c| c.is_ascii_digit())
        }
    }
}

// ---------------------------------------------------------------------------
// trim logic (scripts/trim_openapi_spec.py 1:1)
// ---------------------------------------------------------------------------

fn unescape_token(token: &str) -> String {
    token.replace("~1", "/").replace("~0", "~")
}

pub(super) fn iter_refs(node: &Value, out: &mut Vec<String>) {
    match node {
        Value::Object(m) => {
            for (key, value) in m {
                if key == "$ref" {
                    if let Value::String(s) = value {
                        if s.starts_with("#/") {
                            out.push(s.clone());
                            continue;
                        }
                    }
                }
                iter_refs(value, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                iter_refs(item, out);
            }
        }
        _ => {}
    }
}

/// Resolve `#/a/b` — unescaped token first, then raw; Err = dangling.
fn resolve_pointer<'a>(spec: &'a Value, ref_str: &str) -> Result<(Vec<String>, &'a Value), ()> {
    let mut node = spec;
    let mut resolved: Vec<String> = Vec::new();
    for raw in ref_str[2..].split('/') {
        let dict = match node {
            Value::Object(m) => m,
            _ => return Err(()),
        };
        let unescaped = unescape_token(raw);
        if let Some(next) = dict.get(&unescaped) {
            node = next;
            resolved.push(unescaped);
        } else if let Some(next) = dict.get(raw) {
            node = next;
            resolved.push(raw.to_string());
        } else {
            return Err(());
        }
    }
    Ok((resolved, node))
}

fn is_schema_pointer(segments: &[String]) -> bool {
    if segments.first().map(|s| s.as_str()) == Some("definitions") {
        return true;
    }
    segments.len() >= 2 && segments[0] == "components" && segments[1] == "schemas"
}

pub(super) fn collect_schema_refs(spec: &Value, roots: Vec<Value>) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    let mut queue: Vec<Value> = roots;
    let mut seen_refs: Vec<String> = Vec::new();
    while let Some(node) = queue.pop() {
        let mut refs = Vec::new();
        iter_refs(&node, &mut refs);
        for ref_str in refs {
            if seen_refs.contains(&ref_str) {
                continue;
            }
            seen_refs.push(ref_str.clone());
            let Ok((segments, target)) = resolve_pointer(spec, &ref_str) else {
                continue;
            };
            if is_schema_pointer(&segments) {
                let joined = segments.join("/");
                if !kept.contains(&joined) {
                    kept.push(joined);
                }
            }
            queue.push(target.clone());
        }
    }
    kept
}

fn prune_section(spec: &mut Value, kept: &[String], section: &[&str]) -> usize {
    // Stage 1: compute survivors (or detect the missing-entries no-op).
    enum Stage {
        Missing,
        Survivors(Vec<(String, Value)>),
    }
    let stage = {
        let mut node = &mut *spec;
        for seg in &section[..section.len() - 1] {
            match node {
                Value::Object(m) => match m.get_mut(*seg) {
                    Some(v) => node = v,
                    None => return 0,
                },
                _ => return 0,
            }
        }
        let last = section[section.len() - 1];
        match node {
            Value::Object(m) => match m.get_mut(last) {
                Some(Value::Object(entries)) => {
                    let prefix = format!("{}/", section.join("/"));
                    let referenced = |name: &str| -> bool {
                        kept.iter().any(|k| {
                            k == &format!("{prefix}{name}") || k == &format!("{prefix}{}", unescape_token(name))
                        })
                    };
                    Stage::Survivors(
                        entries
                            .iter()
                            .filter(|(name, _)| referenced(name))
                            .map(|(name, body)| (name.clone(), body.clone()))
                            .collect(),
                    )
                }
                _ => Stage::Missing,
            },
            _ => Stage::Missing,
        }
    };
    let survivors = match stage {
        Stage::Missing => return 0,
        Stage::Survivors(items) => items,
    };
    if !survivors.is_empty() {
        // Stage 2: rebuild the entries map in original order.
        let mut node = &mut *spec;
        for seg in &section[..section.len() - 1] {
            match node {
                Value::Object(m) => match m.get_mut(*seg) {
                    Some(v) => node = v,
                    None => return 0,
                },
                _ => return 0,
            }
        }
        let last = section[section.len() - 1];
        let Value::Object(m) = node else { return 0 };
        let Some(Value::Object(entries)) = m.get_mut(last) else { return 0 };
        let mut rebuilt = Map::new();
        let count = survivors.len();
        for (name, body) in survivors {
            rebuilt.insert(name, body);
        }
        *entries = rebuilt;
        return count;
    }
    // Stage 3: nothing referenced — drop the (now empty) section entirely.
    let mut node = &mut *spec;
    for seg in &section[..section.len() - 1] {
        match node {
            Value::Object(m) => match m.get_mut(*seg) {
                Some(v) => node = v,
                None => return 0,
            },
            _ => return 0,
        }
    }
    if let Value::Object(m) = node {
        m.remove(section[section.len() - 1]);
    }
    if section.len() == 2 && section[0] == "components" && section[1] == "schemas" {
        if let Value::Object(m) = &mut *spec {
            let empty = matches!(m.get("components"), Some(Value::Object(c)) if c.is_empty());
            if empty {
                m.remove("components");
            }
        }
    }
    0
}

pub(super) fn trim_spec(spec: &Value, exact_paths: &[String], path_prefixes: &[String]) -> Result<(Value, usize), ScriptError> {
    if exact_paths.is_empty() && path_prefixes.is_empty() {
        return Err(dom("ValueError", "Nothing to keep: pass --paths and/or --path-prefix"));
    }
    let mut trimmed = spec.clone();
    let declared = match trimmed.get("paths") {
        Some(Value::Object(m)) => m.clone(),
        _ => return Err(dom("ValueError", "Spec has no 'paths' section to trim")),
    };
    let kept_paths: Map<String, Value> = declared
        .into_iter()
        .filter(|(path, _)| {
            exact_paths.iter().any(|p| p == path) || path_prefixes.iter().any(|pre| path.starts_with(pre.as_str()))
        })
        .collect();
    if kept_paths.is_empty() {
        return Err(dom(
            "ValueError",
            "No declared path matched the requested --paths/--path-prefix filters",
        ));
    }
    if let Value::Object(m) = &mut trimmed {
        m.insert("paths".to_string(), Value::Object(kept_paths));
    }
    let kept_refs = collect_schema_refs(spec, vec![trimmed.clone()]);
    let swagger_20 = match spec.get("swagger") {
        Some(Value::String(s)) => s.starts_with('2'),
        Some(Value::Null) | None => "".starts_with('2'),
        Some(other) => py_str_value(other).starts_with('2'),
    };
    let mut kept_schemas = 0;
    if swagger_20 {
        kept_schemas = prune_section(&mut trimmed, &kept_refs, &["definitions"]);
    } else if matches!(spec.get("components"), Some(Value::Object(_))) {
        kept_schemas = prune_section(&mut trimmed, &kept_refs, &["components", "schemas"]);
    }
    Ok((trimmed, kept_schemas))
}

// ---------------------------------------------------------------------------
// command wrapper
// ---------------------------------------------------------------------------

pub fn run(args: &[String]) -> Result<ScriptResult, ScriptError> {
    need(args, 2, "tos-trim <seed-json> <opts-json>")?;
    let root = super::script_root("tos")?;
    let seed = parse_json(&args[0], "seed json")?;
    super::seed_workspace(&root, &seed)?;
    let opts = parse_json(&args[1], "opts json")?;
    std::env::set_current_dir(&root).map_err(|e| super::py_os_error_for(&e, &root))?;

    let spec_path = py_arg_str(opts.get("spec"));
    let output = match opts.get("output") {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => None,
    };
    let exact_paths: Vec<String> = match opts.get("paths") {
        Some(Value::Array(items)) => items.iter().map(py_str).collect(),
        _ => Vec::new(),
    };
    let path_prefixes: Vec<String> = match opts.get("path_prefix") {
        Some(Value::Array(items)) => items.iter().map(py_str).collect(),
        _ => Vec::new(),
    };

    // load_spec
    let abs = py_join(&root, &spec_path);
    let text = std::fs::read_to_string(&abs).map_err(|e| super::py_os_error_for(&e, &spec_path))?;
    let spec: Value = match crate::utils::py_json::parse(&text) {
        Ok(v) => v,
        Err(_) => match yaml_safe_load_rt(&text) {
            Ok(node) => rt_to_value(&node),
            Err(yaml_err) => return Err(dom("ScannerError", yaml_err)),
        },
    };
    if !matches!(spec, Value::Object(_)) {
        return Err(dom("ValueError", format!("{spec_path}: spec must be a mapping/object")));
    }

    let (trimmed, kept_schemas) = trim_spec(&spec, &exact_paths, &path_prefixes)?;
    let path_count = match trimmed.get("paths") {
        Some(Value::Object(m)) => m.len(),
        _ => 0,
    };

    // dump_spec
    let is_yaml_out = output
        .as_ref()
        .map(|o| o.to_lowercase().ends_with(".yaml") || o.to_lowercase().ends_with(".yml"))
        .unwrap_or(false);
    let text_out = if is_yaml_out {
        yaml_safe_dump_ordered(&trimmed)
    } else {
        format!("{}\n", super::jsonfmt::dump_indent(&trimmed, false, false))
    };
    let mut items: Vec<String> = Vec::new();
    match &output {
        None => {
            // sys.stdout.write(text) — split per the shared emit convention
            items = super::split_output_lines(&text_out);
        }
        Some(out_rel) => {
            let out_path = py_join(&root, out_rel);
            std::fs::write(&out_path, &text_out).map_err(|e| super::py_os_error_for(&e, out_rel))?;
            items.extend(super::read_rel_files(&root, &[out_rel.clone()])?);
        }
    }
    eprintln!("kept {path_count} path(s), {kept_schemas} referenced schema(s)");
    Ok(ScriptResult { items, rc: 0 })
}

fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => crate::utils::py_json::dump(other),
    }
}

fn py_arg_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => crate::utils::py_json::dump(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn yaml_dump_matches_pyyaml_block_style() {
        let v = json!({"swagger": "2.0", "paths": {"/api/o": {"get": {"responses": {"200": {"description": "ok"}}}}},
                       "definitions": {"Owner": {"type": "object", "properties": {"name": {"type": "string"}}}}});
        assert_eq!(
            yaml_safe_dump_ordered(&v),
            "swagger: '2.0'\npaths:\n  /api/o:\n    get:\n      responses:\n        '200':\n          description: ok\ndefinitions:\n  Owner:\n    type: object\n    properties:\n      name:\n        type: string\n"
        );
    }

    #[test]
    fn yaml_dump_seq_keeps_parent_indent() {
        let v = json!({"z": [1, 2], "e": [], "m": {}});
        assert_eq!(yaml_safe_dump_ordered(&v), "z:\n- 1\n- 2\ne: []\nm: {}\n");
    }

    #[test]
    fn yaml_dump_scalar_document_gets_explicit_end() {
        assert_eq!(yaml_safe_dump_ordered(&json!(7)), "7\n...\n");
    }

    #[test]
    fn trim_keeps_transitive_definitions() {
        let spec = json!({
            "swagger": "2.0",
            "paths": {"/api/pets": {"get": {"responses": {"200": {"schema": {"$ref": "#/definitions/Pet"}}}}}, "/api/other": {}},
            "definitions": {"Pet": {"properties": {"o": {"$ref": "#/definitions/Owner"}}}, "Owner": {"type": "object"}, "Unused": {}}
        });
        let (trimmed, count) = trim_spec(&spec, &["/api/pets".to_string()], &[]).unwrap();
        assert_eq!(count, 2);
        let defs = trimmed.get("definitions").unwrap().as_object().unwrap();
        assert!(defs.contains_key("Pet") && defs.contains_key("Owner") && !defs.contains_key("Unused"));
    }

    #[test]
    fn no_filters_and_no_match_raise_valueerror() {
        let spec = json!({"swagger": "2.0", "paths": {"/a": {}}});
        assert!(trim_spec(&spec, &[], &[]).is_err());
        assert!(trim_spec(&spec, &["/nope".to_string()], &[]).is_err());
    }
}
