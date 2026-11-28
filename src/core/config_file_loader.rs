#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/core/config_file_loader.py`.
//!
//! Loads agent configurations from JSON files (read with `utf-8-sig`, so a
//! leading BOM is tolerated like upstream) and normalizes None values away.

use std::fmt;

use serde_json::Value;

use crate::config::{json_loads_py, py_type_name, ConfigDict};

#[derive(Debug, Clone)]
pub struct ConfigFileLoaderError {
    class: &'static str,
    message: String,
}

impl ConfigFileLoaderError {
    pub fn class(&self) -> &'static str {
        self.class
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ConfigFileLoaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

impl std::error::Error for ConfigFileLoaderError {}

/// Handles loading configuration from JSON files.
pub struct ConfigFileLoader;

impl ConfigFileLoader {
    /// Load configuration from a file.
    ///
    /// * `ref_key = Some(key)` -> `{key: filtered(file[key])}`; a missing key
    ///   is a `KeyError` (the upstream error text is logged first).
    /// * `ref_key = None` -> every provider's config filtered of None values.
    pub fn load_from_file(
        file_path: &str,
        ref_key: Option<&str>,
    ) -> Result<ConfigDict, ConfigFileLoaderError> {
        let result = Self::load_inner(file_path, ref_key);
        match result {
            Ok(cfg) => Ok(cfg),
            Err(e) => {
                // Upstream logs per-exception-class lines before re-raising.
                match e.class() {
                    "FileNotFoundError" => {
                        crate::log_error!("Configuration file not found: {}", file_path);
                    }
                    "JSONDecodeError" => {
                        crate::log_error!("Invalid JSON in configuration file: {}", file_path);
                    }
                    _ => {
                        crate::log_error!("Error loading configuration file: {}", e.message());
                    }
                }
                Err(e)
            }
        }
    }

    fn load_inner(file_path: &str, ref_key: Option<&str>) -> Result<ConfigDict, ConfigFileLoaderError> {
        // utf-8-sig tolerates a leading BOM (common in Windows-edited configs).
        let bytes = std::fs::read(file_path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                ConfigFileLoaderError {
                    class: "FileNotFoundError",
                    message: format!("[Errno 2] No such file or directory: '{}'", file_path),
                }
            } else {
                ConfigFileLoaderError {
                    class: "OSError",
                    message: format!("{}: '{}'", e, file_path),
                }
            }
        })?;
        let text = String::from_utf8_lossy(&bytes);
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        let parsed = json_loads_py(text)
            .map_err(|e| ConfigFileLoaderError { class: e.class(), message: e.message().to_string() })?;
        let file_config = match parsed {
            Value::Object(map) => map,
            other => {
                return Err(ConfigFileLoaderError {
                    class: "AttributeError",
                    message: format!("'{}' object has no attribute 'items'", py_type_name(&other)),
                });
            }
        };

        if let Some(ref_key) = ref_key {
            if let Some(section) = file_config.get(ref_key) {
                crate::log_info!(
                    "Loading configuration from: {} with key: {}",
                    file_path,
                    ref_key
                );
                let filtered = Self::filter_provider(section)?;
                let mut out = ConfigDict::new();
                out.insert(ref_key.to_string(), Value::Object(filtered));
                return Ok(out);
            }
            let msg = format!("Key '{}' not found in the configuration file.", ref_key);
            crate::log_error!("{}", msg);
            // Upstream raises KeyError(msg); str(KeyError) repr-quotes the
            // argument — the port carries the bare message instead.
            return Err(ConfigFileLoaderError { class: "KeyError", message: msg });
        }

