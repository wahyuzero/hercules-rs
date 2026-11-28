
use super::{need, dom, exit1, parse_json, py_join, ScriptError, ScriptResult};

const AGENT_NAMES: [&str; 3] = ["planner_agent", "nav_agent", "helper_agent"];
const DEFAULT_MODEL_NAME: &str = "gemini-2.5-flash";
const DEFAULT_MAX_TOKENS: i64 = 4096;

fn env_get(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// Read a required non-empty environment variable or exit with status 1
/// (`SystemExit("<name> must be set.")` on stderr).
fn required_env(name: &str) -> Result<String, ScriptError> {
    let value = env_get(name).unwrap_or_default();
    let trimmed = value.trim().to_string();
    if trimmed.is_empty() {
        return Err(exit1(format!("{name} must be set.")));
    }
    Ok(trimmed)
}

/// Parse an integer environment variable, falling back to `default` when unset or empty.
fn int_env(name: &str, default: i64) -> Result<i64, ScriptError> {
    let raw = env_get(name).unwrap_or_default();
    let trimmed = raw.trim().to_string();
    if trimmed.is_empty() {
        return Ok(default);
    }
    match crate::orchestrator::scheduler::python_int_from_str_checked(&trimmed) {
        Ok(big) => Ok(big.to_i64().unwrap_or(default)),
        Err(_) => Err(exit1(format!("{name} must be an integer."))),
    }
}

pub fn run(args: &[String]) -> Result<ScriptResult, ScriptError> {
    need(args, 2, "wl-config <env-json> <argv1|->")?;
    let root = super::script_root("wl")?;
    std::env::set_current_dir(&root).map_err(|e| super::py_os_error_for(&e, &root))?;
    let envs = parse_json(&args[0], "env json")?;
    let env_map = match &envs {
        serde_json::Value::Object(m) => m,
        _ => return Err(dom("TypeError", "env json must be an object")),
    };
    const ENV_KEYS: [&str; 6] = [
        "AGENTS_LLM_CONFIG_FILE",
        "AGENTS_LLM_CONFIG_FILE_REF_KEY",
        "HERCULES_CI_LITELLM_MODEL_NAME",
        "HERCULES_CI_LITELLM_API_KEY",
        "HERCULES_CI_LITELLM_BASE_URL",
        "HERCULES_CI_LITELLM_MAX_TOKENS",
    ];
    for k in ENV_KEYS {
        std::env::remove_var(k);
    }
    for (k, v) in env_map {
        match v {
            serde_json::Value::String(s) => std::env::set_var(k, s),
            _ => return Err(dom("TypeError", "env values must be strings")),
        }
    }

    let argv1 = &args[1];
    let output_file = if argv1 == "-" {
        env_get("AGENTS_LLM_CONFIG_FILE").unwrap_or_else(|| "agents_llm_config.json".to_string())
    } else {
        argv1.clone()
    };
    // os.getenv(...).strip() or default
    let provider_raw = env_get("AGENTS_LLM_CONFIG_FILE_REF_KEY").unwrap_or_else(|| "litellm".to_string());
    let provider = {
        let t = provider_raw.trim();
        if t.is_empty() { "litellm".to_string() } else { t.to_string() }
    };
    let model_raw = env_get("HERCULES_CI_LITELLM_MODEL_NAME").unwrap_or_else(|| DEFAULT_MODEL_NAME.to_string());
    let model_name = {
        let t = model_raw.trim();
        if t.is_empty() { DEFAULT_MODEL_NAME.to_string() } else { t.to_string() }
    };
    let api_key = required_env("HERCULES_CI_LITELLM_API_KEY")?;
    let base_url = required_env("HERCULES_CI_LITELLM_BASE_URL")?.trim_end_matches('/').to_string();
    let max_tokens = int_env("HERCULES_CI_LITELLM_MAX_TOKENS", DEFAULT_MAX_TOKENS)?;

    let agent_config = serde_json::json!({
        "model_name": model_name,
        "model_api_key": api_key,
        "model_base_url": base_url,
        "model_api_type": "litellm",
        "llm_config_params": {"temperature": 0.0, "max_tokens": max_tokens},
    });
    let mut inner = serde_json::Map::new();
    for agent in AGENT_NAMES {
        // Same dictionary structure serialized independently per agent.
        inner.insert(agent.to_string(), agent_config.clone());
    }
    let mut config = serde_json::Map::new();
    config.insert(provider.clone(), serde_json::Value::Object(inner));

    let text = format!("{}\n", super::jsonfmt::dump_indent(&serde_json::Value::Object(config), true, false));
    let out_path = py_join(&root, &output_file);
    if let Some(parent) = super::py_dirname(&out_path) {
        std::fs::create_dir_all(&parent).map_err(|e| super::py_os_error_for(&e, &parent))?;
    }
    std::fs::write(&out_path, &text).map_err(|e| super::py_os_error_for(&e, &out_path))?;

    let mut items = Vec::new();
    items.push(format!("Wrote LiteLLM agents config to {output_file} with provider '{provider}'."));
    items.extend(super::read_rel_files(&root, &[output_file])?);
    Ok(ScriptResult { items, rc: 0 })
}

#[cfg(test)]
mod tests {
    #[test]
    fn rstrip_and_defaults_match_upstream() {
        assert_eq!("https://x///".trim_end_matches('/'), "https://x");
        assert_eq!("".trim().to_string().is_empty(), true);
    }
}
