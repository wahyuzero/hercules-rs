
use super::{exit1, need, parse_json, py_join, uncaught, ScriptError, ScriptResult};

/// Evaluate Python truthiness for optional/value/expression fields (missing keys
/// and empty strings are falsy; non-empty strings including `"0"` are truthy).
fn py_truthy(v: Option<&serde_json::Value>) -> bool {
    match v {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(f) = n.as_f64() {
                f != 0.0
            } else {
                // arbitrary_precision keeps digit strings; nonzero unless all zeros
                !n.to_string().chars().all(|c| c == '0' || c == '.' || c == '-')
            }
        }
        Some(serde_json::Value::String(s)) => !s.is_empty(),
        Some(serde_json::Value::Array(a)) => !a.is_empty(),
        Some(serde_json::Value::Object(m)) => !m.is_empty(),
    }
}

fn py_get<'a>(v: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
    match v {
        serde_json::Value::Object(m) => m.get(key),
        _ => None,
    }
}

/// `json.loads` on a GUESS value, then `.get("clue", raw)` — a parse failure
/// keeps the raw text (upstream bare `except: pass`).
fn guess_clue(raw_val: &str) -> String {
    if raw_val.starts_with('{') && raw_val.ends_with('}') {
        if let Ok(parsed) = crate::utils::py_json::parse(raw_val) {
            if let serde_json::Value::Object(m) = &parsed {
                if let Some(clue) = m.get("clue") {
                    if !clue.is_null() {
                        return py_scalar_text(clue);
                    }
                }
            }
            // parsed but no "clue" key: `clue_dict.get("clue", raw_val)` -> raw
            return raw_val.to_string();
        }
    }
    raw_val.to_string()
}

/// Python str() of a JSON scalar for report interpolation (strings verbatim).
fn py_scalar_text(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Null => "None".to_string(),
        serde_json::Value::Bool(true) => "True".to_string(),
        serde_json::Value::Bool(false) => "False".to_string(),
        other => crate::utils::py_json::dump(other),
    }
}

pub fn generate_features_report(data: &serde_json::Value) -> Result<String, ScriptError> {
    let mut lines: Vec<String> = Vec::new();
    let empty = Vec::new();
    let features = match py_get(data, "journeys") {
        Some(serde_json::Value::Array(items)) => items.clone(),
        _ => empty,
    };
    for (fi, feature) in features.iter().enumerate() {
        let feature_idx = fi + 1;
        let feature_title = match py_get(feature, "title") {
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(other) => py_scalar_text(other),
            None => "Untitled Feature".to_string(),
        };
        lines.push(format!("\n=== FEATURE #{feature_idx}: {feature_title} ==="));
        let no_cases = Vec::new();
        let scenarios = match py_get(feature, "cases") {
            Some(serde_json::Value::Array(items)) => items.clone(),
            _ => no_cases,
        };
        for (si, scenario_obj) in scenarios.iter().enumerate() {
            let scenario_idx = si + 1;
            let scenario_title = match py_get(scenario_obj, "title") {
                Some(serde_json::Value::String(s)) => s.clone(),
                Some(other) => py_scalar_text(other),
                None => "Untitled Scenario".to_string(),
            };
            lines.push(format!("\n  -> Scenario #{scenario_idx}: {scenario_title}"));
            let no_steps = Vec::new();
            let steps = match py_get(scenario_obj, "steps") {
                Some(serde_json::Value::Array(items)) => items.clone(),
                _ => no_steps,
            };
            for (sti, step) in steps.iter().enumerate() {
                let step_idx = sti + 1;
                let action = py_get(step, "action").map(py_scalar_text).unwrap_or_default();
                let value = py_get(step, "value").map(py_scalar_text).unwrap_or_default();
                let expression = py_get(step, "expression").map(py_scalar_text).unwrap_or_default();
                let optional_str = if py_truthy(py_get(step, "optional")) { "(Optional)" } else { "" };
                let target = py_get(step, "target").cloned().unwrap_or(serde_json::Value::Null);
                let target_text = py_get(&target, "text").map(py_scalar_text).unwrap_or_default();

                let mut guess_clues: Vec<String> = Vec::new();
                if let Some(serde_json::Value::Array(selectors)) = py_get(&target, "selectors") {
                    for sel in selectors {
                        if matches!(py_get(sel, "type"), Some(t) if py_scalar_text(t) == "GUESS") {
                            let raw_val = match py_get(sel, "value") {
                                Some(serde_json::Value::String(s)) => s.clone(),
                                Some(serde_json::Value::Null) => {
                                    return Err(super::exit1(
                                        "AttributeError: 'NoneType' object has no attribute 'startswith'",
                                    ))
                                }
                                None => String::new(),
                                Some(other) => py_scalar_text(other),
                            };
                            guess_clues.push(guess_clue(&raw_val));
                        }
                    }
                }

                lines.push(format!("\n    Step {step_idx} {optional_str}"));
                lines.push(format!("      Action     : {action}"));
                if py_truthy(py_get(step, "value")) {
                    lines.push(format!("      Value      : {value}"));
                }
                if py_truthy(py_get(step, "expression")) {
                    lines.push(format!("      Expression : {expression}"));
                }
                if py_truthy(py_get(&target, "text")) {
                    lines.push(format!("      TargetText : {target_text}"));
                }
                if !guess_clues.is_empty() {
                    lines.push("      Guess Clues:".to_string());
                    for clue in guess_clues {
                        lines.push(format!("         - {clue}"));
                    }
                }
            }
        }
    }
    Ok(lines.join("\n"))
}

