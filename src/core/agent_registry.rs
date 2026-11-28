#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/core/agent_registry.py`.
//!
//! Registry for managing agent configurations across different providers.
//! Provider/agent maps keep Python dict insertion order (serde_json's
//! `preserve_order` feature), so `list_providers`/`list_agents` match
//! upstream ordering exactly.

use std::fmt;

use serde_json::Value;

use crate::config::{py_list_repr, ConfigDict};
use crate::core::agent_config_types::AgentConfig;

#[derive(Debug, Clone)]
pub struct RegistryError {
    class: &'static str,
    message: String,
}

impl RegistryError {
    pub fn class(&self) -> &'static str {
        self.class
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for RegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

impl std::error::Error for RegistryError {}

fn value_error(message: impl Into<String>) -> RegistryError {
    RegistryError { class: "ValueError", message: message.into() }
}

fn runtime_error(message: impl Into<String>) -> RegistryError {
    RegistryError { class: "RuntimeError", message: message.into() }
}

/// Registry for managing agent configurations across different providers.
#[derive(Debug, Default, Clone)]
pub struct AgentRegistry {
    /// Insertion-ordered registry mapping provider -> (agent name -> config JSON).
    providers: ConfigDict,
    active_provider: Option<String>,
}

impl AgentRegistry {
    /// Initialize an empty registry.
    pub fn new() -> Self {
        Self { providers: ConfigDict::new(), active_provider: None }
    }

    /// Register a provider with its agent configurations.
    pub fn register_provider(&mut self, provider: &str, configs: &ConfigDict) {
        crate::log_info!("Registering provider: {} with {} agent configs", provider, configs.len());
        self.providers.insert(provider.to_string(), Value::Object(configs.clone()));
    }

    /// Set the active provider for agent configurations.
    ///
    /// Raises (`ValueError`) if the provider is not registered.
    pub fn set_active_provider(&mut self, provider: &str) -> Result<(), RegistryError> {
        if !self.providers.contains_key(provider) {
            let available: Vec<String> =
                self.providers.keys().cloned().collect();
            return Err(value_error(format!(
                "Provider {} not registered. Available providers: {}",
                provider,
                py_list_repr(&available)
            )));
        }
        crate::log_info!("Setting active provider to: {}", provider);
        self.active_provider = Some(provider.to_string());
        Ok(())
    }

    pub fn get_agent_config(
        &self,
        agent_name: &str,
        provider: Option<&str>,
    ) -> Result<Option<AgentConfig>, RegistryError> {
        let use_provider = match provider.or(self.active_provider.as_deref()) {
            Some(p) => p.to_string(),
            None => {
                return Err(runtime_error("No provider specified and no active provider set"));
            }
        };
        let provider_configs = self
            .providers
            .get(&use_provider)
            .ok_or_else(|| value_error(format!("Provider {} not registered", use_provider)))?;

        let config = provider_configs.get(agent_name);
        let config = match config {
            Some(v) => match serde_json::from_value::<AgentConfig>(v.clone()) {
                Ok(cfg) => Some(cfg),
                Err(_) => {
                    // Stored values are always AgentConfig-shaped objects; a
                    // malformed store maps to no-config (never a crash).
                    crate::log_warn!(
                        "No configuration found for agent {} in provider {}",
                        agent_name,
                        use_provider
                    );
                    None
                }
            },
            None => {
                crate::log_warn!(
                    "No configuration found for agent {} in provider {}",
                    agent_name,
                    use_provider
                );
                None
            }
        };
        Ok(config)
    }

    /// Get the list of registered providers (insertion order).
    pub fn list_providers(&self) -> Vec<String> {
        self.providers.keys().cloned().collect()
    }

