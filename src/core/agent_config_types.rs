#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/core/agent_config_types.py`.
//!
//! Upstream defines TypedDict shapes (`ModelConfig`, `LLMConfigParams`,
//! `AgentConfig`), source identifiers, standard agent types, the default LLM
//! params and the env-to-config-key mappings. The TypedDicts map to JSON
//! objects (`ConfigDict`) in this port — the wire shape is identical.

use serde_json::{json, Value};

use crate::config::ConfigDict;

/// Upstream `ModelConfig` TypedDict (JSON object at runtime).
pub type ModelConfig = ConfigDict;

/// Upstream `LLMConfigParams` TypedDict (JSON object at runtime).
pub type LLMConfigParams = ConfigDict;

/// Upstream `AgentConfig` TypedDict: the complete agent configuration.
///
/// The `extra` field is `#[serde(flatten)]`-ed so that non-TypedDict keys
/// survive a registry round-trip exactly like upstream (the registry stores
/// whatever dict was passed and returns it verbatim).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AgentConfig {
    #[serde(default)]
    pub model_config_params: ModelConfig,
    #[serde(default)]
    pub llm_config_params: LLMConfigParams,
    #[serde(default)]
    pub other_settings: ConfigDict,
    #[serde(flatten)]
    pub extra: ConfigDict,
}

/// Upstream `AgentConfigSource` values.
pub const AGENT_CONFIG_SOURCE_ENV: &str = "environment";
pub const AGENT_CONFIG_SOURCE_FILE: &str = "file";
pub const AGENT_CONFIG_SOURCE_GLOBAL_CONFIG: &str = "global_config";
pub const AGENT_CONFIG_SOURCE_DEFAULT: &str = "default";

/// Standard agent types.
pub const STANDARD_AGENT_TYPES: [&str; 3] = ["planner_agent", "nav_agent", "helper_agent"];

/// Default LLM parameters (`LLMConfigParams(temperature=0.1)`).
pub fn default_llm_config_params() -> LLMConfigParams {
    let mut params = ConfigDict::new();
    params.insert("temperature".to_string(), json!(0.1));
    params
}

/// Environment variable -> model config key mapping (upstream order).
pub const ENV_TO_MODEL_CONFIG_MAPPING: [(&str, &str); 16] = [
    ("LLM_MODEL_NAME", "model_name"),
    ("LLM_MODEL_API_KEY", "model_api_key"),
    ("LLM_MODEL_BASE_URL", "model_base_url"),
    ("LLM_MODEL_API_TYPE", "model_api_type"),
    ("LLM_MODEL_API_VERSION", "model_api_version"),
    ("LLM_MODEL_PROJECT_ID", "model_project_id"),
    ("LLM_MODEL_REGION", "model_region"),
    ("LLM_MODEL_CLIENT_HOST", "model_client_host"),
    ("LLM_MODEL_NATIVE_TOOL_CALLS", "model_native_tool_calls"),
    ("LLM_MODEL_HIDE_TOOLS", "model_hide_tools"),
    ("LLM_MODEL_AWS_REGION", "model_aws_region"),
    ("LLM_MODEL_AWS_ACCESS_KEY", "model_aws_access_key"),
    ("LLM_MODEL_AWS_SECRET_KEY", "model_aws_secret_key"),
    ("LLM_MODEL_AWS_PROFILE_NAME", "model_aws_profile_name"),
    ("LLM_MODEL_AWS_SESSION_TOKEN", "model_aws_session_token"),
    ("LLM_MODEL_PRICING", "model_pricing"),
];

/// Environment variable -> LLM parameter mapping (upstream order).
pub const ENV_TO_LLM_PARAMS_MAPPING: [(&str, &str); 8] = [
    ("LLM_MODEL_TEMPERATURE", "temperature"),
    ("LLM_MODEL_CACHE_SEED", "cache_seed"),
    ("LLM_MODEL_SEED", "seed"),
    ("LLM_MODEL_MAX_TOKENS", "max_tokens"),
    ("LLM_MODEL_MAX_COMPLETION_TOKENS", "max_completion_tokens"),
    ("LLM_MODEL_PRESENCE_PENALTY", "presence_penalty"),
    ("LLM_MODEL_FREQUENCY_PENALTY", "frequency_penalty"),
    ("LLM_MODEL_STOP", "stop"),
];

/// Upstream `ModelAPIType` literal — the active value list contains only
/// `"litellm"` (the rest are commented out upstream).
pub const MODEL_API_TYPES: [&str; 1] = ["litellm"];

pub fn agent_config_to_value(cfg: &AgentConfig) -> Value {
    let mut out = serde_json::Map::new();
    out.insert(
        "model_config_params".to_string(),
        Value::Object(cfg.model_config_params.clone()),
    );
    out.insert(
        "llm_config_params".to_string(),
        Value::Object(cfg.llm_config_params.clone()),
    );
    out.insert(
        "other_settings".to_string(),
        Value::Object(cfg.other_settings.clone()),
    );
    out.extend(cfg.extra.clone());
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_llm_params_temperature() {
        let params = default_llm_config_params();
        assert_eq!(params.get("temperature").and_then(Value::as_f64), Some(0.1));
        assert_eq!(params.len(), 1);
    }

    #[test]
    fn env_mappings_roundtrip_keys() {
        // Every mapping value must be unique within its table (Python dict).
        let model_keys: Vec<&str> = ENV_TO_MODEL_CONFIG_MAPPING.iter().map(|(_, v)| *v).collect();
        let mut sorted = model_keys.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(model_keys.len(), sorted.len());

        let llm_keys: Vec<&str> = ENV_TO_LLM_PARAMS_MAPPING.iter().map(|(_, v)| *v).collect();
        let mut sorted2 = llm_keys.clone();
        sorted2.dedup();
        assert_eq!(llm_keys.len(), sorted2.len());
    }

    #[test]
    fn agent_config_json_shape() {
        let mut mc = ConfigDict::new();
        mc.insert("model".to_string(), json!("gpt-4o"));
        let cfg = AgentConfig {
            model_config_params: mc,
            llm_config_params: default_llm_config_params(),
            other_settings: ConfigDict::new(),
            extra: ConfigDict::new(),
        };
        let v = agent_config_to_value(&cfg);
        let obj = v.as_object().unwrap();
        // TypedDict field order: model_config_params, llm_config_params, other_settings
        let keys: Vec<&String> = obj.keys().collect();
        assert_eq!(keys, vec!["model_config_params", "llm_config_params", "other_settings"]);
    }

    #[test]
    fn standard_agent_types_order() {
        assert_eq!(STANDARD_AGENT_TYPES, ["planner_agent", "nav_agent", "helper_agent"]);
        assert_eq!(AGENT_CONFIG_SOURCE_ENV, "environment");
        assert_eq!(MODEL_API_TYPES[0], "litellm");
    }
}
