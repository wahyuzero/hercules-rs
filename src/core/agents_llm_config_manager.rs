#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/core/agents_llm_config_manager.py`.
//!
//! Singleton manager for `AgentsLLMConfig` instances with change detection on
//! the global config (`config_version` + watched keys fingerprint).
//!
//! Reentrancy note: this module reads the global config through
//! `crate::config::read_global_view()`, which uses the thread-local snapshot
//! installed by `BaseConfigManager::get_langchain_cfg` when the caller
//! already holds the global config mutex.

use std::fmt;
use std::sync::{Mutex, MutexGuard, OnceLock};

use serde_json::{json, Value};

use crate::config::{
    bump_config_version, py_lower_of, py_str_value, py_truthy, read_global_view, ConfigDict,
};
use crate::core::agent_config_types::AgentConfig;
use crate::core::agents_llm_config::AgentsLLMConfig;
use crate::core::config_env_loader::ConfigEnvLoader;
use crate::core::config_file_loader::ConfigFileLoader;
use crate::core::config_portkey_loader::PortkeyConfigLoader;
use crate::utils::env_flags::strict_agents_llm_config_enabled;

/// Config keys the manager depends on. They are fingerprinted (together with
/// the global config version) so in-place edits via `get_config()` are
/// detected too.
const WATCHED_CONFIG_KEYS: [&str; 2] = ["AGENTS_LLM_CONFIG_FILE", "AGENTS_LLM_CONFIG_FILE_REF_KEY"];

#[derive(Debug, Clone)]
pub struct ManagerError {
    class: &'static str,
    message: String,
}

impl ManagerError {
    pub fn class(&self) -> &'static str {
        self.class
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ManagerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

fn value_error(message: impl Into<String>) -> ManagerError {
    ManagerError { class: "ValueError", message: message.into() }
}

fn runtime_error(message: impl Into<String>) -> ManagerError {
    ManagerError { class: "RuntimeError", message: message.into() }
}

fn any_error(e: &impl fmt::Display, class: &'static str) -> ManagerError {
    ManagerError { class, message: e.to_string() }
}

impl From<crate::core::agent_registry::RegistryError> for ManagerError {
    fn from(e: crate::core::agent_registry::RegistryError) -> Self {
        Self { class: e.class(), message: e.message().to_string() }
    }
}

impl From<crate::core::agents_llm_config::AgentsLLMConfigError> for ManagerError {
    fn from(e: crate::core::agents_llm_config::AgentsLLMConfigError) -> Self {
        Self { class: e.class(), message: e.message().to_string() }
    }
}

impl From<crate::config::ConfigError> for ManagerError {
    fn from(e: crate::config::ConfigError) -> Self {
        Self { class: e.class(), message: e.message().to_string() }
    }
}

/// Fingerprint of the global config: (config_version, watched key values).
type Fingerprint = (u64, Option<Value>, Option<Value>);

/// Singleton manager for `AgentsLLMConfig` instances.
///
/// The instance lives behind [`lock_instance`]/[`get_instance`]; upstream's
/// `RuntimeError("Use get_instance() instead")` constructor guard is
/// unrepresentable here (the constructor is private).
#[derive(Debug, Default)]
pub struct AgentsLLMConfigManager {
    config: Option<AgentsLLMConfig>,
    last_global_config_fingerprint: Option<Fingerprint>,
    portkey_loader: Option<PortkeyConfigLoader>,
}

static MANAGER: OnceLock<Mutex<AgentsLLMConfigManager>> = OnceLock::new();

fn manager_cell() -> &'static Mutex<AgentsLLMConfigManager> {
    MANAGER.get_or_init(|| {
        Mutex::new(AgentsLLMConfigManager {
            config: None,
            last_global_config_fingerprint: None,
            portkey_loader: Some(PortkeyConfigLoader::new()),
        })
    })
}

fn lock_manager_raw() -> MutexGuard<'static, AgentsLLMConfigManager> {
    match manager_cell().lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn watched_values(view: &ConfigDict) -> (Option<Value>, Option<Value>) {
    (
        view.get(WATCHED_CONFIG_KEYS[0]).cloned(),
        view.get(WATCHED_CONFIG_KEYS[1]).cloned(),
    )
}

