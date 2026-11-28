
use super::{need, exit1, parse_json, py_join, uncaught, ScriptError, ScriptResult};
use serde_json::Value;

const CJ_TEMPLATE: &str = include_str!("templates/cj_prompt_template.txt");
const GF_P2: &str = include_str!("templates/gf_p2.txt");
const VM_TEMPLATE: &str = include_str!("templates/vm_prompt_template.txt");
const GS_TAIL: &str = include_str!("templates/gs_tail.txt");

// ---------------------------------------------------------------------------
// shared response plumbing
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum SeamMode {
    Canned(String),
    Prompt,
    Kwargs,
    Raise(String),
}

fn seam_mode_from_opts(opts: &Value) -> Option<SeamMode> {
    match opts.get("canned") {
        Some(Value::String(s)) => match s.as_str() {
            "@prompt" => Some(SeamMode::Prompt),
            "@kwargs" => Some(SeamMode::Kwargs),
            "@raise" => Some(SeamMode::Raise(s.clone())),
            other => Some(SeamMode::Canned(other.to_string())),
        },
        _ => None,
    }
}

fn generate_test_cases(prompt: &str, model: &str, mode: &Option<SeamMode>) -> Result<(String, String), String> {
    let response = match mode {
        None => return Err("openai: no client seam configured".to_string()),
        Some(SeamMode::Raise(payload)) => return Err(payload.clone()),
        Some(SeamMode::Kwargs) => {
            let mut m = serde_json::Map::new();
            m.insert("model".to_string(), Value::String(model.to_string()));
            if !model.contains("o1") {
                m.insert(
                    "temperature".to_string(),
                    Value::Number(serde_json::Number::from_f64(0.7).unwrap_or_else(|| serde_json::Number::from(0))),
                );
            }
            super::jsonfmt::dump_default(&Value::Object(m))
        }
        Some(SeamMode::Prompt) => prompt.to_string(),
        Some(SeamMode::Canned(canned)) => canned.clone(),
    };
    Ok((format!("Response from OpenAI API: {response}\n"), response))
}

/// `split_features` — cut before each `Feature:` line, strip blocks.
pub(super) fn split_features(response_text: &str) -> Vec<String> {
    let mut features: Vec<String> = Vec::new();
    let mut current_feature = String::new();
    for line in response_text.split('\n') {
        if line.trim().starts_with("Feature:") && !current_feature.is_empty() {
            features.push(current_feature.trim().to_string());
            current_feature = String::new();
        }
        current_feature.push_str(line);
        current_feature.push('\n');
    }
    if !current_feature.trim().is_empty() {
        features.push(current_feature.trim().to_string());
    }
    features
}

pub(super) fn clean_test_data(test_data: &str) -> String {
    test_data.replace("```plaintext", "").replace("```", "").trim().to_string()
}

fn ensure_output_folder(output_folder: &str, root: &str) -> Result<(), ScriptError> {
    let dir = py_join(root, output_folder);
    if std::fs::metadata(&dir).map(|m| m.is_dir()).unwrap_or(false) {
        return Ok(());
    }
    std::fs::create_dir_all(&dir).map_err(|e| super::py_os_error_for(&e, &dir))
}

/// `write_feature_files` (the cj/vm and gf/gs shapes coincide over stripped
/// blocks): returns the rel paths written, in order.
fn write_feature_files(
    features: &[String],
    output_folder: &str,
    root: &str,
) -> Result<Vec<String>, ScriptError> {
    ensure_output_folder(output_folder, root)?;
    let mut written = Vec::new();
    for (idx, feature_text) in features.iter().enumerate() {
        if feature_text.is_empty() {
            continue;
        }
        let first_line = feature_text.split('\n').next().unwrap_or("").trim().to_string();
        let file_name = if first_line.starts_with("Feature:") {
            let feature_name = first_line["Feature:".len()..].trim().replace(' ', "_");
            format!("{feature_name}.feature")
        } else {
            format!("feature_{}.feature", idx + 1)
        };
        let cleaned = feature_text.replace("```", "").replace("gherkin", "");
        let rel = py_join(output_folder, &file_name);
        let path = py_join(root, &rel);
        std::fs::write(&path, &cleaned).map_err(|e| super::py_os_error_for(&e, &path))?;
        written.push(rel);
    }
    Ok(written)
}

fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => crate::utils::py_json::dump(other),
    }
}

fn read_seed_and_opts(args: &[String], root_name: &str) -> Result<(String, Value, Value), ScriptError> {
    let root = super::script_root(root_name)?;
    let seed = parse_json(&args[0], "seed json")?;
    super::seed_workspace(&root, &seed)?;
    let opts = parse_json(&args[1], "opts json")?;
    std::env::set_current_dir(&root).map_err(|e| super::py_os_error_for(&e, &root))?;
    std::env::remove_var("OPENAI_API_KEY");
    if let Some(key) = opts.get("api_key") {
        if let Value::String(s) = key {
            std::env::set_var("OPENAI_API_KEY", s);
        }
    }
    Ok((root, seed, opts))
}

/// Convert an uncaught-traceback exit into a ScriptResult that still emits the
/// captured stdout (upstream prints before raising, e.g. `Processing file:`).
fn exit_result(items: Vec<String>, err: ScriptError) -> ScriptResult {
    match err {
        ScriptError::Exit(rc, message) => {
            eprintln!("{message}");
            ScriptResult { items, rc }
        }
        ScriptError::Domain(class, message) => {
            eprintln!("{class}: {message}");
            ScriptResult { items, rc: 2 }
        }
        ScriptError::Usage(message) => {
            eprintln!("{message}");
            ScriptResult { items, rc: 1 }
        }
    }
}

fn finish_with_readback(root: &str, output: &str, mut items: Vec<String>, rc: i32) -> Result<ScriptResult, ScriptError> {
    if rc == 0 && !output.is_empty() {
        let rels = super::walk_rel_files(root, output);
        let readback = super::read_rel_files(root, &rels)?;
        items.extend(readback);
    }
    Ok(ScriptResult { items, rc })
}

// ---------------------------------------------------------------------------
// cj-journey (cdp_journey_script.py)
// ---------------------------------------------------------------------------

pub fn run_cj(args: &[String]) -> Result<ScriptResult, ScriptError> {
    need(args, 2, "cj-journey <seed-json> <opts-json>")?;
    let (root, _seed, opts) = read_seed_and_opts(args, "cj")?;
    let mode = seam_mode_from_opts(&opts);
    let input = py_str(opts.get("input").unwrap_or(&Value::Null));
    let output = py_str(opts.get("output").unwrap_or(&Value::Null));
    let model = match opts.get("model") {
        Some(Value::String(s)) => s.clone(),
        _ => "gpt-4o".to_string(),
    };
    let number_of_testcase = match opts.get("number_of_testcase") {
        Some(n @ Value::Number(_)) => py_str(n),
        _ => "10".to_string(),
    };
    let mut items: Vec<String> = Vec::new();

    // 1) isfile gate -> stdout error + sys.exit(1)
    let input_path = py_join(&root, &input);
    if !std::fs::metadata(&input_path).map(|m| m.is_file()).unwrap_or(false) {
        items.push(format!("Error: {input} does not exist."));
        return Ok(ScriptResult { items, rc: 1 });
    }
    let text = std::fs::read_to_string(&input_path).map_err(|e| super::py_os_error_for(&e, &input_path))?;
    let journey = crate::utils::py_json::parse(&text)
        .map_err(|err| exit1(format!("json.decoder.JSONDecodeError: {}", crate::utils::py_json::decode_error_text(&err, &text))))?;
    let prompt_instructions = CJ_TEMPLATE.replace("{number_of_testcase}", &number_of_testcase);
    let journey_dump = super::jsonfmt::dump_indent(&journey, true, false);
    let final_prompt = format!("{prompt_instructions}\n\nUI Specification:\n{journey_dump}");
    let api_key = std::env::var("OPENAI_API_KEY").unwrap_or_default();
    if api_key.is_empty() {
        items.push("Error: OPENAI_API_KEY environment variable not set.".to_string());
        return Ok(ScriptResult { items, rc: 1 });
    }
    match generate_test_cases(&final_prompt, &model, &mode) {
        Err(exc_text) => {
            items.push(format!("Error during OpenAI generation: {exc_text}"));
            Ok(ScriptResult { items, rc: 1 })
        }
        Ok((resp_line, response)) => {
            let resp_item = resp_line.strip_suffix('\n').unwrap_or(resp_line.as_str()).to_string();
            items.push(resp_item);
            let response_text = response.trim().to_string();
            let parts: Vec<&str> = response_text.split("@@@@").collect();
            let feature_text = parts.first().copied().unwrap_or("");
            let test_data = if parts.len() > 1 { parts[1] } else { "" };
            let gherkin_features = split_features(feature_text);
            ensure_output_folder(&output, &root)?;
            write_feature_files(&gherkin_features, &output, &root)?;
            items.push(format!("Wrote feature file(s) to {output}"));
            if !test_data.is_empty() {
                let cleaned = clean_test_data(test_data);
                let rel = py_join(&output, "test_data.txt");
                let path = py_join(&root, &rel);
                std::fs::write(&path, &cleaned).map_err(|e| super::py_os_error_for(&e, &path))?;
                items.push(format!("Wrote test data file to {rel}"));
            }
            finish_with_readback(&root, &output, items, 0)
        }
    }
}

