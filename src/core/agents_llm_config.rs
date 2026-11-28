#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/core/agents_llm_config.py`.
//!
//! Configuration processor for LLM agents: normalizes raw configuration data
//! into typed `AgentConfig` values and exposes them through an
//! `AgentRegistry` supporting multiple providers.

use std::fmt;

use serde_json::Value;

use crate::config::{json_loads_py, py_truthy, py_type_name, ConfigDict};
use crate::core::agent_config_types::{default_llm_config_params, AgentConfig};
use crate::core::agent_registry::{AgentRegistry, RegistryError};

#[derive(Debug, Clone)]
pub struct AgentsLLMConfigError {
    class: &'static str,
    message: String,
}

impl AgentsLLMConfigError {
    pub fn class(&self) -> &'static str {
        self.class
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for AgentsLLMConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

impl From<RegistryError> for AgentsLLMConfigError {
    fn from(e: RegistryError) -> Self {
        Self { class: e.class(), message: e.message().to_string() }
    }
}

/// Python `key in container` membership used by `normalize_agent_config`
/// (`raw_key in raw_config`). Scalars raise the CPython 3.14 wording.
fn py_contains(v: &Value, key: &str) -> Result<bool, AgentsLLMConfigError> {
    match v {
        Value::Object(m) => Ok(m.contains_key(key)),
        Value::Array(items) => Ok(items.iter().any(|e| e == &Value::String(key.to_string()))),
        Value::String(s) => Ok(s.contains(key)),
        other => Err(AgentsLLMConfigError {
            class: "TypeError",
            message: format!(
                "argument of type '{}' is not a container or iterable",
                py_type_name(other)
            ),
        }),
    }
}

/// Python `container[key]` subscript with a string key.
fn py_index<'a>(v: &'a Value, key: &str) -> Result<&'a Value, AgentsLLMConfigError> {
    match v {
        Value::Object(m) => Ok(m.get(key).unwrap_or(&Value::Null)),
        Value::Array(_) => Err(AgentsLLMConfigError {
            class: "TypeError",
            message: "list indices must be integers or slices, not str".to_string(),
        }),
        Value::String(_) => Err(AgentsLLMConfigError {
            class: "TypeError",
            message: "string indices must be integers, not 'str'".to_string(),
        }),
        other => Err(AgentsLLMConfigError {
            class: "TypeError",
            message: format!("'{}' object is not subscriptable", py_type_name(other)),
        }),
    }
}

/// Python `container.items()` (dict only; anything else raises
/// `AttributeError: '…' object has no attribute 'items'`).
fn py_items(v: &Value) -> Result<Vec<(String, Value)>, AgentsLLMConfigError> {
    match v {
        Value::Object(m) => Ok(m.iter().map(|(k, val)| (k.clone(), val.clone())).collect()),
        other => Err(AgentsLLMConfigError {
            class: "AttributeError",
            message: format!("'{}' object has no attribute 'items'", py_type_name(other)),
        }),
    }
}

/// Python dict key (any JSON value) rendered the way it survives a JSON
/// round-trip (`json.dumps` key coercion). Unhashable keys raise the
/// CPython 3.14 wording (`cannot use 'list' as a dict key …`).
fn py_dict_key(v: &Value) -> Result<String, AgentsLLMConfigError> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Null => Ok("null".to_string()),
        Value::Bool(true) => Ok("true".to_string()),
        Value::Bool(false) => Ok("false".to_string()),
        Value::Number(n) => Ok(crate::utils::py_json::py_repr_number(n)),
        Value::Array(_) => Err(AgentsLLMConfigError {
            class: "TypeError",
            message: "cannot use 'list' as a dict key (unhashable type: 'list')".to_string(),
        }),
        Value::Object(_) => Err(AgentsLLMConfigError {
            class: "TypeError",
            message: "cannot use 'dict' as a dict key (unhashable type: 'dict')".to_string(),
        }),
    }
}

