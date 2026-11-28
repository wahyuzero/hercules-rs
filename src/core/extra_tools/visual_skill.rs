
use serde_json::{Map, Value};

use crate::core::extra_tools::browser_assist_tools::{
    capture_or_error_internal, error_dict_value, slug_with_timestamp, ScreenshotSource,
    ToolOutput,
};
use crate::config::get_global_conf;
use crate::utils::py_json;

pub trait VisualAgentFactory {
    fn create(&mut self) -> Result<Box<dyn VisualAgent>, FactoryError>;
}

/// Factory-level raise (class + message, e.g. the missing-API-key ValueError).
#[derive(Debug, Clone)]
pub struct FactoryError {
    pub class: String,
    pub message: String,
}

pub trait VisualAgent {
    fn invoke(&mut self, prompt: &str) -> Result<String, String>;
}

/// Fixed offline agent response payload for success scenarios.
pub const COMPARE_AGENT_CONTENT: &str = "MATCHING-UI-RESULT";
pub const VALIDATE_AGENT_CONTENT: &str = "FEATURES-CONFIRMED";

/// Comparison prompt template used by visual skill comparison checks.
pub const COMPARISON_PROMPT_TEMPLATE: &str = "Compare these two images in detail:\n        1. Reference Image:\n        <img {reference}>\n        2. Current Screenshot:\n        <img {screenshot}>\n        \n        Please analyze and describe:\n        1. Visual similarities and differences\n        2. Layout differences\n        3. Any missing or extra elements\n        4. Color or styling differences\n        5. Whether they can be considered visually equivalent\n        \n        Be specific and detailed in your comparison.\n        If images are not similar with minimal differences then return that comparioson failed with results.\n        ";

/// `comparison_prompt.format(reference=..., screenshot=...)` — only the two
/// named placeholders occur upstream.
pub fn build_comparison_prompt(reference_image_path: &str, screenshot_file: &str) -> String {
    COMPARISON_PROMPT_TEMPLATE
        .replace("{reference}", reference_image_path)
        .replace("{screenshot}", screenshot_file)
}

/// The upstream validation prompt (L198-210, f-string).
pub fn build_validation_prompt(feature_description: &str, screenshot_file: &str) -> String {
    format!(
        "Analyze this image and validate the following features/items:\n        {feature_description}\n\n        Image to analyze:\n        <img {screenshot_file}>\n        \n        Please provide:\n        1. Whether each requested feature/item is present\n        2. Location and appearance details of found items\n        3. Any missing features\n        4. Confidence level in your findings\n        \n        Be specific and detailed in your analysis."
    )
}

/// `json.dump(data, ensure_ascii=False, indent=2)` (upstream
/// `_write_comparison_to_file`): strings escape like Python json (control
/// chars as \uXXXX etc.), non-ASCII stays literal; separators are ", " / ": ".
pub fn dump_indent_2(v: &Value) -> String {
    let mut out = String::new();
    write_indent(&mut out, v, 0);
    out
}

