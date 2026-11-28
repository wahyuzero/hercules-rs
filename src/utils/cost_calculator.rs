#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/utils/cost_calculator.py`.
//!
//! Cost estimation helpers based on user-configured model pricing. All
//! pricing values are expressed in USD per 1M tokens:
//!
//! * A float pricing is a blended rate applied to all tokens (prompt +
//!   completion).
//! * A dict pricing splits the rates into "input" and "output" components
//!   (aliases "prompt" and "completion" are accepted).
//!
//! Adaptations (documented, semantics-preserving):
//!
//! * Upstream `float | dict | None` pricing maps onto `serde_json::Value`
//!   (`Number` for blended rates, `Object` for split rates, `String` accepted
//!   in the blended path exactly like `float("0.5")` upstream).
//! * `resolve_model_pricing` reads the agent config through the ported
//!   singleton [`AgentsLLMConfigManager`](crate::core::agents_llm_config_manager::AgentsLLMConfigManager)
//!   — upstream catches any exception from `get_instance().get_agent_config()`
//!   and continues; the port does the same on `Err`, with the upstream debug
//!   log text. The upstream falsy-dict check (`if not agent_cfg`) is
//!   reproduced as "all four config maps empty".
//! * Python `int(float)` truncation toward zero (`321.5 -> 321`) is kept;
//!   token counts beyond i64 saturate where Python would keep an arbitrary
//!   precision integer (documented deviation, unreachable for real usage).

use serde_json::{json, Value};

use crate::core::agent_config_types::{AgentConfig, STANDARD_AGENT_TYPES};
use crate::core::agents_llm_config_manager::AgentsLLMConfigManager;
use crate::{log_debug, log_warn};

const _TOKENS_PER_MILLION: f64 = 1_000_000.0;

/// Pricing may appear under the raw key ("model_pricing", as written in
/// config files/env) or the normalized key ("price", as stored in
/// model_config_params by AgentsLLMConfig.normalize_agent_config()).
const _PRICING_KEYS: [&str; 2] = ["price", "model_pricing"];

/// Python `repr(float)` — shortest round-trip digits.
fn python_repr_f64(x: f64) -> String {
    if x.is_nan() {
        return "nan".to_string();
    }
    if x.is_infinite() {
        return if x < 0.0 { "-inf".to_string() } else { "inf".to_string() };
    }
    let neg = x < 0.0 || (x == 0.0 && x.is_sign_negative());
    let a = x.abs();
    if a == 0.0 {
        return if neg { "-0.0".to_string() } else { "0.0".to_string() };
    }
    let sci = format!("{:e}", a);
    let (mant, exp_str) = match sci.split_once('e') {
        Some((m, e)) => (m.to_string(), e.to_string()),
        None => (sci.clone(), "0".to_string()),
    };
    let exp10: i64 = exp_str.parse().unwrap_or(0);
    let raw_digits: String = mant.chars().filter(|c| *c != '.').collect();
    let trimmed = raw_digits.trim_end_matches('0');
    let digits = if trimmed.is_empty() { "0" } else { trimmed };
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    if (-4..16).contains(&exp10) {
        if exp10 < 0 {
            out.push_str("0.");
            for _ in 0..(-exp10 - 1) {
                out.push('0');
            }
            out.push_str(digits);
        } else {
            // Positional form: the decimal point sits after exp10+1 digits
            // (mantissa is in d.ddd form).
            let point = (exp10 + 1) as usize;
            if digits.len() > point {
                out.push_str(&digits[..point]);
                out.push('.');
                out.push_str(&digits[point..]);
            } else {
                out.push_str(digits);
                for _ in 0..(point - digits.len()) {
                    out.push('0');
                }
                out.push_str(".0");
            }
        }
    } else {
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        out.push(if exp10 < 0 { '-' } else { '+' });
        let mag = exp10.abs();
        if mag < 10 {
            out.push('0');
        }
        out.push_str(&mag.to_string());
    }
    out
}

/// Python `repr()` of a JSON-decoded value (for log/warning texts).
fn python_repr(value: &Value) -> String {
    match value {
        Value::String(s) => {
            let use_double = s.contains('\'') && !s.contains('"');
            let quote = if use_double { '"' } else { '\'' };
            let mut out = String::with_capacity(s.len() + 2);
            out.push(quote);
            for c in s.chars() {
                match c {
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if c == quote => {
                        out.push('\\');
                        out.push(c);
                    }
                    c if (c as u32) < 0x20 => out.push_str(&format!("\\x{:02x}", c as u32)),
                    c => out.push(c),
                }
            }
            out.push(quote);
            out
        }
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else if let Some(f) = n.as_f64() {
                python_repr_f64(f)
            } else {
                n.to_string()
            }
        }
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(python_repr).collect();
            format!("[{}]", inner.join(", "))
        }
        Value::Object(map) => {
            let inner: Vec<String> = map
                .iter()
                .map(|(k, val)| format!("'{}': {}", k, python_repr(val)))
                .collect();
            format!("{{{}}}", inner.join(", "))
        }
    }
}