    /// List available agents for a provider (insertion order).
    pub fn list_agents(&self, provider: Option<&str>) -> Result<Vec<String>, RegistryError> {
        let use_provider = match provider.or(self.active_provider.as_deref()) {
            Some(p) => p.to_string(),
            None => {
                return Err(runtime_error("No provider specified and no active provider set"));
            }
        };
        let provider_configs = self
            .providers
            .get(&use_provider)
            .ok_or_else(|| value_error(format!("Provider {} not registered", use_provider)))?;
        Ok(provider_configs.as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default())
    }

    /// Get the currently active provider.
    pub fn get_active_provider(&self) -> Option<String> {
        self.active_provider.clone()
    }

    /// Remove a provider and its configurations.
    pub fn clear_provider(&mut self, provider: &str) {
        if self.providers.remove(provider).is_some() {
            if self.active_provider.as_deref() == Some(provider) {
                self.active_provider = None;
            }
            crate::log_info!("Cleared provider: {}", provider);
        }
    }

    /// Remove all providers and configurations.
    pub fn clear_all(&mut self) {
        self.providers.clear();
        self.active_provider = None;
        crate::log_info!("Cleared all providers and configurations");
    }

    /// Direct read access to the raw provider map (used by
    /// `AgentsLLMConfigManager.setup_agent_config` style flows and tests).
    pub fn providers_raw(&self) -> &ConfigDict {
        &self.providers
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_config() -> ConfigDict {
        let mut cfg = ConfigDict::new();
        cfg.insert("model_name".to_string(), json!("gpt-4o"));
        cfg.insert("llm_config_params".to_string(), json!({"temperature": 0.2}));
        cfg
    }

    #[test]
    fn register_and_get_agent() {
        let mut registry = AgentRegistry::new();
        let mut configs = ConfigDict::new();
        configs.insert("planner_agent".to_string(), Value::Object(sample_config()));
        registry.register_provider("openai_gpt", &configs);
        registry.set_active_provider("openai_gpt").unwrap();

        // The registry returns stored dicts verbatim (Python dict round-trip):
        // non-TypedDict keys survive via the flattened `extra` map.
        let cfg = registry.get_agent_config("planner_agent", None).unwrap().unwrap();
        assert_eq!(cfg.extra.get("model_name").and_then(Value::as_str), Some("gpt-4o"));
        assert_eq!(cfg.llm_config_params.get("temperature").and_then(Value::as_f64), Some(0.2));
        assert_eq!(registry.list_providers(), vec!["openai_gpt".to_string()]);
        assert_eq!(registry.list_agents(None).unwrap(), vec!["planner_agent".to_string()]);

        // Re-serializing preserves the stored shape (verbatim round-trip).
        let back = serde_json::to_value(&cfg).unwrap();
        assert_eq!(back.get("model_name").and_then(Value::as_str), Some("gpt-4o"));
        assert!(back.get("llm_config_params").is_some());
    }

    #[test]
    fn set_active_provider_unregistered_is_value_error() {
        let mut registry = AgentRegistry::new();
        let err = registry.set_active_provider("nope").unwrap_err();
        assert_eq!(err.class(), "ValueError");
        assert_eq!(
            err.message(),
            "Provider nope not registered. Available providers: []"
        );
    }

    #[test]
    fn get_agent_without_provider_is_runtime_error() {
        let registry = AgentRegistry::new();
        let err = registry.get_agent_config("planner_agent", None).unwrap_err();
        assert_eq!(err.class(), "RuntimeError");
        assert_eq!(err.message(), "No provider specified and no active provider set");
    }

    #[test]
    fn clear_provider_resets_active() {
        let mut registry = AgentRegistry::new();
        let mut configs = ConfigDict::new();
        configs.insert("nav_agent".to_string(), Value::Object(sample_config()));
        registry.register_provider("p", &configs);
        registry.set_active_provider("p").unwrap();
        registry.clear_provider("p");
        assert_eq!(registry.list_providers(), Vec::<String>::new());
        assert_eq!(registry.get_active_provider(), None);
        // Clearing an unknown provider is a silent no-op upstream.
        registry.clear_provider("unknown");
    }
}