// ---------------------------------------------------------------------------
// gf-functional (generate_api_functional_gherkin_test.py)
// ---------------------------------------------------------------------------

pub fn run_gf(args: &[String]) -> Result<ScriptResult, ScriptError> {
    need(args, 2, "gf-functional <seed-json> <opts-json>")?;
    let (root, _seed, opts) = read_seed_and_opts(args, "gf")?;
    let mode = seam_mode_from_opts(&opts);
    let inputs: Vec<String> = match opts.get("input") {
        Some(Value::Array(items)) => items.iter().map(py_str).collect(),
        _ => Vec::new(),
    };
    let output = py_str(opts.get("output").unwrap_or(&Value::Null));
    let model = match opts.get("model") {
        Some(Value::String(s)) => s.clone(),
        _ => "o1-preview".to_string(),
    };
    let number_of_testcase = match opts.get("number_of_testcase") {
        Some(n @ Value::Number(_)) => py_str(n),
        _ => "100".to_string(),
    };
    let mut items: Vec<String> = Vec::new();

    let api_key = std::env::var("OPENAI_API_KEY").unwrap_or_default();
    if api_key.is_empty() {
        items.push("Error: OPENAI_API_KEY environment variable not set.".to_string());
        return Ok(ScriptResult { items, rc: 1 });
    }
    ensure_output_folder(&output, &root)?;
    for file_path in &inputs {
        items.push(format!("Processing file: {file_path}"));
        let path = py_join(&root, file_path);
        let content = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) => {
                let err = uncaught(super::py_os_error_for(&e, &path));
                return Ok(exit_result(items, err));
            }
        };
        let p2 = GF_P2.replace("{number_of_testcase}", &number_of_testcase);
        let prompt = format!("{p2}\n\nOpenAPI Specification:\n{content}");
        match generate_test_cases(&prompt, &model, &mode) {
            Err(exc_text) => {
                // Log generation failure into items and continue processing remaining files.
                items.push(format!("Error generating test cases for {file_path}: {exc_text}"));
                continue;
            }
            Ok((resp_line, test_cases)) => {
                let resp_item = resp_line.strip_suffix('\n').unwrap_or(resp_line.as_str()).to_string();
            items.push(resp_item);
                let features = split_features(&test_cases);
                let base_name = py_splitext_basename(file_path);
                let subfolder = py_join(&output, &base_name);
                write_feature_files(&features, &subfolder, &root)?;
                items.push(format!("Generated {} feature files in {subfolder}", features.len()));
            }
        }
    }
    finish_with_readback(&root, &output, items, 0)
}