fn python_float_from_str(raw: &str) -> Option<f64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let cleaned: String = if s.contains('_') {
        let chars: Vec<char> = s.chars().collect();
        for (i, c) in chars.iter().enumerate() {
            if *c == '_' {
                let prev_digit = i > 0 && chars[i - 1].is_ascii_digit();
                let next_digit = i + 1 < chars.len() && chars[i + 1].is_ascii_digit();
                if !prev_digit || !next_digit {
                    return None;
                }
            }
        }
        s.replace('_', "")
    } else {
        s.to_string()
    };
    cleaned.parse::<f64>().ok()
}

fn number_value(f: f64) -> Value {
    // json.dumps shape is NaN/Infinity, not null.
    Value::Number(crate::utils::py_json::number_from_f64_py(f))
}

/// Convert a value to a finite float, or return None when it is not numeric.
///
/// Non-finite results ("nan"/"Infinity" strings, NaN/inf floats — json.load
/// accepts those literals) are rejected as missing so they cannot poison cost
/// math downstream.
pub fn _coerce_float(value: &Value) -> Option<f64> {
    let coerced: Option<f64> = match value {
        Value::Bool(_) => None,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i as f64)
            } else if let Some(u) = n.as_u64() {
                Some(u as f64)
            } else {
                n.as_f64()
            }
        }
        Value::String(s) => python_float_from_str(s),
        _ => None,
    };
    match coerced {
        Some(f) if f.is_finite() => Some(f),
        Some(_) => {
            log_warn!("[COST] Ignoring non-finite pricing value {}", python_repr(value));
            None
        }
        None => None,
    }
}

/// Safely convert a token count to int (e.g. "321.5" -> 321, garbage -> 0).
pub fn _coerce_token_count(value: &Value) -> i64 {
    match _coerce_float(value) {
        Some(f) => f.trunc() as i64,
        None => 0,
    }
}

/// Upstream `if not agent_cfg:` — an all-empty config dict is falsy.
fn agent_config_is_falsy(cfg: &AgentConfig) -> bool {
    cfg.model_config_params.is_empty()
        && cfg.llm_config_params.is_empty()
        && cfg.other_settings.is_empty()
        && cfg.extra.is_empty()
}

/// `AgentsLLMConfigManager.get_instance().get_agent_config(role_name)` with
/// the upstream catch-all: any exception -> debug log -> None.
fn try_get_agent_config(role_name: &str) -> Option<AgentConfig> {
    let manager = match AgentsLLMConfigManager::get_instance() {
        Ok(manager) => manager,
        Err(err) => {
            log_debug!("[COST] Could not load agent config for {}: {}", role_name, err);
            return None;
        }
    };
    match manager.get_agent_config(role_name) {
        Ok(cfg) => Some(cfg),
        Err(err) => {
            log_debug!("[COST] Could not load agent config for {}: {}", role_name, err);
            None
        }
    }
}

/// Resolve the user-configured `model_pricing` for an agent role.
///
/// * `role` — agent role name ("planner_agent", "nav_agent" or
///   "helper_agent"). When `None`, all standard roles are searched in order
///   and the first pricing found is returned.
///
/// Returns the configured pricing in USD per 1M tokens — either a JSON
/// number (blended rate for all tokens) or a JSON object with
/// "input"/"output" rates — or `None` when it is unset or the config manager
/// is unavailable.
pub fn resolve_model_pricing(role: Option<&str>) -> Option<Value> {
    let roles: Vec<&str> = match role {
        Some(role) => vec![role],
        None => STANDARD_AGENT_TYPES.iter().copied().collect(),
    };
    for role_name in roles {
        let agent_cfg = match try_get_agent_config(role_name) {
            Some(cfg) => cfg,
            None => continue,
        };
        if agent_config_is_falsy(&agent_cfg) {
            continue;
        }
        for (section, settings) in [
            ("model_config_params", &agent_cfg.model_config_params),
            ("other_settings", &agent_cfg.other_settings),
        ] {
            for key in _PRICING_KEYS {
                if !settings.contains_key(key) {
                    continue;
                }
                let value = &settings[key];
                if let Value::Object(dict) = value {
                    return Some(Value::Object(dict.clone()));
                }
                match _coerce_float(value) {
                    Some(coerced) => return Some(number_value(coerced)),
                    None => {
                        log_warn!("[COST] Ignoring invalid model_pricing {} for {}", python_repr(value), role_name);
                    }
                }
            }
            let _ = section;
        }
    }
    None
}