impl AgentsLLMConfigManager {
    /// Get or create the singleton instance, reinitializing when the global
    /// config changed. Returns the locked manager guard.
    pub fn get_instance() -> Result<MutexGuard<'static, Self>, ManagerError> {
        let mut guard = lock_manager_raw();
        // Check if global config has changed.
        let (version, view) = read_global_view();
        let (watched0, watched1) = watched_values(&view);
        let fingerprint = (version, watched0, watched1);
        if guard.last_global_config_fingerprint != Some(fingerprint.clone()) {
            crate::log_info!("Global config changed, reinitializing AgentsLLMConfigManager");
            guard.last_global_config_fingerprint = Some(fingerprint);
            guard.initialize()?;
        }
        Ok(guard)
    }

    /// Set up agent configurations using a pre-loaded config dictionary
    /// (Dict priority in the Dict > File > Env hierarchy).
    pub fn setup_agent_config(
        loaded_config_dict: &ConfigDict,
        active_provider: &str,
    ) -> Result<(), ManagerError> {
        if !loaded_config_dict.contains_key(active_provider) {
            return Err(value_error(format!(
                "Active provider '{}' not found in configuration",
                active_provider
            )));
        }

        let result = Self::setup_inner(loaded_config_dict, active_provider);
        match result {
            Ok(()) => Ok(()),
            Err(e) => {
                let msg = format!("Failed to initialize agent configurations: {}", e.message);
                crate::log_error!("{}", msg);
                Err(runtime_error(msg))
            }
        }
    }

    fn setup_inner(
        loaded_config_dict: &ConfigDict,
        active_provider: &str,
    ) -> Result<(), ManagerError> {
        // Get or create manager instance.
        let mut manager = Self::get_instance()?;

        // Create and configure AgentsLLMConfig.
        let mut config = AgentsLLMConfig::new();

        // Register configurations for each provider.
        for (provider, configs) in loaded_config_dict {
            let agent_configs = match configs {
                Value::Object(map) => map,
                other => {
                    return Err(any_error(
                        &format!("'{}' object has no attribute 'items'", crate::config::py_type_name(other)),
                        "AttributeError",
                    ));
                }
            };
            // Filter out None values from each agent configuration.
            let mut filtered_configs = ConfigDict::new();
            for (agent, agent_config) in agent_configs {
                let entries = match agent_config {
                    Value::Object(map) => map,
                    other => {
                        return Err(any_error(
                            &format!("'{}' object has no attribute 'items'", crate::config::py_type_name(other)),
                            "AttributeError",
                        ));
                    }
                };
                let mut filtered_agent_config = ConfigDict::new();
                for (key, value) in entries {
                    if value.is_null() {
                        continue;
                    }
                    if let Value::Object(nested) = value {
                        // Handle nested dictionaries like llm_config_params.
                        let mut filtered_nested = ConfigDict::new();
                        for (nk, nv) in nested {
                            if !nv.is_null() {
                                filtered_nested.insert(nk.clone(), nv.clone());
                            }
                        }
                        filtered_agent_config.insert(key.clone(), Value::Object(filtered_nested));
                    } else {
                        filtered_agent_config.insert(key.clone(), value.clone());
                    }
                }
                filtered_configs.insert(agent.clone(), Value::Object(filtered_agent_config));
            }

            // Normalize and register the filtered configs.
            let mut normalized_configs = ConfigDict::new();
            for (agent, agent_config) in &filtered_configs {
                let normalized = config.normalize_agent_config_value(agent_config)?;
                normalized_configs.insert(
                    agent.clone(),
                    serde_json::to_value(normalized).unwrap_or(Value::Null),
                );
            }
            config.registry.register_provider(provider, &normalized_configs);
        }

        // Set the active provider.
        config.registry.set_active_provider(active_provider)?;

        // Set the configured instance.
        manager.config = Some(config);
        crate::log_info!(
            "Successfully initialized agent configurations with provider '{}'",
            active_provider
        );
        Ok(())
    }

    /// Initialize or reinitialize configuration.
    ///
    /// Follows the priority order File > Env. A missing or unparseable config
    /// file is logged and the environment config is used;
    /// `STRICT_AGENTS_LLM_CONFIG=true` fails fast instead.
    pub fn initialize(&mut self) -> Result<(), ManagerError> {
        let (_, global_config) = read_global_view();
        self.config = Some(AgentsLLMConfig::new());

        // Try loading from file first (File priority).
        let config_file = global_config.get("AGENTS_LLM_CONFIG_FILE").map(py_str_value);
        let config_ref_key = global_config.get("AGENTS_LLM_CONFIG_FILE_REF_KEY").map(py_str_value);

        let strict = strict_agents_llm_config_enabled();
        if let Some(cf) = &config_file {
            if !cf.is_empty() && !crate::config::py_exists(cf) {
                let message = format!(
                    "AGENTS_LLM_CONFIG_FILE is set to '{}' but the file does not exist.",
                    cf
                );
                if strict {
                    return Err(value_error(format!(
                        "{} Create the file or unset AGENTS_LLM_CONFIG_FILE to use environment configuration.",
                        message
                    )));
                }
                crate::log_warn!("{}. Falling back to environment variables.", message);
            }
        }

        if let Some(cf) = &config_file {
            if !cf.is_empty() && crate::config::py_exists(cf) {
                match self.load_from_file_flow(cf, config_ref_key.as_deref()) {
                    Ok(()) => return Ok(()),
                    Err(e) => {
                        if strict {
                            return Err(value_error(format!(
                                "Failed to load agents LLM config file '{}': {}",
                                cf,
                                e.message()
                            )));
                        }
                        crate::log_error!("Failed to load config from file: {}", e.message());
                        crate::log_info!("Falling back to environment variables");
                        self.config = Some(AgentsLLMConfig::new());
                    }
                }
            }
        }

        // Fall back to environment variables (Env priority).
        crate::log_info!("Loading config from environment variables");
        let env_config = ConfigEnvLoader::load_from_env()
            .map_err(|e| ManagerError { class: e.class(), message: e.message().to_string() })?;

        // Register the environment provider.
        if !env_config.is_empty() {
            if let Some(config) = self.config.as_mut() {
                config.register_provider("environment", &env_config)?;
                config.registry.set_active_provider("environment")?;
            }
            crate::log_info!("Successfully loaded configuration from environment variables");
        } else {
            crate::log_warn!("No environment configuration found");
        }
        Ok(())
    }

    /// The File-priority load flow (upstream `try` block in `initialize`).
    fn load_from_file_flow(
        &mut self,
        config_file: &str,
        config_ref_key: Option<&str>,
    ) -> Result<(), ManagerError> {
        crate::log_info!("Loading agent config from file: {}", config_file);
        if let Some(ref_key) = config_ref_key {
            crate::log_info!("Using reference key: {}", ref_key);
        }

        // Use ConfigFileLoader to load the file.
        let file_config = ConfigFileLoader::load_from_file(config_file, config_ref_key)
            .map_err(|e| ManagerError { class: e.class(), message: e.message().to_string() })?;

        let config = self.config.as_mut().ok_or_else(|| {
            runtime_error("Config not initialized. Call initialize() first.")
        })?;

        // Register all providers from the loaded config file, raising `AttributeError` on non-object stanzas.
        for (provider, configs) in &file_config {
            let mut normalized_configs = ConfigDict::new();
            let agent_map = match configs {
                Value::Object(agent_map) => agent_map,
                other => {
                    return Err(any_error(
                        &format!("'{}' object has no attribute 'items'", crate::config::py_type_name(other)),
                        "AttributeError",
                    ));
                }
            };
            for (agent_name, agent_config) in agent_map {
                let normalized = config.normalize_agent_config_value(agent_config)?;
                normalized_configs.insert(
                    agent_name.clone(),
                    serde_json::to_value(normalized).unwrap_or(Value::Null),
                );
            }
            config.registry.register_provider(provider, &normalized_configs);
        }

        // If a ref_key was specified, it becomes the active provider.
        // Otherwise, use the first provider.
        let active_provider = match config_ref_key {
            Some(ref_key) if file_config.contains_key(ref_key) => ref_key.to_string(),
            _ => file_config
                .keys()
                .next()
                .cloned()
                .ok_or_else(|| runtime_error("configuration file contained no providers"))?,
        };
        config.registry.set_active_provider(&active_provider)?;

        crate::log_info!(
            "Successfully loaded configuration from file with provider: {}",
            active_provider
        );
        Ok(())
    }

    /// Get the current configuration instance.
    pub fn get_config(&self) -> Result<&AgentsLLMConfig, ManagerError> {
        self.config
            .as_ref()
            .ok_or_else(|| runtime_error("Config not initialized. Call initialize() first."))
    }

    /// Get Portkey configuration from global config.
    fn get_portkey_config(&self) -> Result<ConfigDict, ManagerError> {
        let (_, global_config) = read_global_view();
        let mut portkey_config = ConfigDict::new();

        // Add strategy if configured.
        if let Some(strategy) = global_config.get("PORTKEY_STRATEGY") {
            if py_truthy(strategy) {
                portkey_config.insert("strategy".to_string(), strategy.clone());
            }
        }

        // Add cache settings if enabled.
        let cache_enabled = global_config
            .get("PORTKEY_CACHE_ENABLED")
            .cloned()
            .unwrap_or(Value::String(String::new()));
        if py_lower_of(&cache_enabled)? == "true" {
            portkey_config.insert("cache".to_string(), Value::Bool(true));

            // Add cache TTL if configured.
            if let Some(cache_ttl) = global_config.get("PORTKEY_CACHE_TTL") {
                if py_truthy(cache_ttl) {
                    match crate::config::int_from_value(cache_ttl) {
                        Ok(i) => {
                            portkey_config.insert("cache_ttl".to_string(), json!(i));
                        }
                        Err(_) => {
                            crate::log_warn!(
                                "Invalid PORTKEY_CACHE_TTL value: {}",
                                py_str_value(cache_ttl)
                            );
                        }
                    }
                }
            }
        }

        // Add retry count if configured.
        if let Some(retry_count) = global_config.get("PORTKEY_RETRY_COUNT") {
            if py_truthy(retry_count) {
                match crate::config::int_from_value(retry_count) {
                    Ok(i) => {
                        portkey_config.insert("retry_count".to_string(), json!(i));
                    }
                    Err(_) => {
                        crate::log_warn!(
                            "Invalid PORTKEY_RETRY_COUNT value: {}",
                            py_str_value(retry_count)
                        );
                    }
                }
            }
        }

        // Add timeout if configured.
        if let Some(timeout) = global_config.get("PORTKEY_TIMEOUT") {
            if py_truthy(timeout) {
                match crate::config::float_from_value(timeout) {
                    Ok(f) => {
                        portkey_config.insert(
                            "timeout".to_string(),
                            Value::Number(crate::utils::py_json::number_from_f64_py(f)),
                        );
                    }
                    Err(e) if e.class() == "OverflowError" => return Err(e.into()),
                    Err(_) => {
                        crate::log_warn!("Invalid PORTKEY_TIMEOUT value: {}", py_str_value(timeout));
                    }
                }
            }
        }

        // Add targets if configured.
        if let Some(targets) = global_config.get("PORTKEY_TARGETS") {
            if py_truthy(targets) {
                if let Value::String(s) = targets {
                    match crate::config::json_loads_py(s) {
                        Ok(v) => {
                            portkey_config.insert("targets".to_string(), v);
                        }
                        Err(_) => {
                            crate::log_warn!("Invalid PORTKEY_TARGETS JSON, skipping");
                        }
                    }
                }
            }
        }

        // Add guardrails if configured.
        if let Some(guardrails) = global_config.get("PORTKEY_GUARDRAILS") {
            if py_truthy(guardrails) {
                if let Value::String(s) = guardrails {
                    match crate::config::json_loads_py(s) {
                        Ok(v) => {
                            portkey_config.insert("guardrails".to_string(), v);
                        }
                        Err(_) => {
                            crate::log_warn!("Invalid PORTKEY_GUARDRAILS JSON, skipping");
                        }
                    }
                }
            }
        }

        Ok(portkey_config)
    }

    /// Apply Portkey transformation to an agent configuration if Portkey is
    /// enabled. On any failure the original config is returned (upstream
    /// catches and logs).
    fn transform_config_with_portkey(&self, config: &AgentConfig) -> Result<AgentConfig, ManagerError> {
        let enabled = crate::config::global_view_is_portkey_enabled()?;
        if !enabled || self.portkey_loader.is_none() {
            return Ok(config.clone());
        }

        let portkey_api_key = match crate::config::global_view_portkey_api_key() {
            Some(k) => k,
            None => {
                crate::log_warn!("Portkey is enabled but no API key is provided");
                return Ok(config.clone());
            }
        };

        let outcome: Result<AgentConfig, ManagerError> = (|| {
            let loader = match self.portkey_loader.as_ref() {
                Some(l) => l,
                None => return Ok(config.clone()),
            };
            // Convert AgentConfig to dict for transformation.
            let mut config_dict = ConfigDict::new();
            config_dict.insert(
                "model_config_params".to_string(),
                Value::Object(config.model_config_params.clone()),
            );
            config_dict.insert(
                "llm_config_params".to_string(),
                Value::Object(config.llm_config_params.clone()),
            );
            config_dict.insert("other_settings".to_string(), Value::Object(config.other_settings.clone()));

            // Check if there's a portkey_config in other_settings.
            let mut portkey_config = match config.other_settings.get("portkey_config") {
                Some(Value::Object(m)) => m.clone(),
                _ => ConfigDict::new(),
            };

            // If no portkey_config in other_settings, get from global config.
            if portkey_config.is_empty() {
                portkey_config = self.get_portkey_config()?;
            }

            // Apply Portkey transformation.
            let transformed = loader
                .transform_config(&config_dict, &portkey_api_key, Some(&portkey_config))
                .map_err(|e| ManagerError { class: e.class(), message: e.message().to_string() })?;

            // Create new AgentConfig from transformed dict.
            Ok(AgentConfig {
                model_config_params: transformed
                    .get("model_config_params")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default(),
                llm_config_params: transformed
                    .get("llm_config_params")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default(),
                other_settings: transformed
                    .get("other_settings")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default(),
                extra: ConfigDict::new(),
            })
        })();

        match outcome {
            Ok(cfg) => Ok(cfg),
            Err(e) => {
                crate::log_error!("Failed to apply Portkey transformation: {}", e.message);
                Ok(config.clone())
            }
        }
    }

    /// Get configuration for a specific agent (Portkey-transformed when
    /// enabled). Falls back to the environment-derived config for missing
    /// roles under partial provider stanzas.
    pub fn get_agent_config(&self, agent_name: &str) -> Result<AgentConfig, ManagerError> {
        let config = self
            .config
            .as_ref()
            .ok_or_else(|| runtime_error("Config not initialized. Call initialize() first."))?;

        let mut agent_cfg = config.get_agent_config(agent_name, None)?;
        if agent_cfg.is_none() {
            // Partial provider stanzas fall back to the environment-derived
            // config for the missing role instead of raising mid-run.
            let active_provider = config.get_active_provider();
            crate::log_warn!(
                "No configuration for agent '{}' under provider '{}'; falling back to environment-derived config",
                agent_name,
                active_provider.as_deref().unwrap_or("None")
            );
            let env_config = ConfigEnvLoader::load_from_env()
                .map_err(|e| ManagerError { class: e.class(), message: e.message().to_string() })?;
            if let Some(env_cfg_value) = env_config.get(agent_name) {
                if py_truthy(env_cfg_value) {
                    if let Some(env_obj) = env_cfg_value.as_object() {
                        agent_cfg = Some(config.normalize_agent_config(env_obj)?);
                    }
                }
            }
            if agent_cfg.is_none() {
                return Err(value_error(format!("No configuration found for agent: {}", agent_name)));
            }
        }
        let config_value = match agent_cfg {
            Some(cfg) => cfg,
            None => {
                return Err(value_error(format!(
                    "No configuration found for agent: {}",
                    agent_name
                )));
            }
        };

        // Check if Portkey is enabled.
        if crate::config::global_view_is_portkey_enabled()? {
            crate::log_info!("Applying Portkey transformation to agent config: {}", agent_name);

            // Apply Portkey transformation if enabled.
            let portkey_config = self.transform_config_with_portkey(&config_value)?;

            // Log the provider being used.
            if portkey_config.other_settings.contains_key("is_portkey_enabled") {
                let (_, global_config) = read_global_view();
                let llm_api_type_default = global_config
                    .get("LLM_MODEL_API_TYPE")
                    .cloned()
                    .unwrap_or(Value::String("openai".to_string()));
                let model_api_type = portkey_config
                    .model_config_params
                    .get("api_type")
                    .cloned()
                    .unwrap_or(llm_api_type_default.clone());
                let provider = portkey_config
                    .model_config_params
                    .get("provider")
                    .cloned()
                    .unwrap_or(llm_api_type_default);
                crate::log_info!(
                    "Using Portkey with API type: {}, provider: {}",
                    py_str_value(&model_api_type),
                    py_str_value(&provider)
                );
            }
            return Ok(portkey_config);
        }

        Ok(config_value)
    }

    /// Get the currently active provider (None when not initialized).
    pub fn get_active_provider(&self) -> Option<String> {
        self.config.as_ref().and_then(|c| c.get_active_provider())
    }

    /// Get the list of available agents.
    pub fn list_available_agents(&self) -> Result<Vec<String>, ManagerError> {
        Ok(self
            .config
            .as_ref()
            .ok_or_else(|| runtime_error("Config not initialized. Call initialize() first."))?
            .list_available_agents(None)?)
    }

    /// Get the list of available providers.
    pub fn list_providers(&self) -> Result<Vec<String>, ManagerError> {
        Ok(self
            .config
            .as_ref()
            .ok_or_else(|| runtime_error("Config not initialized. Call initialize() first."))?
            .list_providers())
    }

    /// Reset the configuration state.
    pub fn reset(&mut self) {
        crate::log_info!("Resetting config state");
        self.config = None;
        self.last_global_config_fingerprint = None;
    }
}