        // Filter None values from all providers.
        let mut filtered_config = ConfigDict::new();
        for (provider, provider_config) in &file_config {
            filtered_config
                .insert(provider.clone(), Value::Object(Self::filter_provider(provider_config)?));
        }
        Ok(filtered_config)
    }

    /// Upstream `_filter_none_values` for one provider section: drops None
    /// values; nested dicts are filtered and only kept when non-empty.
    fn filter_provider(provider_config: &Value) -> Result<ConfigDict, ConfigFileLoaderError> {
        let agent_configs = match provider_config {
            Value::Object(map) => map,
            other => {
                return Err(ConfigFileLoaderError {
                    class: "AttributeError",
                    message: format!("'{}' object has no attribute 'items'", py_type_name(other)),
                });
            }
        };
        let mut filtered_config = ConfigDict::new();
        for (agent_name, agent_config) in agent_configs {
            let mut filtered_agent_config = ConfigDict::new();
            if let Value::Object(entries) = agent_config {
                for (key, value) in entries {
                    if value.is_null() {
                        continue;
                    }
                    if let Value::Object(nested) = value {
                        let mut nested_filtered = ConfigDict::new();
                        for (k, v) in nested {
                            if !v.is_null() {
                                nested_filtered.insert(k.clone(), v.clone());
                            }
                        }
                        if !nested_filtered.is_empty() {
                            filtered_agent_config.insert(key.clone(), Value::Object(nested_filtered));
                        }
                    } else {
                        filtered_agent_config.insert(key.clone(), value.clone());
                    }
                }
            }
            // Non-dict agent configs upstream would raise on .items(); the
            // port keeps them out of the result (documented adaptation).
            filtered_config.insert(agent_name.clone(), Value::Object(filtered_agent_config));
        }
        Ok(filtered_config)
    }

    /// Validate the basic structure of the configuration. Each agent config
    /// must be a dict with `model_name`; a missing `llm_config_params` is
    /// added in place (`{}`) exactly like upstream.
    pub fn validate_config_structure(config: &mut ConfigDict) -> bool {
        for agent_config in config.values_mut() {
            let obj = match agent_config {
                Value::Object(map) => map,
                _ => return false,
            };
            if !obj.contains_key("model_name") {
                return false;
            }
            if !obj.contains_key("llm_config_params") {
                obj.insert("llm_config_params".to_string(), Value::Object(ConfigDict::new()));
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_temp(name: &str, content: &str) -> String {
        let path = std::env::temp_dir().join(format!("cfgfile_{}_{}.json", std::process::id(), name));
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(content.as_bytes()).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn load_filters_none_values() {
        let path = write_temp(
            "ok",
            r#"{"openai": {"planner_agent": {"model_name": "gpt-4o", "api_key": null, "nested": {"a": 1, "b": null}}, "nav_agent": {}}}"#,
        );
        let cfg = ConfigFileLoader::load_from_file(&path, None).unwrap();
        let provider = cfg.get("openai").unwrap().as_object().unwrap();
        let planner = provider.get("planner_agent").unwrap().as_object().unwrap();
        assert_eq!(planner.get("model_name").and_then(Value::as_str), Some("gpt-4o"));
        assert!(!planner.contains_key("api_key"));
        // nested dict filtered; empty dicts are dropped ("nested" kept, nav_agent kept empty)
        let nested = planner.get("nested").unwrap().as_object().unwrap();
        assert_eq!(nested.len(), 1);
        assert!(provider.contains_key("nav_agent"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn ref_key_filters_and_missing_key_errors() {
        let path = write_temp(
            "ref",
            r#"{"p1": {"planner_agent": {"model_name": "m1"}}, "p2": {"planner_agent": {"model_name": "m2"}}}"#,
        );
        let cfg = ConfigFileLoader::load_from_file(&path, Some("p2")).unwrap();
        assert_eq!(cfg.len(), 1);
        assert!(cfg.contains_key("p2"));

        let err = ConfigFileLoader::load_from_file(&path, Some("missing")).unwrap_err();
        assert_eq!(err.class(), "KeyError");
        assert!(err.message().contains("not found in the configuration file."));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn missing_file_and_bad_json_errors() {
        let err = ConfigFileLoader::load_from_file("/nonexistent/hercules_cfg.json", None).unwrap_err();
        assert_eq!(err.class(), "FileNotFoundError");
        assert!(err.message().contains("No such file or directory"));

        let path = write_temp("bad", "{not json");
        let err = ConfigFileLoader::load_from_file(&path, None).unwrap_err();
        assert_eq!(err.class(), "JSONDecodeError");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn validate_config_structure_mutates() {
        // Upstream validate_config_structure receives an AGENT-level dict
        // ({agent_name: agent_config}), not a provider-level one.
        let mut cfg: ConfigDict = crate::utils::py_json::parse(
            r#"{"planner_agent": {"model_name": "m"}}"#,
        )
        .unwrap()
        .as_object()
        .cloned()
        .unwrap();
        assert!(ConfigFileLoader::validate_config_structure(&mut cfg));
        let planner = cfg["planner_agent"].as_object().unwrap();
        assert!(planner.contains_key("llm_config_params"));

        let mut bad: ConfigDict =
            crate::utils::py_json::parse(r#"{"planner_agent": {}}"#)
                .unwrap()
                .as_object()
                .cloned()
                .unwrap();
        assert!(!ConfigFileLoader::validate_config_structure(&mut bad));

        let mut nonobj: ConfigDict =
            serde_json::json!({"planner_agent": 5}).as_object().cloned().unwrap();
        assert!(!ConfigFileLoader::validate_config_structure(&mut nonobj));
    }
}