/// Estimate cost in USD from pricing expressed in USD per 1M tokens.
///
/// * `model_pricing` — either a JSON number (blended USD per 1M tokens
///   applied to all tokens) or a JSON object with "input"/"output" keys
///   (aliases "prompt"/"completion") holding USD per 1M tokens for each side.
/// * `prompt_tokens` / `completion_tokens` — token counts.
///
/// Returns the estimated cost in USD, `Some(0.0)` when the computed cost
/// overflows to a non-finite value, or `None` when the pricing is
/// non-positive or the dict pricing is invalid.
pub fn estimate_cost(model_pricing: &Value, prompt_tokens: i64, completion_tokens: i64) -> Option<f64> {
    if prompt_tokens < 0 || completion_tokens < 0 {
        return None;
    }
    // Python guards float(int) OverflowError (huge token counts) -> 0.0;
    // i64 always survives f64 conversion in Rust, so no guard is needed.
    let prompt_tokens_float = prompt_tokens as f64;
    let completion_tokens_float = completion_tokens as f64;

    let result = if let Value::Object(pricing) = model_pricing {
        let input_value = pricing
            .get("input")
            .unwrap_or_else(|| pricing.get("prompt").unwrap_or(&Value::Null));
        let output_value = pricing
            .get("output")
            .unwrap_or_else(|| pricing.get("completion").unwrap_or(&Value::Null));
        let input_rate = _coerce_float(input_value);
        let output_rate = _coerce_float(output_value);
        match (input_rate, output_rate) {
            (Some(input_rate), Some(output_rate))
                if input_rate >= 0.0 && output_rate >= 0.0 && input_rate + output_rate > 0.0 =>
            {
                (input_rate * prompt_tokens_float + output_rate * completion_tokens_float) / _TOKENS_PER_MILLION
            }
            _ => return None,
        }
    } else {
        let blended_rate = match _coerce_float(model_pricing) {
            Some(rate) if rate > 0.0 => rate,
            _ => return None,
        };
        blended_rate * (prompt_tokens_float + completion_tokens_float) / _TOKENS_PER_MILLION
    };

    // Guard against overflow (absurd pricing x huge token counts) so callers
    // never receive NaN/inf costs.
    if !result.is_finite() {
        log_warn!("[COST] Estimated cost is non-finite ({}); treating as 0.0", python_repr_f64(result));
        return Some(0.0);
    }
    Some(result)
}

