#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/core/config_env_loader.py`.
//!
//! Loads configuration from the global configuration manager, normalizes it
//! into per-agent config dicts and handles Portkey-specific env keys.
//!
//! Global-config access goes through `crate::config::read_global_view()`
//! (reentrant-safe when the caller already holds the global config mutex).

use std::fmt;

use serde_json::{json, Value};

use crate::config::{
    float_from_value, int_from_value, json_loads_py, py_lower_of, py_str_value, py_truthy,
    read_global_view, ConfigDict,
};
use crate::core::agent_config_types::{
    ENV_TO_LLM_PARAMS_MAPPING, ENV_TO_MODEL_CONFIG_MAPPING,
};

#[derive(Debug, Clone)]
pub struct ConfigEnvLoaderError {
    class: &'static str,
    message: String,
}

impl ConfigEnvLoaderError {
    pub fn class(&self) -> &'static str {
        self.class
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ConfigEnvLoaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

impl std::error::Error for ConfigEnvLoaderError {}

fn attribute_error(value: &Value, attr: &str) -> ConfigEnvLoaderError {
    ConfigEnvLoaderError {
        class: "AttributeError",
        message: format!(
            "'{}' object has no attribute '{}'",
            crate::config::py_type_name(value),
            attr
        ),
    }
}

impl From<crate::config::ConfigError> for ConfigEnvLoaderError {
    fn from(e: crate::config::ConfigError) -> Self {
        Self { class: e.class(), message: e.message().to_string() }
    }
}

/// Handles loading configuration from environment variables.
pub struct ConfigEnvLoader;

/// Mapping for Portkey-specific configuration keys (upstream class attr).
pub const KEY_MAPPING_ENV_PORTKEY: [(&str, &str); 7] = [
    ("PORTKEY_STRATEGY", "strategy"),
    ("PORTKEY_CACHE_ENABLED", "cache"),
    ("PORTKEY_TARGETS", "targets"),
    ("PORTKEY_GUARDRAILS", "guardrails"),
    ("PORTKEY_RETRY_COUNT", "retry_count"),
    ("PORTKEY_TIMEOUT", "timeout"),
    ("PORTKEY_CACHE_TTL", "cache_ttl"),
];

impl ConfigEnvLoader {
    /// Load configuration from the global configuration manager.
    ///
    /// Returns `{planner_agent: cfg, nav_agent: cfg, helper_agent: cfg}` —
    /// all agents share the same configuration.
    pub fn load_from_env() -> Result<ConfigDict, ConfigEnvLoaderError> {
        crate::log_info!("Loading configuration from global config manager");
        let mut normalized_config = Self::normalize_config_from_env()?;

        // Check if Portkey is enabled from global config.
        if crate::config::global_view_is_portkey_enabled()? {
            crate::log_info!("Portkey integration is enabled");
            normalized_config.insert("enable_portkey".to_string(), json!("true"));
            let api_key = crate::config::global_view_portkey_api_key().unwrap_or_default();
            normalized_config.insert("portkey_api_key".to_string(), json!(api_key));

            // Load Portkey-specific configuration.
            let portkey_config = Self::load_portkey_config()?;
            if !portkey_config.is_empty() {
                normalized_config.insert("portkey_config".to_string(), Value::Object(portkey_config));
            }
        }

        // All agents share the same configuration.
        let mut out = ConfigDict::new();
        for agent in ["planner_agent", "nav_agent", "helper_agent"] {
            out.insert(agent.to_string(), Value::Object(normalized_config.clone()));
        }
        Ok(out)
    }

