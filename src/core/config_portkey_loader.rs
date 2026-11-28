#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/core/config_portkey_loader.py`.
//!
//! Transforms standard LLM configs into Portkey-enabled configurations.
//!
//! Live-service exclusions (documented):
//! * `portkey_ai.createHeaders(api_key=..., provider=...)` — the SDK helper
//!   builds the `x-portkey-*` header mapping; this port reproduces the two
//!   contract headers (`x-portkey-api-key`, `x-portkey-provider`) locally.
//! * `PORTKEY_GATEWAY_URL` — upstream constant
//!   `"https://gateway.portkey.io/v1"`, reproduced verbatim.
//! * `json.dumps(portkey_options)` — Python `json.dumps` default formatting
//!   (`", "` / `": "` separators, `ensure_ascii=True`) is reproduced by
//!   [`py_json_dumps`] because the exact header string is observable.

use std::fmt;

use serde_json::{json, Value};

use crate::config::{py_str_value, py_truthy, ConfigDict};

/// Upstream `PORTKEY_GATEWAY_URL`.
pub const PORTKEY_GATEWAY_URL: &str = "https://gateway.portkey.io/v1";

#[derive(Debug, Clone)]
pub struct PortkeyLoaderError {
    class: &'static str,
    message: String,
}

impl PortkeyLoaderError {
    pub fn class(&self) -> &'static str {
        self.class
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for PortkeyLoaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

fn attribute_error(value: &Value, attr: &str) -> PortkeyLoaderError {
    PortkeyLoaderError {
        class: "AttributeError",
        message: format!(
            "'{}' object has no attribute '{}'",
            crate::config::py_type_name(value),
            attr
        ),
    }
}

/// Python `json.dumps(obj)` with default separators/`ensure_ascii=True`.
pub fn py_json_dumps(v: &Value) -> String {
    let mut out = String::new();
    py_json_dumps_into(v, &mut out);
    out
}

fn py_json_dumps_into(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => out.push_str(&py_json_str(s)),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                py_json_dumps_into(item, out);
            }
            out.push(']');
        }
        Value::Object(obj) => {
            out.push('{');
            for (i, (k, val)) in obj.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&py_json_str(k));
                out.push_str(": ");
                py_json_dumps_into(val, out);
            }
            out.push('}');
        }
    }
}