/// Python `target.update(value)` replicating CPython 3.14 semantics:
/// mapping merge, or a sequence of length-2 items (`str` chars, lists,
/// dicts-as-key-tuples) with the exact `TypeError`/`ValueError` wording.
fn py_dict_update(target: &mut ConfigDict, value: &Value) -> Result<(), AgentsLLMConfigError> {
    match value {
        Value::Object(m) => {
            for (k, v) in m {
                target.insert(k.clone(), v.clone());
            }
            Ok(())
        }
        Value::Array(items) => {
            for (i, element) in items.iter().enumerate() {
                let (key_value, item_value) = match element {
                    Value::Array(pair) => {
                        if pair.len() == 2 {
                            (pair[0].clone(), pair[1].clone())
                        } else {
                            return Err(AgentsLLMConfigError {
                                class: "ValueError",
                                message: format!(
                                    "dictionary update sequence element #{} has length {}; 2 is required",
                                    i,
                                    pair.len()
                                ),
                            });
                        }
                    }
                    Value::String(s) => {
                        let n = s.chars().count();
                        if n == 2 {
                            let mut chars = s.chars();
                            (
                                Value::String(chars.next().unwrap().to_string()),
                                Value::String(chars.next().unwrap().to_string()),
                            )
                        } else {
                            return Err(AgentsLLMConfigError {
                                class: "ValueError",
                                message: format!(
                                    "dictionary update sequence element #{} has length {}; 2 is required",
                                    i, n
                                ),
                            });
                        }
                    }
                    Value::Object(dict_element) => {
                        if dict_element.len() == 2 {
                            let mut keys = dict_element.keys();
                            let first = keys.next().unwrap().clone();
                            let second = keys.next().unwrap().clone();
                            (Value::String(first), Value::String(second))
                        } else {
                            return Err(AgentsLLMConfigError {
                                class: "ValueError",
                                message: format!(
                                    "dictionary update sequence element #{} has length {}; 2 is required",
                                    i,
                                    dict_element.len()
                                ),
                            });
                        }
                    }
                    // Non-sequence element: CPython PySequence_Fast fails with
                    // the bare message (no type name).
                    _ => {
                        return Err(AgentsLLMConfigError {
                            class: "TypeError",
                            message: "object is not iterable".to_string(),
                        });
                    }
                };
                let key = py_dict_key(&key_value)?;
                target.insert(key, item_value);
            }
            Ok(())
        }
        Value::String(_) => Err(AgentsLLMConfigError {
            class: "ValueError",
            message: "dictionary update sequence element #0 has length 1; 2 is required".to_string(),
        }),
        other => Err(AgentsLLMConfigError {
            class: "TypeError",
            message: format!("'{}' object is not iterable", py_type_name(other)),
        }),
    }
}

/// Model-key normalization table (raw key -> normalized key), upstream order.
const MODEL_KEY_MAPPING: [(&str, &str); 16] = [
    ("model_name", "model"),
    ("model_api_key", "api_key"),
    ("model_base_url", "base_url"),
    ("model_client_host", "client_host"),
    ("model_native_tool_calls", "native_tool_calls"),
    ("model_hide_tools", "hide_tools"),
    ("model_api_type", "api_type"),
    ("model_project_id", "gcp_project_id"),
    ("model_region", "gcp_region"),
    ("model_api_version", "api_version"),
    ("model_aws_region", "aws_region"),
    ("model_aws_access_key", "aws_access_key"),
    ("model_aws_secret_key", "aws_secret_key"),
    ("model_aws_profile_name", "aws_profile_name"),
    ("model_aws_session_token", "aws_session_token"),
    ("model_pricing", "price"),
];

/// Configuration processor for LLM agents.
#[derive(Debug, Clone, Default)]
pub struct AgentsLLMConfig {
    pub registry: AgentRegistry,
}

impl AgentsLLMConfig {
    /// Initialize the configuration processor.
    pub fn new() -> Self {
        Self { registry: AgentRegistry::new() }
    }