/// Convenience: lock the manager singleton without change detection
/// (`get_instance` is the upstream entry point; this helper exists for
/// `reset`/tests).
pub fn lock_instance_raw() -> MutexGuard<'static, AgentsLLMConfigManager> {
    lock_manager_raw()
}

pub fn bump_version() -> u64 {
    bump_config_version()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Serialize manager tests: they share the process-wide singleton.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn reset_manager() -> std::sync::MutexGuard<'static, ()> {
        let guard = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let mut mgr = lock_manager_raw();
        mgr.reset();
        guard
    }

    #[test]
    fn get_config_before_init_is_runtime_error() {
        let _guard = reset_manager();
        let mgr_guard = lock_manager_raw();
        let err = mgr_guard.get_config().unwrap_err();
        assert_eq!(err.class(), "RuntimeError");
        assert_eq!(err.message(), "Config not initialized. Call initialize() first.");
    }

    #[test]
    fn initialize_falls_back_to_environment() {
        let _guard = reset_manager();
        let mut mgr_guard = lock_manager_raw();
        mgr_guard.initialize().unwrap();
        let cfg = mgr_guard.get_config().unwrap();
        assert_eq!(cfg.list_providers(), vec!["environment".to_string()]);
        assert_eq!(cfg.get_active_provider().as_deref(), Some("environment"));
        // all three standard agents share the environment config
        for agent in ["planner_agent", "nav_agent", "helper_agent"] {
            let agent_cfg = cfg.get_agent_config(agent, None).unwrap();
            assert!(agent_cfg.is_some(), "agent {} missing", agent);
        }
    }

    #[test]
    fn get_agent_config_after_initialize() {
        let _guard = reset_manager();
        let mut mgr_guard = lock_manager_raw();
        mgr_guard.initialize().unwrap();
        let cfg = mgr_guard.get_agent_config("planner_agent").unwrap();
        // env-derived defaults: temperature 0.0 for gpt-4o (gpt prefix)
        assert_eq!(
            cfg.llm_config_params.get("temperature").and_then(Value::as_f64),
            Some(0.0)
        );
        assert_eq!(
            cfg.model_config_params.get("model").and_then(Value::as_str),
            Some("gpt-4o")
        );
    }

    #[test]
    fn get_langchain_cfg_via_agents_file() {
        let _guard = reset_manager();
        let dir = std::env::temp_dir().join(format!("llmc_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("agents.json");
        std::fs::write(
            &cfg_path,
            r#"{"openai_gpt": {"planner_agent": {"model_name": "gpt-4o", "model_api_key": "sk", "llm_config_params": {"temperature": 0.2}}}}"#,
        )
        .unwrap();

        // Build a standalone manager (ignore_env) carrying the agents file
        // keys; get_langchain_cfg routes through AgentsLLMConfigManager.
        let mut base_cfg = ConfigDict::new();
        base_cfg.insert("AGENTS_LLM_CONFIG_FILE".to_string(), json!(cfg_path.to_string_lossy()));
        base_cfg.insert("AGENTS_LLM_CONFIG_FILE_REF_KEY".to_string(), json!("openai_gpt"));
        let mgr = crate::config::BaseConfigManager::new(base_cfg, true).unwrap();
        let cfg = mgr.get_langchain_cfg().unwrap();
        assert_eq!(cfg.get("model").and_then(Value::as_str), Some("gpt-4o"));
        assert_eq!(cfg.get("api_key").and_then(Value::as_str), Some("sk"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn setup_agent_config_unknown_provider_errors() {
        let _guard = reset_manager();
        let loaded: ConfigDict = serde_json::from_value(json!({
            "prov": {"planner_agent": {"model_name": "m"}}
        }))
        .unwrap();
        let err = AgentsLLMConfigManager::setup_agent_config(&loaded, "other").unwrap_err();
        assert_eq!(err.class(), "ValueError");
        assert_eq!(err.message(), "Active provider 'other' not found in configuration");
    }

    #[test]
    fn setup_agent_config_non_dict_provider_wraps_attribute_error() {
        // wraps it as RuntimeError (no silent coercion).
        let _guard = reset_manager();
        let loaded: ConfigDict = serde_json::from_value(json!({
            "prov": [1, 2]
        }))
        .unwrap();
        let err = AgentsLLMConfigManager::setup_agent_config(&loaded, "prov").unwrap_err();
        assert_eq!(err.class(), "RuntimeError");
        assert_eq!(
            err.message(),
            "Failed to initialize agent configurations: 'list' object has no attribute 'items'"
        );
    }

    #[test]
    fn setup_agent_config_llm_params_list_wraps_type_error() {
        let _guard = reset_manager();
        let loaded: ConfigDict = serde_json::from_value(json!({
            "prov": {"planner_agent": {"llm_config_params": [1]}}
        }))
        .unwrap();
        let err = AgentsLLMConfigManager::setup_agent_config(&loaded, "prov").unwrap_err();
        assert_eq!(err.class(), "RuntimeError");
        // upstream wrapper uses str(original exc) → message only, no class
        assert_eq!(
            err.message(),
            "Failed to initialize agent configurations: object is not iterable"
        );
    }

    #[test]
    fn setup_agent_config_registers_and_activates() {
        let _guard = reset_manager();
        let loaded: ConfigDict = serde_json::from_value(json!({
            "prov": {"planner_agent": {"model_name": "claude-3", "llm_config_params": {"temperature": 0.7}}},
            "other": {"nav_agent": {"model_name": "m2"}}
        }))
        .unwrap();
        AgentsLLMConfigManager::setup_agent_config(&loaded, "prov").unwrap();
        let mgr_guard = lock_manager_raw();
        assert_eq!(mgr_guard.get_active_provider().as_deref(), Some("prov"));
        let cfg = mgr_guard.get_agent_config("planner_agent").unwrap();
        assert_eq!(cfg.model_config_params.get("model").and_then(Value::as_str), Some("claude-3"));
        assert_eq!(cfg.llm_config_params.get("temperature"), Some(&json!(0.7)));
        // provider not present as agent -> env fallback path
        let nav = mgr_guard.get_agent_config("nav_agent");
        // "nav_agent" not registered under prov -> falls back to env config
        assert!(nav.is_ok());
    }
}