    /// Normalize configuration from environment variables into the structure
    /// `AgentsLLMConfig.normalize_agent_config()` expects.
    pub fn normalize_config_from_env() -> Result<ConfigDict, ConfigEnvLoaderError> {
        let (_, global_config) = read_global_view();
        let mut normalized_config = ConfigDict::new();

        // Model-related configuration.
        for (env_key, config_key) in ENV_TO_MODEL_CONFIG_MAPPING {
            let value = match global_config.get(env_key) {
                Some(v) if py_truthy(v) => v.clone(),
                _ => continue,
            };
            let mut value = value;
            // Special handling for pricing which should be a float.
            if env_key == "LLM_MODEL_PRICING" {
                match float_from_value(&value) {
                    Ok(f) => value = Value::Number(crate::utils::py_json::number_from_f64_py(f)),
                    // Propagate OverflowError on out-of-range integers while logging ValueError/TypeError.
                    Err(e) if e.class() == "OverflowError" => return Err(e.into()),
                    Err(_) => {
                        crate::log_warn!("Invalid float value for {}: {}", env_key, py_str_value(&value));
                    }
                }
            } else if env_key == "LLM_MODEL_NATIVE_TOOL_CALLS" || env_key == "LLM_MODEL_HIDE_TOOLS" {
                // Boolean handling.
                if let Value::String(s) = &value {
                    let b = matches!(s.to_lowercase().as_str(), "true" | "1" | "yes" | "y");
                    value = Value::Bool(b);
                } else {
                    value = Value::Bool(py_truthy(&value));
                }
            }
            normalized_config.insert(config_key.to_string(), value);
        }

        // LLM parameter configuration.
        let mut llm_config_params = ConfigDict::new();
        for (env_key, config_key) in ENV_TO_LLM_PARAMS_MAPPING {
            let value = match global_config.get(env_key) {
                Some(v) if py_truthy(v) => v.clone(),
                _ => continue,
            };
            let mut value = value;
            if matches!(config_key, "temperature" | "presence_penalty" | "frequency_penalty") {
                match float_from_value(&value) {
                    Ok(f) => {
                        value = Value::Number(crate::utils::py_json::number_from_f64_py(f))
                    }
                    // Propagate OverflowError on out-of-range integers.
                    Err(e) if e.class() == "OverflowError" => return Err(e.into()),
                    Err(_) => {
                        crate::log_warn!("Invalid float value for {}: {}", env_key, py_str_value(&value));
                        continue;
                    }
                }
            } else if matches!(
                config_key,
                "cache_seed" | "seed" | "max_tokens" | "max_completion_tokens"
            ) {
                match int_from_value(&value) {
                    Ok(i) => value = json!(i),
                    Err(_) => {
                        crate::log_warn!("Invalid int value for {}: {}", env_key, py_str_value(&value));
                        continue;
                    }
                }
            } else if config_key == "stop" {
                // Convert string to list if it looks like JSON.
                if let Value::String(s) = &value {
                    if s.starts_with('[') && s.ends_with(']') {
                        match json_loads_py(s) {
                            Ok(v) => value = v,
                            Err(_) => {
                                crate::log_warn!("Invalid JSON in {}: {}", env_key, py_str_value(&value));
                                continue;
                            }
                        }
                    }
                }
            }
            llm_config_params.insert(config_key.to_string(), value);
        }

        // Apply model-specific defaults if needed.
        let model_name = normalized_config
            .get("model_name")
            .map(py_str_value)
            .unwrap_or_default()
            .to_lowercase();
        if model_name.starts_with("gpt") {
            // GPT models.
            llm_config_params.entry("temperature".to_string()).or_insert(json!(0.0));
        } else {
            // Other models (maintain some reasonable defaults).
            llm_config_params.entry("temperature".to_string()).or_insert(json!(0.1));
        }

        // Only add llm_config_params if we have values (the temperature
        // setdefault above guarantees at least one, matching upstream).
        if !llm_config_params.is_empty() {
            normalized_config.insert("llm_config_params".to_string(), Value::Object(llm_config_params));
        }

        Ok(normalized_config)
    }