    /// Load configurations from a JSON file (read with `utf-8-sig` so a
    /// leading BOM is tolerated).
    pub fn load_from_file(
        &mut self,
        file_path: &str,
        provider_key: Option<&str>,
    ) -> Result<(), AgentsLLMConfigError> {
        crate::log_info!("Loading configurations from file: {}", file_path);
        let bytes = std::fs::read(file_path).map_err(|e| AgentsLLMConfigError {
            class: if e.kind() == std::io::ErrorKind::NotFound {
                "FileNotFoundError"
            } else {
                "OSError"
            },
            message: if e.kind() == std::io::ErrorKind::NotFound {
                format!("[Errno 2] No such file or directory: '{}'", file_path)
            } else {
                format!("{}: '{}'", e, file_path)
            },
        })?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        // utf-8-sig open() also runs universal-newline translation (\r\n/\r -> \n).
        let owned;
        let text = if text.contains('\r') {
            owned = text.replace("\r\n", "\n").replace('\r', "\n");
            &owned
        } else {
            text
        };
        let parsed = json_loads_py(text)
            .map_err(|e| AgentsLLMConfigError { class: e.class(), message: e.message().to_string() })?;
        let config_data = match parsed {
            Value::Object(map) => map,
            other => {
                return Err(AgentsLLMConfigError {
                    class: "AttributeError",
                    message: format!(
                        "'{}' object has no attribute 'items'",
                        crate::config::py_type_name(&other)
                    ),
                });
            }
        };

        // Register all providers from the file.
        for (provider, configs) in &config_data {
            let normalized_configs = self.normalize_provider_configs(configs)?;
            self.registry.register_provider(provider, &normalized_configs);
        }

        // Set active provider if specified.
        if let Some(provider_key) = provider_key {
            if !config_data.contains_key(provider_key) {
                return Err(AgentsLLMConfigError {
                    class: "ValueError",
                    message: format!("Provider key '{}' not found in config file", provider_key),
                });
            }
            self.registry.set_active_provider(provider_key)?;
        }
        Ok(())
    }

    /// Register a provider with its configurations (normalized first).
    pub fn register_provider(
        &mut self,
        provider: &str,
        configs: &ConfigDict,
    ) -> Result<(), AgentsLLMConfigError> {
        let normalized_configs = self.normalize_provider_configs(&Value::Object(configs.clone()))?;
        self.registry.register_provider(provider, &normalized_configs);
        Ok(())
    }

    /// Normalize each agent configuration in a provider mapping, raising
    /// `AttributeError` when the provider stanza is not an object.
    fn normalize_provider_configs(&self, configs: &Value) -> Result<ConfigDict, AgentsLLMConfigError> {
        let map = match configs {
            Value::Object(map) => map,
            other => {
                return Err(AgentsLLMConfigError {
                    class: "AttributeError",
                    message: format!("'{}' object has no attribute 'items'", py_type_name(other)),
                });
            }
        };
        let mut out = ConfigDict::new();
        for (agent, agent_config) in map {
            let normalized = self.normalize_agent_config_value(agent_config)?;
            out.insert(agent.clone(), serde_json::to_value(normalized).unwrap_or(Value::Null));
        }
        Ok(out)
    }

    /// Normalize raw config into a typed `AgentConfig` (dict input).
    pub fn normalize_agent_config(
        &self,
        raw_config: &ConfigDict,
    ) -> Result<AgentConfig, AgentsLLMConfigError> {
        self.normalize_agent_config_value(&Value::Object(raw_config.clone()))
    }

    /// Normalize `raw_config` using Python membership, indexing, and dict update semantics:
    ///   - `raw_key in raw_config` on a scalar raises
    ///     `TypeError: argument of type '…' is not a container or iterable`
    ///     (list membership / str substring / dict key-lookup otherwise);
    ///   - `raw_config[raw_key]` on a list/str raises the Python index wording;
    ///   - non-dict tail `raw_config.items()` raises `AttributeError`;
    ///   - `llm_params.update(custom)` replicates `dict.update` mapping and
    ///     sequence semantics (`TypeError: object is not iterable`,
    ///     `ValueError: dictionary update sequence element …`).
    pub fn normalize_agent_config_value(
        &self,
        raw_config: &Value,
    ) -> Result<AgentConfig, AgentsLLMConfigError> {
        // Extract and transform model configuration parameters.
        let mut model_config = ConfigDict::new();
        for (raw_key, normalized_key) in MODEL_KEY_MAPPING {
            if py_contains(raw_config, raw_key)? {
                let value = py_index(raw_config, raw_key)?;
                if !value.is_null() {
                    model_config.insert(normalized_key.to_string(), value.clone());
                }
            }
        }

        // Get LLM parameters with defaults.
        let mut llm_params = default_llm_config_params();
        if py_contains(raw_config, "llm_config_params")? {
            let custom = py_index(raw_config, "llm_config_params")?;
            if py_truthy(custom) {
                py_dict_update(&mut llm_params, custom)?;
            }
        }

        // Collect other settings (exclude None values, model_ keys and the
        // llm_config_params key). Raises `AttributeError: '…' object has no
        // attribute 'items'` for non-dict raw configs.
        let mut other_settings = ConfigDict::new();
        for (k, v) in py_items(raw_config)? {
            if k.starts_with("model_") || k == "llm_config_params" || v.is_null() {
                continue;
            }
            other_settings.insert(k, v);
        }

        Ok(AgentConfig {
            model_config_params: model_config,
            llm_config_params: llm_params,
            other_settings,
            extra: ConfigDict::new(),
        })
    }