/// Python `json.dumps` string escaping with `ensure_ascii=True`.
fn py_json_str(s: &str) -> String {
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
            c if (c as u32) > 0x7e => {
                let cp = c as u32;
                if cp <= 0xffff {
                    out.push_str(&format!("\\u{:04x}", cp));
                } else {
                    let adjusted = cp - 0x10000;
                    let high = 0xd800 + (adjusted >> 10);
                    let low = 0xdc00 + (adjusted & 0x3ff);
                    out.push_str(&format!("\\u{:04x}\\u{:04x}", high, low));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Port of `portkey_ai.createHeaders(api_key=..., provider=...)` — the two
/// contract `x-portkey-*` headers (documented SDK adaptation).
fn create_headers(api_key: &str, provider: &str) -> ConfigDict {
    let mut headers = ConfigDict::new();
    headers.insert("x-portkey-api-key".to_string(), json!(api_key));
    headers.insert("x-portkey-provider".to_string(), json!(provider));
    headers
}

/// Handles Portkey-specific configuration and integration.
#[derive(Debug, Clone, Default)]
pub struct PortkeyConfigLoader {
    pub portkey_api_key: Option<String>,
}

impl PortkeyConfigLoader {
    /// Initialize the PortkeyConfigLoader.
    pub fn new() -> Self {
        Self { portkey_api_key: None }
    }

    /// Transform a base LLM config into a Portkey-enabled config.
    pub fn transform_config(
        &self,
        base_config: &ConfigDict,
        portkey_api_key: &str,
        portkey_config: Option<&ConfigDict>,
    ) -> Result<ConfigDict, PortkeyLoaderError> {
        // Extract the model configuration from the base config.
        let empty = ConfigDict::new();
        let model_config = match base_config.get("model_config_params") {
            Some(Value::Object(m)) => m,
            Some(other) => return Err(attribute_error(other, "get")),
            None => &empty,
        };

        // Determine the provider based on the model config.
        let provider = self.determine_provider(model_config)?;

        // Get the original model name and API key.
        let model = match model_config.get("model") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => String::new(),
            Some(other) => py_str_value(other),
        };
        let api_key = match model_config.get("api_key") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => String::new(),
            Some(other) => py_str_value(other),
        };

        // Create the basic headers for Portkey.
        let mut portkey_headers = create_headers(portkey_api_key, &provider);

        // If we have a strategy configuration, prepare it for Portkey.
        let mut portkey_options = ConfigDict::new();
        let mut has_options = false;

        if let Some(pk_cfg) = portkey_config {
            // Process routing strategy (fallback or loadbalance).
            if let Some(strategy) = pk_cfg.get("strategy") {
                let mut mode = ConfigDict::new();
                mode.insert("mode".to_string(), strategy.clone());
                portkey_options.insert("strategy".to_string(), Value::Object(mode));
                has_options = true;
            }

            // Process targets for routing if specified.
            if let Some(targets) = pk_cfg.get("targets") {
                if let Value::Array(list) = targets {
                    let prepared = self.prepare_targets(list, &model, &api_key)?;
                    portkey_options.insert("targets".to_string(), Value::Array(prepared));
                    has_options = true;
                }
            }

            // Process caching options.
            if let Some(cache) = pk_cfg.get("cache") {
                if py_truthy(cache) {
                    let mut cache_config = ConfigDict::new();
                    cache_config.insert("mode".to_string(), json!("semantic"));
                    if let Some(ttl) = pk_cfg.get("cache_ttl") {
                        cache_config.insert("ttl".to_string(), ttl.clone());
                    }
                    portkey_options.insert("cache".to_string(), Value::Object(cache_config));
                    has_options = true;
                }
            }

            // Process guardrails.
            if let Some(guardrails) = pk_cfg.get("guardrails") {
                portkey_options.insert("guardrails".to_string(), guardrails.clone());
                has_options = true;
            }

            // Process retry options.
            let mut retry_config = ConfigDict::new();
            if let Some(count) = pk_cfg.get("retry_count") {
                retry_config.insert("count".to_string(), count.clone());
            }
            if let Some(timeout) = pk_cfg.get("timeout") {
                retry_config.insert("timeout".to_string(), timeout.clone());
            }
            if !retry_config.is_empty() {
                portkey_options.insert("retry".to_string(), Value::Object(retry_config));
                has_options = true;
            }
        }

        // Include any Portkey options as virtual parameters in the headers.
        if has_options {
            portkey_headers.insert("x-portkey-config".to_string(), json!(py_json_dumps(&Value::Object(portkey_options))));
        }

        // Create Portkey-enabled config: keep original model config values
        // except those we're overriding, then set the Portkey URL, OpenAI API
        // signature and headers.
        let mut portkey_model_config = ConfigDict::new();
        for (k, v) in model_config {
            if k == "base_url" || k == "api_type" || k == "default_headers" {
                continue;
            }
            portkey_model_config.insert(k.clone(), v.clone());
        }
        portkey_model_config.insert("base_url".to_string(), json!(PORTKEY_GATEWAY_URL));
        portkey_model_config.insert("api_type".to_string(), json!("openai"));
        portkey_model_config.insert("default_headers".to_string(), Value::Object(portkey_headers));

        // Update the base config with Portkey settings.
        let mut transformed_config = base_config.clone();
        transformed_config.insert("model_config_params".to_string(), Value::Object(portkey_model_config));
        transformed_config.insert("is_portkey_enabled".to_string(), Value::Bool(true));

        crate::log_info!("Transformed configuration to use Portkey with provider: {}", provider);
        Ok(transformed_config)
    }

    /// Determine the appropriate provider based on model configuration.
    pub fn determine_provider(&self, model_config: &ConfigDict) -> Result<String, PortkeyLoaderError> {
        let api_type = match model_config.get("api_type") {
            Some(Value::String(s)) => s.to_lowercase(),
            Some(Value::Null) | None => String::new(),
            Some(other) => return Err(attribute_error(other, "lower")),
        };
        let model_name = match model_config.get("model") {
            Some(Value::String(s)) => s.to_lowercase(),
            Some(Value::Null) | None => String::new(),
            Some(other) => return Err(attribute_error(other, "lower")),
        };

        // Map API types to Portkey provider identifiers (upstream order).
        let provider_mapping: [(&str, &str); 10] = [
            ("azure", "azure-openai"),
            ("azure-openai", "azure-openai"),
            ("anthropic", "anthropic"),
            ("mistral", "mistral-ai"),
            ("groq", "groq"),
            ("ollama", "ollama"),
            ("google", "google-ai"),
            ("deepseek", "deepseek"),
            ("bedrock", "aws-bedrock"),
            ("cohere", "cohere"),
        ];

        // Check for specific API types (substring containment).
        for (api_key, provider) in provider_mapping {
            if api_type.contains(api_key) {
                return Ok(provider.to_string());
            }
        }

        // Fallback: check model name for clues if API type not matched.
        if ["claude", "haiku", "sonnet", "opus"].iter().any(|name| model_name.contains(name)) {
            return Ok("anthropic".to_string());
        } else if ["mixtral", "mistral", "codestral"].iter().any(|name| model_name.contains(name)) {
            return Ok("mistral-ai".to_string());
        } else if ["gemini", "palm"].iter().any(|name| model_name.contains(name)) {
            return Ok("google-ai".to_string());
        } else if ["llama", "phi"].iter().any(|name| model_name.contains(name)) {
            return Ok("ollama".to_string());
        } else if ["cohere", "command"].iter().any(|name| model_name.contains(name)) {
            return Ok("cohere".to_string());
        }

        // Default to OpenAI if nothing else matches.
        Ok("openai".to_string())
    }

    /// Prepare target configurations for Portkey routing.
    pub fn prepare_targets(
        &self,
        targets: &[Value],
        default_model: &str,
        default_api_key: &str,
    ) -> Result<Vec<Value>, PortkeyLoaderError> {
        let mut processed_targets = Vec::new();

        for target in targets {
            let obj = match target {
                Value::Object(map) => map,
                other => return Err(attribute_error(other, "copy")),
            };
            let mut processed_target = obj.clone();

            // Ensure provider is present.
            if !processed_target.contains_key("provider") {
                crate::log_warn!("Skipping target without provider: {}", py_json_dumps(target));
                continue;
            }

            // Add defaults if missing.
            if !processed_target.contains_key("api_key") && !default_api_key.is_empty() {
                processed_target.insert("api_key".to_string(), json!(default_api_key));
            }

            // Ensure we have an override_params with model if needed.
            match processed_target.get_mut("override_params") {
                None => {
                    if !default_model.is_empty() {
                        let mut op = ConfigDict::new();
                        op.insert("model".to_string(), json!(default_model));
                        processed_target.insert("override_params".to_string(), Value::Object(op));
                    }
                }
                Some(Value::Object(op)) => {
                    if !op.contains_key("model") && !default_model.is_empty() {
                        op.insert("model".to_string(), json!(default_model));
                    }
                }
                Some(other) => return Err(attribute_error(other, "get")),
            }

            // Set default weight if missing.
            if !processed_target.contains_key("weight") {
                processed_target.insert("weight".to_string(), json!(1));
            }

            processed_targets.push(Value::Object(processed_target));
        }

        Ok(processed_targets)
    }

    #[allow(dead_code)]
    pub(crate) fn add_portkey_features(
        &self,
        model_config: &mut ConfigDict,
        portkey_config: &ConfigDict,
    ) {
        if let Some(strategy) = portkey_config.get("strategy") {
            model_config.insert("strategy".to_string(), strategy.clone());
        }
        if let Some(cache) = portkey_config.get("cache") {
            model_config.insert("cache".to_string(), cache.clone());
        }
        if let Some(targets) = portkey_config.get("targets") {
            model_config.insert("targets".to_string(), targets.clone());
        }
        if let Some(guardrails) = portkey_config.get("guardrails") {
            model_config.insert("guardrails".to_string(), guardrails.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dumps_matches_python_defaults() {
        let mut obj = ConfigDict::new();
        obj.insert("b".to_string(), json!(1));
        obj.insert("a".to_string(), json!("x\"y"));
        obj.insert("list".to_string(), json!([true, null]));
        assert_eq!(
            py_json_dumps(&Value::Object(obj)),
            "{\"b\": 1, \"a\": \"x\\\"y\", \"list\": [true, null]}"
        );
        // ensure_ascii
        assert_eq!(py_json_dumps(&json!("héllo")), "\"h\\u00e9llo\"");
        // astral plane surrogate pair
        assert_eq!(py_json_dumps(&json!("\u{1F600}")), "\"\\ud83d\\ude00\"");
    }

    #[test]
    fn determine_provider_order_and_fallback() {
        let loader = PortkeyConfigLoader::new();
        let mut mc = ConfigDict::new();
        // "azure-openai" contains "azure" -> first mapping entry wins.
        mc.insert("api_type".to_string(), json!("azure-openai"));
        assert_eq!(loader.determine_provider(&mc).unwrap(), "azure-openai");
        mc.insert("api_type".to_string(), json!("unknown-type"));
        mc.insert("model".to_string(), json!("claude-3"));
        assert_eq!(loader.determine_provider(&mc).unwrap(), "anthropic");
        mc.insert("model".to_string(), json!("gpt-4o"));
        assert_eq!(loader.determine_provider(&mc).unwrap(), "openai");
    }

    #[test]
    fn transform_config_rewrites_model_params() {
        let loader = PortkeyConfigLoader::new();
        let mut model_cfg = ConfigDict::new();
        model_cfg.insert("model".to_string(), json!("gpt-4o"));
        model_cfg.insert("api_key".to_string(), json!("sk-x"));
        model_cfg.insert("base_url".to_string(), json!("https://api.openai.com/v1"));
        model_cfg.insert("api_type".to_string(), json!("openai"));
        let mut base = ConfigDict::new();
        base.insert("model_config_params".to_string(), Value::Object(model_cfg));

        let mut pk_cfg = ConfigDict::new();
        pk_cfg.insert("strategy".to_string(), json!("fallback"));

        let out = loader.transform_config(&base, "pk-key", Some(&pk_cfg)).unwrap();
        assert_eq!(out.get("is_portkey_enabled"), Some(&Value::Bool(true)));
        let mp = out.get("model_config_params").unwrap().as_object().unwrap();
        assert_eq!(mp.get("base_url").and_then(Value::as_str), Some(PORTKEY_GATEWAY_URL));
        assert_eq!(mp.get("api_type").and_then(Value::as_str), Some("openai"));
        assert!(mp.contains_key("default_headers"));
        let headers = mp.get("default_headers").unwrap().as_object().unwrap();
        assert_eq!(headers.get("x-portkey-api-key").and_then(Value::as_str), Some("pk-key"));
        assert_eq!(headers.get("x-portkey-provider").and_then(Value::as_str), Some("openai"));
        assert_eq!(
            headers.get("x-portkey-config").and_then(Value::as_str),
            Some("{\"strategy\": {\"mode\": \"fallback\"}}")
        );
    }

    #[test]
    fn prepare_targets_defaults_and_skips() {
        let loader = PortkeyConfigLoader::new();
        let targets = vec![
            json!({"provider": "openai"}),
            json!({"no_provider": true}),
            json!({"provider": "anthropic", "override_params": {"temperature": 1}}),
        ];
        let out = loader.prepare_targets(&targets, "gpt-4o", "sk").unwrap();
        assert_eq!(out.len(), 2);
        let first = out[0].as_object().unwrap();
        assert_eq!(first.get("api_key").and_then(Value::as_str), Some("sk"));
        assert_eq!(first.get("weight"), Some(&json!(1)));
        assert_eq!(first["override_params"]["model"], json!("gpt-4o"));
        let third = out[1].as_object().unwrap();
        // existing override_params without model gets the default model added
        assert_eq!(third["override_params"]["model"], json!("gpt-4o"));
        assert_eq!(third["override_params"]["temperature"], json!(1));
    }
}