// ---------------------------------------------------------------------------
// prepare_prompt builds the spec section from the literal "" (L47), so the
// prompt never contains the spec contents.
// ---------------------------------------------------------------------------

fn gs_prepare_prompt(file_paths: &[String]) -> String {
    let mut prompt = String::from(
        "Analyse the provided OpenAPI specifications to generate detailed Gherkin security test cases. \
         Focus on the following topics for https://warangler.in:\n",
    );
    for (topic, description) in gs_topics() {
        prompt.push_str(&format!("- {topic}: {description}\n"));
    }
    prompt.push_str("\nOpenAPI Specifications:\n");
    for file_path in file_paths {
        prompt.push_str(&format!("Specification from {file_path}:\n"));
        let spec_content = "";
        prompt.push_str(&format!("{spec_content}\n\n"));
    }
    prompt.push_str(GS_TAIL);
    prompt
}

/// Topics dictionary in upstream insertion order (18 entries).
fn gs_topics() -> Vec<(String, String)> {
    let raw = include_str!("templates/gs_topics.json");
    match crate::utils::py_json::parse(raw) {
        Ok(Value::Array(items)) => items
            .iter()
            .filter_map(|v| match v {
                Value::Array(pair) if pair.len() == 2 => {
                    Some((py_str(&pair[0]), py_str(&pair[1])))
                }
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

pub fn run_gs(args: &[String]) -> Result<ScriptResult, ScriptError> {
    need(args, 2, "gs-security <seed-json> <opts-json>")?;
    let (root, _seed, opts) = read_seed_and_opts(args, "gs")?;
    let mode = seam_mode_from_opts(&opts);
    let inputs: Vec<String> = match opts.get("input") {
        Some(Value::Array(items)) => items.iter().map(py_str).collect(),
        _ => Vec::new(),
    };
    let output = py_str(opts.get("output").unwrap_or(&Value::Null));
    let model = match opts.get("model") {
        Some(Value::String(s)) => s.clone(),
        _ => "gpt-4o".to_string(),
    };
    let mut items: Vec<String> = Vec::new();

    let api_key = std::env::var("OPENAI_API_KEY").unwrap_or_default();
    if api_key.is_empty() {
        items.push("Error: OPENAI_API_KEY environment variable not set.".to_string());
        return Ok(ScriptResult { items, rc: 1 });
    }
    ensure_output_folder(&output, &root)?;
    for file_path in &inputs {
        let outcome = (|| -> Result<(), String> {
            let prompt = gs_prepare_prompt(&inputs);
            let (_resp_prefix, test_cases) = generate_test_cases(&prompt, &model, &mode)?;
            let features = split_features(&test_cases);
            let base_name = py_splitext_basename(file_path);
            let subfolder = py_join(&output, &base_name);
            write_feature_files(&features, &subfolder, &root).map_err(dom_to_string)?;
            Ok(())
        })();
        if let Err(exc_text) = outcome {
            items.push(format!("Error generating test cases: {exc_text}"));
            return Ok(ScriptResult { items, rc: 1 });
        }
    }
    // no success print at all (upstream)
    finish_with_readback(&root, &output, items, 0)
}

fn dom_to_string(err: ScriptError) -> String {
    match err {
        ScriptError::Domain(_, message) => message,
        ScriptError::Exit(_, message) => message,
        ScriptError::Usage(message) => message,
    }
}

// ---------------------------------------------------------------------------
// vm-migrate (vir_migration_script.py)
// ---------------------------------------------------------------------------

/// `generate_ui_spec_from_virtuoso` — raw GUESS values (NO clue JSON parse,
/// unlike json_clearner), per-line `\n`, plus a blank line after each scenario
/// and each feature.
fn generate_ui_spec_from_virtuoso(data: &Value) -> String {
    let mut lines: Vec<String> = Vec::new();
    let journeys = match data.get("journeys") {
        Some(Value::Array(items)) => items.clone(),
        _ => Vec::new(),
    };
    for (fi, feature) in journeys.iter().enumerate() {
        let feature_idx = fi + 1;
        let feature_title = vm_field(feature, "title", "Untitled Feature");
        lines.push(format!("=== FEATURE #{feature_idx}: {feature_title} ===\n"));
        let scenarios = match feature.get("cases") {
            Some(Value::Array(items)) => items.clone(),
            _ => Vec::new(),
        };
        for (si, scenario_obj) in scenarios.iter().enumerate() {
            let scenario_idx = si + 1;
            let scenario_title = vm_field(scenario_obj, "title", "Untitled Scenario");
            lines.push(format!("  -> Scenario #{scenario_idx}: {scenario_title}\n"));
            let steps = match scenario_obj.get("steps") {
                Some(Value::Array(items)) => items.clone(),
                _ => Vec::new(),
            };
            for (sti, step) in steps.iter().enumerate() {
                let step_idx = sti + 1;
                let action = vm_field(step, "action", "");
                let value = vm_field(step, "value", "");
                let expression = vm_field(step, "expression", "");
                let optional = match step.get("optional") {
                    Some(v) => vm_truthy(v),
                    None => false,
                };
                let optional_str = if optional { "(Optional)" } else { "" };
                let target = step.get("target").cloned().unwrap_or(Value::Null);
                let target_text = vm_field(&target, "text", "");
                let mut guess_clues: Vec<String> = Vec::new();
                if let Some(Value::Array(selectors)) = target.get("selectors") {
                    for sel in selectors {
                        if matches!(sel.get("type"), Some(Value::String(s)) if s == "GUESS") {
                            match sel.get("value") {
                                Some(Value::String(raw)) => guess_clues.push(raw.clone()),
                                Some(Value::Null) | None => guess_clues.push(String::new()),
                                Some(other) => guess_clues.push(py_str(other)),
                            }
                        }
                    }
                }
                lines.push(format!("    Step {step_idx} {optional_str}\n"));
                lines.push(format!("      Action     : {action}\n"));
                if vm_truthy_raw(step.get("value")) {
                    lines.push(format!("      Value      : {value}\n"));
                }
                if vm_truthy_raw(step.get("expression")) {
                    lines.push(format!("      Expression : {expression}\n"));
                }
                if vm_truthy_raw(target.get("text")) {
                    lines.push(format!("      TargetText : {target_text}\n"));
                }
                if !guess_clues.is_empty() {
                    lines.push("      Guess Clues:\n".to_string());
                    for clue in guess_clues {
                        lines.push(format!("         - {clue}\n"));
                    }
                }
            }
            lines.push("\n".to_string()); // blank line after scenario
        }
        lines.push("\n".to_string()); // blank line after feature
    }
    lines.join("")
}

fn vm_field(v: &Value, key: &str, default: &str) -> String {
    match v {
        Value::Object(m) => match m.get(key) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) => "None".to_string(),
            Some(other) => py_str(other),
            None => default.to_string(),
        },
        _ => default.to_string(),
    }
}

fn vm_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn vm_truthy_raw(v: Option<&Value>) -> bool {
    v.map(vm_truthy).unwrap_or(false)
}

fn count_scenarios_in_ui_spec(ui_spec: &str) -> usize {
    ui_spec
        .split('\n')
        .filter(|line| line.trim().to_lowercase().starts_with("-> scenario"))
        .count()
}

pub fn run_vm(args: &[String]) -> Result<ScriptResult, ScriptError> {
    need(args, 2, "vm-migrate <seed-json> <opts-json>")?;
    let (root, _seed, opts) = read_seed_and_opts(args, "vm")?;
    let mode = seam_mode_from_opts(&opts);
    let input = py_str(opts.get("input").unwrap_or(&Value::Null));
    let output = py_str(opts.get("output").unwrap_or(&Value::Null));
    let model = match opts.get("model") {
        Some(Value::String(s)) => s.clone(),
        _ => "o1-preview".to_string(),
    };
    let mut items: Vec<String> = Vec::new();

    let input_path = py_join(&root, &input);
    if !std::fs::metadata(&input_path).map(|m| m.is_file()).unwrap_or(false) {
        items.push(format!("Error: {input} does not exist."));
        return Ok(ScriptResult { items, rc: 1 });
    }
    let text = std::fs::read_to_string(&input_path).map_err(|e| super::py_os_error_for(&e, &input_path))?;
    let virtuoso = crate::utils::py_json::parse(&text)
        .map_err(|err| exit1(format!("json.decoder.JSONDecodeError: {}", crate::utils::py_json::decode_error_text(&err, &text))))?;

    let ui_spec = generate_ui_spec_from_virtuoso(&virtuoso);
    items.push("===== Generated UI Spec =====".to_string());
    items.push(ui_spec.clone());
    let scenario_count = count_scenarios_in_ui_spec(&ui_spec);
    items.push(format!("Found {scenario_count} scenario(s)."));

    let prompt_instructions = VM_TEMPLATE.replace("{number_of_testcase}", &scenario_count.to_string());
    let final_prompt = format!("{prompt_instructions}\n\nUI Specification:\n{ui_spec}");
    let api_key = std::env::var("OPENAI_API_KEY").unwrap_or_default();
    if api_key.is_empty() {
        items.push("Error: OPENAI_API_KEY environment variable not set.".to_string());
        return Ok(ScriptResult { items, rc: 1 });
    }
    match generate_test_cases(&final_prompt, &model, &mode) {
        Err(exc_text) => {
            items.push(format!("Error during OpenAI generation: {exc_text}"));
            Ok(ScriptResult { items, rc: 1 })
        }
        Ok((resp_line, response)) => {
            let resp_item = resp_line.strip_suffix('\n').unwrap_or(resp_line.as_str()).to_string();
            items.push(resp_item);
            let response_text = response.trim().to_string();
            let gherkin_features = split_features(&response_text);
            ensure_output_folder(&output, &root)?;
            write_feature_files(&gherkin_features, &output, &root)?;
            items.push(format!("Wrote {} feature file(s) to {output}", gherkin_features.len()));
            finish_with_readback(&root, &output, items, 0)
        }
    }
}

fn py_splitext_basename(file_path: &str) -> String {
    let base = match file_path.rfind('/') {
        Some(idx) => &file_path[idx + 1..],
        None => file_path,
    };
    match base.rfind('.') {
        Some(idx) if idx > 0 => base[..idx].to_string(),
        _ => base.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn split_features_cuts_before_feature_lines() {
        let resp = "Feature: A\n    Given x\nFeature: B\n    Given y\n";
        assert_eq!(split_features(resp), vec!["Feature: A\n    Given x", "Feature: B\n    Given y"]);
        // A stray tail without any `Feature:` line still forms one stripped block.
        assert_eq!(split_features("no features here"), vec!["no features here"]);
    }

    #[test]
    fn clean_test_data_strips_fences() {
        assert_eq!(clean_test_data("```plaintext\nPARAM_USER: myUser\n```\n"), "PARAM_USER: myUser");
    }

    #[test]
    fn ui_spec_uses_raw_guess_and_blank_lines() {
        let data = json!({"journeys": [{"title": "T", "cases": [{"title": "S", "steps": [
            {"action": "click", "target": {"text": "B", "selectors": [{"type": "GUESS", "value": "{\"clue\": \"buy\"}"}]}}
        ]}]}]});
        let spec = generate_ui_spec_from_virtuoso(&data);
        assert_eq!(spec, "=== FEATURE #1: T ===\n  -> Scenario #1: S\n    Step 1 \n      Action     : click\n      TargetText : B\n      Guess Clues:\n         - {\"clue\": \"buy\"}\n\n\n");
        assert_eq!(count_scenarios_in_ui_spec(&spec), 1);
    }
}