    /// Get configuration for a specific agent.
    pub fn get_agent_config(
        &self,
        agent_name: &str,
        provider: Option<&str>,
    ) -> Result<Option<AgentConfig>, AgentsLLMConfigError> {
        Ok(self.registry.get_agent_config(agent_name, provider)?)
    }

    /// List available agents for the current or specified provider.
    pub fn list_available_agents(&self, provider: Option<&str>) -> Result<Vec<String>, AgentsLLMConfigError> {
        Ok(self.registry.list_agents(provider)?)
    }

    /// Get the currently active provider.
    pub fn get_active_provider(&self) -> Option<String> {
        self.registry.get_active_provider()
    }

    /// Get the list of available providers.
    pub fn list_providers(&self) -> Vec<String> {
        self.registry.list_providers()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn raw_config() -> ConfigDict {
        serde_json::from_value(json!({
            "model_name": "gpt-4o",
            "model_api_key": "sk",
            "llm_config_params": {"temperature": 0.3, "max_tokens": 512},
            "custom_flag": "yes",
            "unused_null": null
        }))
        .unwrap()
    }

    #[test]
    fn normalize_maps_model_keys_and_defaults() {
        let cfgmgr = AgentsLLMConfig::new();
        let cfg = cfgmgr.normalize_agent_config(&raw_config()).unwrap();
        let mc = &cfg.model_config_params;
        assert_eq!(mc.get("model").and_then(Value::as_str), Some("gpt-4o"));
        assert_eq!(mc.get("api_key").and_then(Value::as_str), Some("sk"));
        assert!(!mc.contains_key("model_name"));
        // defaults temperature 0.1 overridden by raw 0.3 (position kept first)
        assert_eq!(cfg.llm_config_params.get("temperature"), Some(&json!(0.3)));
        assert_eq!(cfg.llm_config_params.get("max_tokens"), Some(&json!(512)));
        // other settings exclude model_/llm_config_params and nulls
        let os = &cfg.other_settings;
        assert_eq!(os.get("custom_flag").and_then(Value::as_str), Some("yes"));
        assert!(!os.contains_key("unused_null"));
        assert!(!os.contains_key("llm_config_params"));
    }

    #[test]
    fn register_and_list_providers() {
        let mut cfgmgr = AgentsLLMConfig::new();
        let mut configs = ConfigDict::new();
        configs.insert("planner_agent".to_string(), Value::Object(raw_config()));
        cfgmgr.register_provider("prov", &configs).unwrap();
        assert_eq!(cfgmgr.list_providers(), vec!["prov".to_string()]);
        let cfg = cfgmgr.get_agent_config("planner_agent", Some("prov")).unwrap().unwrap();
        assert_eq!(cfg.model_config_params.get("model").and_then(Value::as_str), Some("gpt-4o"));
    }

    #[test]
    fn load_from_file_provider_key_errors() {
        let mut cfgmgr = AgentsLLMConfig::new();
        let err = cfgmgr
            .load_from_file("/nonexistent/agents_llm.json", None)
            .unwrap_err();
        assert_eq!(err.class(), "FileNotFoundError");
    }

    #[test]
    fn normalize_empty_raw_gets_defaults() {
        let cfgmgr = AgentsLLMConfig::new();
        let cfg = cfgmgr.normalize_agent_config(&ConfigDict::new()).unwrap();
        assert_eq!(cfg.llm_config_params.get("temperature"), Some(&json!(0.1)));
        assert!(cfg.model_config_params.is_empty());
        assert!(cfg.other_settings.is_empty());
    }


    fn normalize_err(raw: Value) -> (String, String) {
        let cfgmgr = AgentsLLMConfig::new();
        match cfgmgr.normalize_agent_config_value(&raw) {
            Ok(_) => panic!("expected raise for {}", raw),
            Err(e) => (e.class().to_string(), e.message().to_string()),
        }
    }

    fn normalize_via_load(tag: &str, text: &str, provider: &str) -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!("herc_llmc_{}_{}", std::process::id(), tag));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agents_llm_config.json");
        std::fs::write(&path, text).unwrap();
        let mut cfgmgr = AgentsLLMConfig::new();
        let res = cfgmgr.load_from_file(path.to_str().unwrap(), Some(provider)).map_err(|e| {
            format!("{}: {}", e.class(), e.message())
        });
        let _ = std::fs::remove_dir_all(&dir);
        res
    }

    #[test]
    fn strict_non_dict_provider_value_raises_items() {
        // `configs.items()` AttributeError (via load_from_file, where the
        // stanza is the provider value; register_provider's argument is
        // pre-validated as the agent→config dict by the caller).
        let res = normalize_via_load("ll09", r#"{"openai": [1, 2]}"#, "openai");
        assert_eq!(res.unwrap_err(), "AttributeError: 'list' object has no attribute 'items'");
        let res = normalize_via_load("ll10", r#"{"openai": 5}"#, "openai");
        assert_eq!(res.unwrap_err(), "AttributeError: 'int' object has no attribute 'items'");
        let res = normalize_via_load("case_str", r#"{"openai": "strval"}"#, "openai");
        assert_eq!(res.unwrap_err(), "AttributeError: 'str' object has no attribute 'items'");
        let res = normalize_via_load("case_null", r#"{"openai": null}"#, "openai");
        assert_eq!(res.unwrap_err(), "AttributeError: 'NoneType' object has no attribute 'items'");
    }

    #[test]
    fn strict_non_dict_agent_config_raises() {
        let mut cfgmgr = AgentsLLMConfig::new();
        let mut configs = ConfigDict::new();
        configs.insert("a1".to_string(), json!([1]));
        let err = cfgmgr.register_provider("p", &configs).unwrap_err();
        assert_eq!(err.class(), "AttributeError");
        assert_eq!(err.message(), "'list' object has no attribute 'items'");

        assert_eq!(
            normalize_err(json!([1, 2])),
            ("AttributeError".to_string(), "'list' object has no attribute 'items'".to_string())
        );
        assert_eq!(
            normalize_err(json!(5)),
            ("TypeError".to_string(), "argument of type 'int' is not a container or iterable".to_string())
        );
        assert_eq!(
            normalize_err(json!(null)),
            ("TypeError".to_string(), "argument of type 'NoneType' is not a container or iterable".to_string())
        );
        assert_eq!(
            normalize_err(json!(5.5)),
            ("TypeError".to_string(), "argument of type 'float' is not a container or iterable".to_string())
        );
        assert_eq!(
            normalize_err(json!(true)),
            ("TypeError".to_string(), "argument of type 'bool' is not a container or iterable".to_string())
        );
        assert_eq!(
            normalize_err(json!("abc")),
            ("AttributeError".to_string(), "'str' object has no attribute 'items'".to_string())
        );
        assert_eq!(
            normalize_err(json!(["llm_config_params"])),
            ("TypeError".to_string(), "list indices must be integers or slices, not str".to_string())
        );
    }

    #[test]
    fn strict_llm_config_params_update_semantics() {
        assert_eq!(
            normalize_err(json!({"llm_config_params": [1]})),
            ("TypeError".to_string(), "object is not iterable".to_string())
        );
        assert_eq!(
            normalize_err(json!({"llm_config_params": "abc"})),
            ("ValueError".to_string(),
             "dictionary update sequence element #0 has length 1; 2 is required".to_string())
        );
        assert_eq!(
            normalize_err(json!({"llm_config_params": 5})),
            ("TypeError".to_string(), "'int' object is not iterable".to_string())
        );
        assert_eq!(
            normalize_err(json!({"llm_config_params": true})),
            ("TypeError".to_string(), "'bool' object is not iterable".to_string())
        );
        assert_eq!(
            normalize_err(json!({"llm_config_params": 5.5})),
            ("TypeError".to_string(), "'float' object is not iterable".to_string())
        );
        assert_eq!(
            normalize_err(json!({"llm_config_params": ["abc"]})),
            ("ValueError".to_string(), "dictionary update sequence element #0 has length 3; 2 is required".to_string())
        );
        assert_eq!(
            normalize_err(json!({"llm_config_params": [[]]})),
            ("ValueError".to_string(), "dictionary update sequence element #0 has length 0; 2 is required".to_string())
        );
    }

    #[test]
    fn strict_llm_config_params_falsy_skipped_and_pairs() {
        let cfgmgr = AgentsLLMConfig::new();
        for falsy in [json!(0), json!(false), json!(""), json!([])] {
            let raw = serde_json::from_value::<ConfigDict>(json!({"llm_config_params": falsy})).unwrap();
            let cfg = cfgmgr.normalize_agent_config(&raw).unwrap();
            assert_eq!(cfg.llm_config_params.get("temperature"), Some(&json!(0.1)));
            assert_eq!(cfg.llm_config_params.len(), 1);
        }
        // valid pairs update: defaults keep position, new keys appended
        let raw = serde_json::from_value::<ConfigDict>(json!({"llm_config_params": [[1, 2]]})).unwrap();
        let cfg = cfgmgr.normalize_agent_config(&raw).unwrap();
        let keys: Vec<&String> = cfg.llm_config_params.keys().collect();
        assert_eq!(keys, vec!["temperature", "1"]);
        assert_eq!(cfg.llm_config_params.get("1"), Some(&json!(2)));

        // pair override keeps position
        let raw = serde_json::from_value::<ConfigDict>(
            json!({"llm_config_params": [["temperature", 5]]}),
        )
        .unwrap();
        let cfg = cfgmgr.normalize_agent_config(&raw).unwrap();
        assert_eq!(cfg.llm_config_params.get("temperature"), Some(&json!(5)));

        let raw = serde_json::from_value::<ConfigDict>(json!({"llm_config_params": ["ab"]})).unwrap();
        let cfg = cfgmgr.normalize_agent_config(&raw).unwrap();
        assert_eq!(cfg.llm_config_params.get("a"), Some(&json!("b")));

        // 2-entry dict element pairs its two keys
        let raw = serde_json::from_value::<ConfigDict>(
            json!({"llm_config_params": [{"a": 1, "b": 2}]}),
        )
        .unwrap();
        let cfg = cfgmgr.normalize_agent_config(&raw).unwrap();
        assert_eq!(cfg.llm_config_params.get("a"), Some(&json!("b")));

        let raw = serde_json::from_value::<ConfigDict>(
            json!({"llm_config_params": {"temperature": null, "max_tokens": 3}}),
        )
        .unwrap();
        let cfg = cfgmgr.normalize_agent_config(&raw).unwrap();
        assert_eq!(cfg.llm_config_params.get("temperature"), Some(&Value::Null));
        assert_eq!(cfg.llm_config_params.get("max_tokens"), Some(&json!(3)));
    }

    #[test]
    fn strict_unhashable_and_bad_pair_keys_raise() {
        // list key element → CPython 3.14 unhashable wording
        assert_eq!(
            normalize_err(json!({"llm_config_params": [[["x"], 2]]})),
            ("TypeError".to_string(), "cannot use 'list' as a dict key (unhashable type: 'list')".to_string())
        );
        // dict key element → unhashable dict
        assert_eq!(
            normalize_err(json!({"llm_config_params": [[{"a": 1}, 2]]})),
            ("TypeError".to_string(), "cannot use 'dict' as a dict key (unhashable type: 'dict')".to_string())
        );
        // dict element with 3 entries → length mismatch
        assert_eq!(
            normalize_err(json!({"llm_config_params": [{"a": 1, "b": 2, "c": 3}]})),
            ("ValueError".to_string(),
             "dictionary update sequence element #0 has length 3; 2 is required".to_string())
        );
    }

    #[test]
    fn strict_load_path_llm_params_raise_and_pairs() {
        let res = normalize_via_load(
            "case_empty",
            r#"{"openai": {"a1": {"llm_config_params": [1]}}}"#,
            "openai",
        );
        assert_eq!(res.unwrap_err(), "TypeError: object is not iterable");
        let res = normalize_via_load(
            "case_list",
            r#"{"openai": {"a1": {"llm_config_params": [[1, 2]]}}}"#,
            "openai",
        );
        assert!(res.is_ok());
    }
}