pub fn run(args: &[String]) -> Result<ScriptResult, ScriptError> {
    need(args, 3, "jc-report <seed-json> <input-rel> <output-rel>")?;
    let root = super::script_root("jc")?;
    let seed = parse_json(&args[0], "seed json")?;
    super::seed_workspace(&root, &seed)?;
    std::env::set_current_dir(&root).map_err(|e| super::py_os_error_for(&e, &root))?;

    let mut argv: Vec<String> = Vec::new();
    if !args[1].is_empty() {
        argv.push(args[1].clone());
        if !args[2].is_empty() {
            argv.push(args[2].clone());
        }
    }
    // Upstream __main__ argv defaults (len(sys.argv) > 1 / > 2).
    let input_file = if !argv.is_empty() { argv[0].clone() } else { "raw_jsons/test1.json".to_string() };
    let output_file = if argv.len() > 1 { argv[1].clone() } else { "output_txt/test_report.txt".to_string() };

    let mut items: Vec<String> = Vec::new();
    let rc: i32 = 0;
    let outcome: Result<serde_json::Value, ScriptError> = (|| {
        let text = std::fs::read_to_string(&input_file).map_err(|e| uncaught(super::py_os_error_for(&e, &input_file)))?;
        crate::utils::py_json::parse(&text).map_err(|err| uncaught(exit1(format!(
            "json.decoder.JSONDecodeError: {}",
            crate::utils::py_json::decode_error_text(&err, &text)
        ))))
    })();
    match outcome {
        Ok(data) => {
            let report = match generate_features_report(&data) {
                Ok(rep) => rep,
                Err(err) => return Err(err),
            };
            let out_path = py_join(&root, &output_file);
            if let Some(parent) = super::py_dirname(&out_path) {
                std::fs::create_dir_all(&parent).map_err(|e| super::py_os_error_for(&e, &parent))?;
            }
            std::fs::write(&out_path, &report).map_err(|e| uncaught(super::py_os_error_for(&e, &out_path)))?;
            // print("Test steps report generated!\n") + print(report): the
            // first print emits the line + its own newline, the second the
            // report + one terminator — the items reconstruct that stream.
            items.push("Test steps report generated!\n".to_string());
            items.push(report);
        }
        Err(err) => {
            return Err(err);
        }
    }
    if rc == 0 {
        items.extend(super::read_rel_files(&root, &[output_file])?);
    }
    Ok(ScriptResult { items, rc })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn report_matches_upstream_layout() {
        let data = json!({"journeys": [{"title": "Checkout Flow", "cases": [{
            "title": "Buy happy",
            "steps": [
                {"action": "click", "target": {"text": "Buy button", "selectors": [
                    {"type": "CSS", "value": ".buy"},
                    {"type": "GUESS", "value": "{\"clue\": \"buy-now button\"}"}]}},
                {"action": "type", "optional": true, "value": "myUser"},
                {"action": "assert", "expression": "$x > 1", "target": {"text": "total", "selectors": [
                    {"type": "GUESS", "value": "{broken json"}]}}
            ]}]}]});
        let report = generate_features_report(&data).unwrap();
        assert_eq!(
            report,
            "\n=== FEATURE #1: Checkout Flow ===\n\n  -> Scenario #1: Buy happy\n\n    Step 1 \n      Action     : click\n      TargetText : Buy button\n      Guess Clues:\n         - buy-now button\n\n    Step 2 (Optional)\n      Action     : type\n      Value      : myUser\n\n    Step 3 \n      Action     : assert\n      Expression : $x > 1\n      TargetText : total\n      Guess Clues:\n         - {broken json"
        );
    }

    #[test]
    fn guess_fallbacks_match_upstream() {
        let data = json!({"journeys": [{"title": "G", "cases": [{"title": "C", "steps": [
            {"action": "click", "target": {"selectors": [
                {"type": "GUESS", "value": "{\"clue\": \"valid clue\"}"},
                {"type": "GUESS", "value": "not json at all"},
                {"type": "GUESS", "value": "{broken json"}]}}]}]}]});
        let report = generate_features_report(&data).unwrap();
        assert!(report.contains("         - valid clue\n         - not json at all\n         - {broken json"));
    }

    #[test]
    fn empty_journeys_give_empty_report() {
        assert_eq!(generate_features_report(&json!({"journeys": []})).unwrap(), "");
    }
}