/// Estimate cost in USD from a token-usage dict holding "prompt_tokens" and
/// "completion_tokens" counts.
///
/// Returns the estimated cost, or `None` when the pricing or the token counts
/// are invalid.
pub fn estimate_cost_for_tokens(model_pricing: &Value, tokens: &Value) -> Option<f64> {
    if !tokens.is_object() {
        return None;
    }
    let prompt_tokens = _coerce_token_count(tokens.get("prompt_tokens").unwrap_or(&json!(0)));
    let completion_tokens = _coerce_token_count(tokens.get("completion_tokens").unwrap_or(&json!(0)));
    estimate_cost(model_pricing, prompt_tokens, completion_tokens)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimate_cost_float_pricing_applies_to_total_tokens() {
        // 0.5 USD per 1M tokens blended over 2M tokens = 1.0 USD.
        let blended = json!(0.5);
        let cost = estimate_cost(&blended, 1_000_000, 1_000_000).unwrap();
        assert!((cost - 1.0).abs() < 1e-12);
        // Blended rate applies to prompt + completion combined.
        let blended = json!(2.0);
        let cost = estimate_cost(&blended, 100_000, 0).unwrap();
        assert!((cost - 0.2).abs() < 1e-12);
        let cost = estimate_cost(&blended, 0, 100_000).unwrap();
        assert!((cost - 0.2).abs() < 1e-12);
    }

    #[test]
    fn estimate_cost_dict_pricing_input_output_split() {
        let pricing = json!({"input": 1.0, "output": 3.0});
        let cost = estimate_cost(&pricing, 1_000_000, 1_000_000).unwrap();
        assert!((cost - 4.0).abs() < 1e-12);
        let cost = estimate_cost(&pricing, 500_000, 250_000).unwrap();
        assert!((cost - (0.5 + 0.75)).abs() < 1e-12);
    }

    #[test]
    fn estimate_cost_dict_pricing_accepts_aliases() {
        let pricing = json!({"prompt": 1.0, "completion": 3.0});
        let cost = estimate_cost(&pricing, 1_000_000, 1_000_000).unwrap();
        assert!((cost - 4.0).abs() < 1e-12);
        // Primary keys win over aliases when mixed.
        let pricing = json!({"input": 1.0, "prompt": 9.0, "completion": 3.0});
        let cost = estimate_cost(&pricing, 1_000_000, 1_000_000).unwrap();
        assert!((cost - 4.0).abs() < 1e-12);
    }

    #[test]
    fn estimate_cost_invalid_inputs_return_none() {
        // Non-positive float pricing.
        assert!(estimate_cost(&json!(0.0), 1_000, 1_000).is_none());
        assert!(estimate_cost(&json!(-1.0), 1_000, 1_000).is_none());
        // Non-numeric pricing.
        assert!(estimate_cost(&Value::Null, 1_000, 1_000).is_none());
        assert!(estimate_cost(&json!("abc"), 1_000, 1_000).is_none());
        // Invalid dict pricing: missing / non-numeric / negative rates.
        assert!(estimate_cost(&json!({}), 1_000, 1_000).is_none());
        assert!(estimate_cost(&json!({"input": 1.0}), 1_000, 1_000).is_none());
        assert!(estimate_cost(&json!({"input": "x", "output": 1.0}), 1_000, 1_000).is_none());
        assert!(estimate_cost(&json!({"input": -1.0, "output": 1.0}), 1_000, 1_000).is_none());
        assert!(estimate_cost(&json!({"input": 1.0, "output": -1.0}), 1_000, 1_000).is_none());
        // All-zero dict pricing is non-positive overall.
        assert!(estimate_cost(&json!({"input": 0, "output": 0}), 1_000, 1_000).is_none());
        // Negative token counts are rejected.
        assert!(estimate_cost(&json!(0.5), -1, 1_000).is_none());
        assert!(estimate_cost(&json!({"input": 1.0, "output": 1.0}), 1_000, -1).is_none());
    }

    #[test]
    fn estimate_cost_accepts_numeric_string_and_zero_output_rate() {
        let cost = estimate_cost(&json!("0.5"), 2_000_000, 0).unwrap();
        assert!((cost - 1.0).abs() < 1e-12);
        // Zero output rate is valid as long as the total pricing is positive.
        let pricing = json!({"input": 1.0, "output": 0});
        let cost = estimate_cost(&pricing, 1_000_000, 1_000_000).unwrap();
        assert!((cost - 1.0).abs() < 1e-12);
    }

    #[test]
    fn coerce_float_and_token_count_match_python() {
        assert_eq!(_coerce_float(&json!(0.5)), Some(0.5));
        assert_eq!(_coerce_float(&json!(7)), Some(7.0));
        assert_eq!(_coerce_float(&json!("0.5")), Some(0.5));
        assert_eq!(_coerce_float(&json!("321.5")), Some(321.5));
        assert_eq!(_coerce_float(&json!("nan")), None);
        assert_eq!(_coerce_float(&json!("inf")), None);
        assert_eq!(_coerce_float(&json!("1e999")), None);
        assert_eq!(_coerce_float(&json!(true)), None);
        assert_eq!(_coerce_float(&Value::Null), None);
        assert_eq!(_coerce_float(&json!([1.0])), None);
        assert_eq!(_coerce_token_count(&json!(321.5)), 321);
        assert_eq!(_coerce_token_count(&json!(-321.5)), -321);
        assert_eq!(_coerce_token_count(&json!("321.5")), 321);
        assert_eq!(_coerce_token_count(&json!("garbage")), 0);
        assert_eq!(_coerce_token_count(&Value::Null), 0);
    }

    #[test]
    fn estimate_cost_for_tokens_wrapper_and_invalids() {
        let tokens = json!({"prompt_tokens": 1_000_000, "completion_tokens": 1_000_000});
        let cost = estimate_cost_for_tokens(&json!(0.5), &tokens).unwrap();
        assert!((cost - 1.0).abs() < 1e-12);
        let cost = estimate_cost_for_tokens(&json!({"input": 1.0, "output": 3.0}), &tokens).unwrap();
        assert!((cost - 4.0).abs() < 1e-12);
        // Missing token counts coerce to 0 -> zero cost.
        let cost = estimate_cost_for_tokens(&json!(0.5), &json!({})).unwrap();
        assert!((cost - 0.0).abs() < 1e-12);
        // String token counts parse like Python.
        let cost = estimate_cost_for_tokens(&json!(0.5), &json!({"prompt_tokens": "1000000", "completion_tokens": "1000000"})).unwrap();
        assert!((cost - 1.0).abs() < 1e-12);
        // Non-dict tokens / invalid pricing -> None.
        assert!(estimate_cost_for_tokens(&json!(0.5), &Value::Null).is_none());
        assert!(estimate_cost_for_tokens(&Value::Null, &json!({"prompt_tokens": 1})).is_none());
    }

    #[test]
    fn resolve_model_pricing_unknown_role_is_none() {
        // An unknown role raises upstream inside get_agent_config -> caught ->
        // continue -> None after all roles are searched.
        assert!(resolve_model_pricing(Some("definitely_not_a_real_role_xyz")).is_none());
    }
}