fn write_indent(out: &mut String, v: &Value, depth: usize) {
    match v {
        Value::Object(m) => {
            if m.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push_str("{\n");
            for (i, (k, val)) in m.iter().enumerate() {
                push_indent(out, depth + 1);
                out.push_str(&py_json_string(k));
                out.push_str(": ");
                write_indent(out, val, depth + 1);
                if i + 1 < m.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            push_indent(out, depth);
            out.push('}');
        }
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push_str("[\n");
            for (i, item) in items.iter().enumerate() {
                push_indent(out, depth + 1);
                write_indent(out, item, depth + 1);
                if i + 1 < items.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            push_indent(out, depth);
            out.push(']');
        }
        Value::String(s) => out.push_str(&py_json_string(s)),
        other => out.push_str(&py_json::dump(other)),
    }
}

fn push_indent(out: &mut String, depth: usize) {
    for _ in 0..depth {
        out.push_str("  ");
    }
}

/// Python `json.dumps` string escaping with `ensure_ascii=False`.
fn py_json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `_write_comparison_to_file` — best-effort write; ALL failures are swallowed
/// (upstream logs `logger.error` and keeps the success return).
fn write_comparison_to_file(data: &Value, filepath: &str) {
    let payload = dump_indent_2(data);
    let _ = std::fs::write(filepath, payload);
}

pub fn compare_visual_screenshot(
    reference_image_path: &str,
    comparison_title: &str,
    now_unix: i64,
    screens: &mut dyn ScreenshotSource,
    factory: &mut dyn VisualAgentFactory,
) -> ToolOutput {
    let mut agent = match factory.create() {
        Ok(a) => a,
        Err(e) => return ToolOutput::Raise(e.class, e.message),
    };
    // Whole remainder is inside the upstream try/except -> error dicts.
    let inner = (|| -> Result<ToolOutput, String> {
        if !std::fs::metadata(reference_image_path).is_ok() {
            return Ok(ToolOutput::ErrorDict(format!(
                "Reference image not found: {reference_image_path}"
            )));
        }
        let stream = match capture_or_error_internal(screens, "comparison_screenshot") {
            Some(s) => s,
            None => {
                return Ok(ToolOutput::ErrorDict(
                    "Failed to capture current browser view".to_string(),
                ))
            }
        };
        let proof_path = proof_path_or_dot()?;
        let comparisons_dir = super::browser_assist_tools::py_join(&proof_path, "visual_comparisons");
        if let Err(e) = std::fs::create_dir_all(&comparisons_dir) {
            return Err(io_error_text(&e, &comparisons_dir));
        }
        let base_filename = slug_with_timestamp(comparison_title, now_unix);
        let comparison_file = super::browser_assist_tools::py_join(&comparisons_dir, &format!("{base_filename}.json"));
        let screenshot_file =
            super::browser_assist_tools::py_join(&comparisons_dir, &format!("{base_filename}_current.png"));
        if let Err(e) = std::fs::write(&screenshot_file, &stream) {
            return Err(io_error_text(&e, &screenshot_file));
        }

        // L104-110: comparison_data dict in Python insertion order.
        let mut comparison_data = Map::new();
        comparison_data.insert("title".to_string(), Value::String(comparison_title.to_string()));
        comparison_data.insert("timestamp".to_string(), Value::from(now_unix));
        comparison_data
            .insert("reference_image".to_string(), Value::String(reference_image_path.to_string()));
        comparison_data
            .insert("current_screenshot".to_string(), Value::String(screenshot_file.clone()));
        comparison_data.insert("screenshot_taken".to_string(), Value::from(now_unix));

        let message = build_comparison_prompt(reference_image_path, &screenshot_file);
        let last_message = match agent.invoke(&message) {
            Ok(s) => s,
            Err(e) => return Ok(ToolOutput::ErrorDict(e)),
        };
        if last_message.is_empty() {
            let error_msg = "No response received from image comparison agent";
            comparison_data.insert("status".to_string(), Value::String("error".to_string()));
            comparison_data.insert("error".to_string(), Value::String(error_msg.to_string()));
            write_comparison_to_file(&Value::Object(comparison_data), &comparison_file);
            return Ok(ToolOutput::ErrorDict(error_msg.to_string()));
        }
        comparison_data.insert("status".to_string(), Value::String("success".to_string()));
        comparison_data
            .insert("comparison_results".to_string(), Value::String(last_message.clone()));
        write_comparison_to_file(&Value::Object(comparison_data), &comparison_file);
        Ok(ToolOutput::Text(format!(
            "Comparison saved to {comparison_file}\nCurrent screenshot saved to {screenshot_file}\n\nResults:\n{last_message}"
        )))
    })();
    match inner {
        Ok(out) => out,
        // L131-135: `except Exception as e: return {"error": str(e)}`.
        Err(e) => ToolOutput::ErrorDict(e),
    }
}

pub fn validate_visual_feature(
    feature_description: &str,
    search_title: &str,
    now_unix: i64,
    screens: &mut dyn ScreenshotSource,
    factory: &mut dyn VisualAgentFactory,
) -> ToolOutput {
    let mut agent = match factory.create() {
        Ok(a) => a,
        Err(e) => return ToolOutput::Raise(e.class, e.message),
    };
    let inner = (|| -> Result<ToolOutput, String> {
        let stream = match capture_or_error_internal(screens, "feature_validation") {
            Some(s) => s,
            None => {
                return Ok(ToolOutput::ErrorDict(
                    "Failed to capture current browser view".to_string(),
                ))
            }
        };
        let proof_path = proof_path_or_dot()?;
        let validation_dir = super::browser_assist_tools::py_join(&proof_path, "visual_validations");
        if let Err(e) = std::fs::create_dir_all(&validation_dir) {
            return Err(io_error_text(&e, &validation_dir));
        }
        let base_filename = slug_with_timestamp(search_title, now_unix);
        let validation_file = super::browser_assist_tools::py_join(&validation_dir, &format!("{base_filename}.json"));
        let screenshot_file = super::browser_assist_tools::py_join(&validation_dir, &format!("{base_filename}.png"));
        if let Err(e) = std::fs::write(&screenshot_file, &stream) {
            return Err(io_error_text(&e, &screenshot_file));
        }

        let validation_prompt = build_validation_prompt(feature_description, &screenshot_file);
        let last_message = match agent.invoke(&validation_prompt) {
            Ok(s) => s,
            Err(e) => return Ok(ToolOutput::ErrorDict(e)),
        };
        if last_message.is_empty() {
            let error_msg = "No response received from image analysis agent";
            // Upstream empty-branch dict: NO search_title key (5 keys only).
            let mut validation_data = Map::new();
            validation_data.insert("timestamp".to_string(), Value::from(now_unix));
            validation_data.insert(
                "feature_description".to_string(),
                Value::String(feature_description.to_string()),
            );
            validation_data.insert("screenshot".to_string(), Value::String(screenshot_file.clone()));
            validation_data.insert("status".to_string(), Value::String("error".to_string()));
            validation_data.insert("error".to_string(), Value::String(error_msg.to_string()));
            write_comparison_to_file(&Value::Object(validation_data), &validation_file);
            return Ok(ToolOutput::ErrorDict(error_msg.to_string()));
        }
        let mut validation_data = Map::new();
        validation_data.insert("search_title".to_string(), Value::String(search_title.to_string()));
        validation_data.insert("timestamp".to_string(), Value::from(now_unix));
        validation_data.insert(
            "feature_description".to_string(),
            Value::String(feature_description.to_string()),
        );
        validation_data.insert("screenshot".to_string(), Value::String(screenshot_file.clone()));
        validation_data.insert("status".to_string(), Value::String("success".to_string()));
        validation_data
            .insert("validation_results".to_string(), Value::String(last_message.clone()));
        write_comparison_to_file(&Value::Object(validation_data), &validation_file);
        Ok(ToolOutput::Text(format!(
            "Feature validation saved to {validation_file}\nScreenshot saved to {screenshot_file}\n\nResults:\n{last_message}"
        )))
    })();
    match inner {
        Ok(out) => out,
        Err(e) => ToolOutput::ErrorDict(e),
    }
}

/// `get_global_conf().get_proof_path() or "."` (proof-path helper shared with
/// browser_assist_tools; ConfigError -> the `str(e)` dict path).
fn proof_path_or_dot() -> Result<String, String> {
    let conf = get_global_conf();
    let mut guard = conf.lock().unwrap_or_else(|p| p.into_inner());
    match guard.get_proof_path(None) {
        Ok(p) => Ok(if p.is_empty() { ".".to_string() } else { p }),
        Err(e) => Err(format!("{}: {}", e.class(), e.message())),
    }
}

fn io_error_text(err: &std::io::Error, path: &str) -> String {
    match err.raw_os_error() {
        Some(code) => {
            let full = err.to_string();
            let text = full.split(" (os error").next().unwrap_or(&full).to_string();
            format!("[Errno {code}] {text}: '{path}'")
        }
        None => err.to_string(),
    }
}

pub fn error_dict(message: &str) -> Value {
    error_dict_value(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::extra_tools::browser_assist_tools::OfflineScreens;

    struct OkFactory;
    impl VisualAgentFactory for OkFactory {
        fn create(&mut self) -> Result<Box<dyn VisualAgent>, FactoryError> {
            Ok(Box::new(ConstAgent(COMPARE_AGENT_CONTENT.to_string())))
        }
    }
    struct ConstAgent(String);
    impl VisualAgent for ConstAgent {
        fn invoke(&mut self, _prompt: &str) -> Result<String, String> {
            Ok(self.0.clone())
        }
    }

    #[test]
    fn comparison_prompt_template_is_byte_exact() {
        let p = build_comparison_prompt("/ref.png", "/shot.png");
        assert!(p.starts_with("Compare these two images in detail:\n        1. Reference Image:\n        <img /ref.png>\n"));
        assert!(p.contains("<img /shot.png>"));
        assert!(p.contains("return that comparioson failed with results."));
        assert!(p.ends_with("results.\n        "));
    }

    #[test]
    fn validation_prompt_shape_matches_upstream() {
        let p = build_validation_prompt("Login button", "/s.png");
        assert!(p.starts_with("Analyze this image and validate the following features/items:\n        Login button\n\n        Image to analyze:\n        <img /s.png>\n"));
        assert!(p.ends_with("Be specific and detailed in your analysis."));
    }

    #[test]
    fn indent2_serializer_matches_json_dump() {
        let mut m = Map::new();
        m.insert("b".to_string(), Value::from(1234567890i64));
        m.insert("s".to_string(), Value::String("héllo \"q\"\n".to_string()));
        m.insert("nested".to_string(), serde_json::json!({"x": 1, "arr": []}));
        let out = dump_indent_2(&Value::Object(m));
        assert_eq!(
            out,
            "{\n  \"b\": 1234567890,\n  \"s\": \"héllo \\\"q\\\"\\n\",\n  \"nested\": {\n    \"x\": 1,\n    \"arr\": []\n  }\n}"
        );
    }

    #[test]
    fn factory_error_is_raise_and_missing_ref_is_error_dict() {
        struct BoomFactory;
        impl VisualAgentFactory for BoomFactory {
            fn create(&mut self) -> Result<Box<dyn VisualAgent>, FactoryError> {
                Err(FactoryError {
                    class: "ValueError".to_string(),
                    message: "LLM API key is missing. Set MODEL_API_KEY or model_api_key in config.".to_string(),
                })
            }
        }
        let mut screens = OfflineScreens { stream: Some(b"x".to_vec()) };
        let out = compare_visual_screenshot("/tmp/probe_ref.png", "t", 1234567890, &mut screens, &mut BoomFactory);
        assert_eq!(
            out.render(),
            "ValueError: LLM API key is missing. Set MODEL_API_KEY or model_api_key in config."
        );
        // Missing reference fires BEFORE the agent invoke but AFTER the factory.
        let mut screens = OfflineScreens { stream: Some(b"x".to_vec()) };
        let mut factory = OkFactory;
        let out = compare_visual_screenshot("/nonexistent/ref.png", "t", 1234567890, &mut screens, &mut factory);
        assert_eq!(
            out.render(),
            "{\"error\":\"Reference image not found: /nonexistent/ref.png\"}"
        );
        // Existing reference + no stream -> the capture error dict.
        let existing = std::env::temp_dir().join("herc_mobile_extra_probe_ref.png");
        let _ = std::fs::write(&existing, b"png");
        let mut screens = OfflineScreens { stream: None };
        let out = compare_visual_screenshot(
            &existing.to_string_lossy(),
            "t",
            1234567890,
            &mut screens,
            &mut factory,
        );
        assert_eq!(
            out.render(),
            "{\"error\":\"Failed to capture current browser view\"}"
        );
    }
}
