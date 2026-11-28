#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/utils/env_flags.py`.
//!
//! Small boolean feature flags read from the process environment.

const TRUE_VALUES: [&str; 4] = ["1", "true", "yes", "on"];

/// Return the boolean value of environment variable `name`.
///
/// Accepts `1`/`true`/`yes`/`on` (case-insensitive) as true. An unset or empty
/// variable returns `default`; any other value is false.
pub fn env_flag(name: &str) -> bool {
    env_flag_or(name, false)
}

/// `env_flag(name, default)` with explicit default.
pub fn env_flag_or(name: &str, default: bool) -> bool {
    match std::env::var(name) {
        Ok(raw) => {
            let t = raw.trim();
            if t.is_empty() {
                return default;
            }
            TRUE_VALUES.contains(&t.to_ascii_lowercase().as_str())
        }
        Err(_) => default,
    }
}

/// Return true when `SKIP_BROWSER` opts the run out of any browser launch.
pub fn should_skip_browser() -> bool {
    match std::env::var("SKIP_BROWSER") {
        Ok(raw) => {
            let t = raw.trim().to_ascii_lowercase();
            t == "1" || t == "true" || t == "yes"
        }
        Err(_) => false,
    }
}

/// `ENABLE_RUN_REPORTING`: write the markdown report next to the junit output.
pub fn run_reporting_enabled() -> bool {
    env_flag("ENABLE_RUN_REPORTING")
}

/// `ENABLE_FAILURE_BUNDLES`: copy per-failure evidence into `bundles/`.
pub fn failure_bundles_enabled() -> bool {
    env_flag("ENABLE_FAILURE_BUNDLES")
}

/// `ENABLE_RUN_HISTORY`: record runs/testcases in the run-history database.
pub fn run_history_enabled() -> bool {
    env_flag("ENABLE_RUN_HISTORY")
}

/// `ENABLE_FAILURE_CLASSIFICATION`: classify failed testcases.
pub fn failure_classification_enabled() -> bool {
    env_flag("ENABLE_FAILURE_CLASSIFICATION")
}

/// `ENABLE_OBSERVER_INVARIANTS`: fail a claimed pass on observed 5xx responses.
pub fn observer_invariants_enabled() -> bool {
    env_flag("ENABLE_OBSERVER_INVARIANTS")
}

/// `STRICT_VERDICT`: a scenario with no explicit assertion no longer passes.
pub fn strict_verdict_enabled() -> bool {
    env_flag("STRICT_VERDICT")
}

/// `STRICT_AGENTS_LLM_CONFIG`: missing/unparseable config raises instead of fallback.
pub fn strict_agents_llm_config_enabled() -> bool {
    env_flag("STRICT_AGENTS_LLM_CONFIG")
}

/// `STRICT_EXIT_CODE`: exit status 1 when any scenario failed or errored.
/// `EXIT_CODE_COMPAT=1` (the old escape hatch) still forces the legacy exit code.
pub fn strict_exit_code_enabled() -> bool {
    if let Ok(raw) = std::env::var("EXIT_CODE_COMPAT") {
        if raw.trim() == "1" {
            return false;
        }
    }
    env_flag("STRICT_EXIT_CODE")
}

/// `ENABLE_SELECTOR_RECORDING`: record observed alternative selectors into the
/// healing selector store.
pub fn selector_recording_enabled() -> bool {
    env_flag("ENABLE_SELECTOR_RECORDING")
}