    /// Load Portkey-specific configuration from environment variables.
    pub fn load_portkey_config() -> Result<ConfigDict, ConfigEnvLoaderError> {
        let (_, global_config) = read_global_view();
        let mut portkey_config = ConfigDict::new();

        // Process strategy.
        if let Some(strategy) = global_config.get("PORTKEY_STRATEGY") {
            if py_truthy(strategy) {
                let s = py_str_value(strategy);
                if s == "fallback" || s == "loadbalance" {
                    portkey_config.insert("strategy".to_string(), json!(s));
                } else {
                    crate::log_warn!(
                        "Invalid PORTKEY_STRATEGY: {}. Using default 'fallback'",
                        s
                    );
                    portkey_config.insert("strategy".to_string(), json!("fallback"));
                }
            }
        }

        // Process cache settings.
        if let Some(cache_enabled) = global_config.get("PORTKEY_CACHE_ENABLED") {
            let lowered = py_lower_of(cache_enabled).map_err(|_| attribute_error(cache_enabled, "lower"))?;
            if lowered == "true" {
                portkey_config.insert("cache".to_string(), Value::Bool(true));

                // Add cache TTL if configured.
                if let Some(ttl) = global_config.get("PORTKEY_CACHE_TTL") {
                    match int_from_value(ttl) {
                        Ok(i) => {
                            portkey_config.insert("cache_ttl".to_string(), json!(i));
                        }
                        Err(_) => {
                            crate::log_warn!(
                                "Invalid PORTKEY_CACHE_TTL: {}. Using default.",
                                py_str_value(ttl)
                            );
                        }
                    }
                }
            }
        }

        // Process targets (JSON format).
        if let Some(targets) = global_config.get("PORTKEY_TARGETS") {
            if py_truthy(targets) {
                if let Value::String(s) = targets {
                    match json_loads_py(s) {
                        Ok(v) => {
                            if v.is_array() {
                                portkey_config.insert("targets".to_string(), v);
                            } else {
                                crate::log_warn!("PORTKEY_TARGETS is not a valid JSON array");
                            }
                        }
                        Err(_) => {
                            crate::log_warn!("Invalid JSON in PORTKEY_TARGETS: {}", py_str_value(targets));
                        }
                    }
                }
            }
        }

        // Process guardrails (JSON format).
        if let Some(guardrails) = global_config.get("PORTKEY_GUARDRAILS") {
            if py_truthy(guardrails) {
                if let Value::String(s) = guardrails {
                    match json_loads_py(s) {
                        Ok(v) => {
                            if v.is_object() {
                                portkey_config.insert("guardrails".to_string(), v);
                            } else {
                                crate::log_warn!("PORTKEY_GUARDRAILS is not a valid JSON object");
                            }
                        }
                        Err(_) => {
                            crate::log_warn!(
                                "Invalid JSON in PORTKEY_GUARDRAILS: {}",
                                py_str_value(guardrails)
                            );
                        }
                    }
                }
            }
        }

        // Process retry count.
        if let Some(retry_count) = global_config.get("PORTKEY_RETRY_COUNT") {
            match int_from_value(retry_count) {
                Ok(i) => {
                    portkey_config.insert("retry_count".to_string(), json!(i));
                }
                Err(_) => {
                    crate::log_warn!(
                        "Invalid PORTKEY_RETRY_COUNT: {}. Using default.",
                        py_str_value(retry_count)
                    );
                }
            }
        }

        // Process timeout.
        if let Some(timeout) = global_config.get("PORTKEY_TIMEOUT") {
            match float_from_value(timeout) {
                Ok(f) => {
                    portkey_config.insert(
                        "timeout".to_string(),
                        Value::Number(crate::utils::py_json::number_from_f64_py(f)),
                    );
                }
                // Propagate OverflowError on out-of-range Portkey timeout integers.
                Err(e) if e.class() == "OverflowError" => return Err(e.into()),
                Err(_) => {
                    crate::log_warn!("Invalid PORTKEY_TIMEOUT: {}. Using default.", py_str_value(timeout));
                }
            }
        }

        Ok(portkey_config)
    }

    /// Get the configuration file path from global config.
    pub fn get_env_config_file_path() -> Option<String> {
        let (_, global_config) = read_global_view();
        match global_config.get("AGENTS_LLM_CONFIG_FILE")? {
            Value::String(s) => Some(s.clone()),
            Value::Null => None,
            other => Some(py_str_value(other)),
        }
    }

    /// Get the configuration reference key from global config.
    pub fn get_env_config_ref_key() -> Option<String> {
        let (_, global_config) = read_global_view();
        match global_config.get("AGENTS_LLM_CONFIG_FILE_REF_KEY")? {
            Value::String(s) => Some(s.clone()),
            Value::Null => None,
            other => Some(py_str_value(other)),
        }
    }
}
