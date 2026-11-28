#![forbid(unsafe_code)]

use serde_json::{Map, Value};

use crate::intelligence::HerculesError;
use crate::utils::response_parser::parse_response;

// ---------------------------------------------------------------------------
// parse_agent_response (llm_helper.py L419-444)
// ---------------------------------------------------------------------------

/// Port of `parse_agent_response`: parse planner/helper agent JSON response
/// fields with the upstream defaults. Parse failures yield `{}` (the upstream
/// `except Exception: return {}`; `parse_response` itself never raises).
pub fn parse_agent_response(content: &str) -> Value {
    let parsed = parse_response(content);
    let obj = match parsed.as_object() {
        Some(obj) => obj,
        // `content_json.get(...)` on a non-mapping raises AttributeError,
        // caught by the same handler → {}.
        None => return Value::Object(Map::new()),
    };
    let mut out = Map::new();
    out.insert(
        "next_step".to_string(),
        obj.get("next_step").cloned().unwrap_or(Value::Null),
    );
    out.insert("plan".to_string(), obj.get("plan").cloned().unwrap_or(Value::Null));
    out.insert(
        "target_helper".to_string(),
        obj.get("target_helper")
            .cloned()
            .unwrap_or(Value::String("Not_Applicable".to_string())),
    );
    out.insert(
        "terminate".to_string(),
        obj.get("terminate").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "final_response".to_string(),
        obj.get("final_response").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "is_assert".to_string(),
        obj.get("is_assert").cloned().unwrap_or(Value::Bool(false)),
    );
    out.insert(
        "is_passed".to_string(),
        obj.get("is_passed").cloned().unwrap_or(Value::Bool(false)),
    );
    out.insert(
        "assert_summary".to_string(),
        obj.get("assert_summary").cloned().unwrap_or(Value::String(String::new())),
    );
    out.insert(
        "is_terminated".to_string(),
        obj.get("is_terminated").cloned().unwrap_or(Value::Bool(false)),
    );
    out.insert(
        "is_completed".to_string(),
        obj.get("is_completed").cloned().unwrap_or(Value::Bool(false)),
    );
    if let Some(ef) = obj.get("execution_failure") {
        if !ef.is_null() {
            out.insert("execution_failure".to_string(), ef.clone());
        }
    }
    Value::Object(out)
}

// ---------------------------------------------------------------------------
// extract_planner_summary (llm_helper.py L467-512)
// ---------------------------------------------------------------------------

fn looks_like_planner_json(parsed: &Value) -> bool {
    match parsed.as_object() {
        Some(obj) => ["terminate", "next_step", "plan", "target_helper"]
            .iter()
            .any(|key| obj.contains_key(*key)),
        None => false,
    }
}

fn is_non_planner_content(content: &str) -> bool {
    let stripped = content.trim();
    if stripped.is_empty() {
        return true;
    }
    if stripped.starts_with("import ")
        || stripped.starts_with("from ")
        || stripped.starts_with("In []:")
        || stripped.starts_with("```python")
    {
        return true;
    }
    stripped.contains("def run_task") || stripped.contains("sync_playwright")
}

/// `str(msg.content or "")` — Python str() of the truthy content, else "".
fn py_str_of(value: &Value) -> String {
    if !crate::intelligence::pycompat::py_truthy(value) {
        return String::new();
    }
    match value {
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => crate::utils::py_json::py_repr_number(n),
        Value::Null => String::new(),
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(py_repr_of).collect();
            format!("[{}]", inner.join(", "))
        }
        Value::Object(map) => {
            let inner: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{}: {}", py_repr_of(&Value::String(k.clone())), py_repr_of(v)))
                .collect();
            format!("{{{}}}", inner.join(", "))
        }
    }
}

fn py_repr_of(value: &Value) -> String {
    match value {
        Value::String(s) => crate::intelligence::pycompat::py_repr_str(s),
        other => py_str_of(other),
    }
}

pub fn extract_planner_summary(messages: &Value) -> String {
    let mut termination_summary: Option<String> = None;
    let mut last_planner: Option<String> = None;
    let items: Vec<&Value> = match messages.as_array() {
        Some(items) => items.iter().collect(),
        None => return String::new(),
    };
    for msg in items.into_iter().rev() {
        let obj = match msg.as_object() {
            Some(obj) => obj,
            None => continue,
        };
        let mtype = obj.get("type").and_then(|t| t.as_str()).unwrap_or("");
        if mtype != "ai" {
            continue;
        }
        let tool_calls = obj.get("tool_calls").cloned().unwrap_or(Value::Null);
        if crate::intelligence::pycompat::py_truthy(&tool_calls) {
            continue;
        }
        let content = py_str_of(&obj.get("content").cloned().unwrap_or(Value::Null));
        let content = content.trim().to_string();
        let parsed = parse_response(&content);
        // Planner-JSON detection must run BEFORE the non-planner substring
        // heuristic: a terminal planner JSON that merely mentions e.g.
        // "sync_playwright" is still a planner decision and must never be
        // discarded.
        if looks_like_planner_json(&parsed) {
            last_planner = Some(content.clone());
            if parsed.as_object().and_then(|o| o.get("terminate")).and_then(|t| t.as_str()) == Some("yes") {
                termination_summary = Some(content);
                break;
            }
            continue;
        }
        if is_non_planner_content(&content) {
            continue;
        }
    }
    termination_summary.or(last_planner).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// resolve_provider_settings (llm_helper.py L112-213)
// ---------------------------------------------------------------------------

/// `_PROVIDER_DEFAULT_BASE_URLS` (llm_helper.py L113-120).
fn provider_default_base_url(api_type: &str) -> Option<&'static str> {
    match api_type {
        "google" | "gemini" => Some("https://generativelanguage.googleapis.com/v1beta/openai/"),
        "groq" => Some("https://api.groq.com/openai/v1"),
        "mistral" => Some("https://api.mistral.ai/v1"),
        "deepseek" => Some("https://api.deepseek.com"),
        "anthropic" => Some("https://api.anthropic.com/v1/"),
        _ => None,
    }
}

const DEFAULT_OLLAMA_BASE_URL: &str = "http://localhost:11434/v1";

/// `_MODEL_PREFIX_PROVIDERS` (llm_helper.py L121-122).
const MODEL_PREFIX_PROVIDERS: [(&str, &str); 2] = [("gemini", "google"), ("claude", "anthropic")];

const LOCAL_HOSTNAMES: [&str; 4] = [
    "localhost",
    "host.docker.internal",
    "host.containers.internal",
    "gateway.docker.internal",
];

/// `_first_config_value(model_config, *keys)`: first key whose value is not
/// None/"" (raw value, any JSON type).
fn first_config_value<'a>(model_config: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    let obj = model_config.as_object()?;
    for key in keys {
        match obj.get(*key) {
            None | Some(Value::Null) => continue,
            Some(Value::String(s)) if s.is_empty() => continue,
            Some(v) => return Some(v),
        }
    }
    None
}

/// Python `str(value)` for the scalar shapes a model config carries.
fn py_str_scalar(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Null => "None".to_string(),
        Value::Number(n) => crate::utils::py_json::py_repr_number(n),
        other => py_str_of(other),
    }
}

/// `_normalize_api_type(value)` (L149-152).
fn normalize_api_type(value: &Value) -> String {
    let s = match value {
        Value::Null => String::new(),
        other => py_str_scalar(other),
    };
    // str(value or "").strip().lower().replace("-", "_")
    let s = if crate::intelligence::pycompat::py_truthy(value) { s } else { String::new() };
    let s = s.trim().to_lowercase().replace('-', "_");
    if s == "azure_openai" {
        "azure".to_string()
    } else {
        s
    }
}

/// `_openai_endpoint_from_env()` (L154-155): an OpenAI-compatible gateway
/// configured through the environment.
fn openai_endpoint_from_env() -> bool {
    let truthy = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|v| !v.is_empty())
            .unwrap_or(false)
    };
    truthy("OPENAI_BASE_URL") || truthy("OPENAI_API_BASE")
}

/// Minimal `urllib.parse.urlparse` for the URL shapes the settings flow sees:
/// scheme split on `://`, netloc up to the first `/?#`, path up to `?#`.
struct ParsedUrl {
    scheme: String,
    netloc: String,
    path: String,
}

fn urlparse(url: &str) -> ParsedUrl {
    let (scheme, rest) = match url.split_once("://") {
        Some((scheme, rest)) if is_scheme(scheme) => (scheme.to_lowercase(), rest),
        _ => (String::new(), url),
    };
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    let (authority_path, _query_fragment) = rest.split_at(end);
    let (netloc, path) = match authority_path.find('/') {
        Some(idx) => (authority_path[..idx].to_string(), authority_path[idx..].to_string()),
        None => (authority_path.to_string(), String::new()),
    };
    ParsedUrl { scheme, netloc, path }
}

fn is_scheme(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '.' || c == '-')
}

/// `urlparse(url).hostname`: userinfo/port stripped, brackets removed,
/// lowercased; `None` (→ "") when there is no host.
fn url_hostname(netloc: &str) -> String {
    let host_part = match netloc.rfind('@') {
        Some(idx) => &netloc[idx + 1..],
        None => netloc,
    };
    let host = if host_part.starts_with('[') {
        match host_part.find(']') {
            Some(idx) => &host_part[1..idx],
            None => host_part,
        }
    } else {
        match host_part.rfind(':') {
            Some(idx) => &host_part[..idx],
            None => host_part,
        }
    };
    host.to_lowercase()
}

/// `_azure_endpoint_or_v1(base_url)` (L158-170): split an Azure URL into
/// (azure_endpoint, is_v1).
fn azure_endpoint_or_v1(base_url: Option<&str>) -> (Option<String>, bool) {
    let url = match base_url {
        None => return (None, false),
        Some(u) => u,
    };
    let parsed = urlparse(url);
    if parsed.path.trim_end_matches('/').ends_with("/openai/v1") {
        return (Some(url.to_string()), true);
    }
    if !parsed.scheme.is_empty() && !parsed.netloc.is_empty() {
        return (Some(format!("{}://{}", parsed.scheme, parsed.netloc)), false);
    }
    (Some(url.to_string()), false)
}

/// IPv4/IPv6 parse (Python `ipaddress.ip_address` for the shapes
/// `_is_local_host` sees; `None` = ValueError). Zone ids are split off by the
/// caller. IPv4-mapped IPv6 (`::ffff:a.b.c.d`) maps to its IPv4 form, like
/// the upstream `ipv4_mapped` coalescing.
fn parse_ip(host: &str) -> Option<(u128, bool)> {
    if host.contains(':') {
        let v6 = parse_ipv6(host)?;
        if (v6 >> 32) == 0xffff {
            return Some((v6 & 0xffff_ffff, false));
        }
        Some((v6, true))
    } else {
        parse_ipv4(host).map(|v| (v as u128, false))
    }
}

fn parse_ipv4(host: &str) -> Option<u32> {
    let mut value: u32 = 0;
    let mut parts = 0u32;
    for part in host.split('.') {
        let octet: u32 = part.parse().ok()?;
        // ipaddress rejects leading-zero octets and >255 values.
        if octet > 255 || (part.len() > 1 && part.starts_with('0')) {
            return None;
        }
        value = (value << 8) | octet;
        parts += 1;
    }
    if parts != 4 {
        return None;
    }
    Some(value)
}

/// One side of a `::` split: hex groups plus an optional embedded IPv4 tail
/// (2 groups), e.g. `ffff:192.168.0.1`.
fn parse_ipv6_side(s: &str) -> Option<(Vec<u128>, Option<u32>)> {
    if s.is_empty() {
        return Some((Vec::new(), None));
    }
    if s.contains('.') {
        let idx = s.rfind(':').map(|i| i + 1).unwrap_or(0);
        let (prefix, v4s) = s.split_at(idx);
        let v4 = parse_ipv4(v4s)?;
        let groups = if prefix.is_empty() { Vec::new() } else { hex_groups(prefix)? };
        return Some((groups, Some(v4)));
    }
    Some((hex_groups(s)?, None))
}

fn hex_groups(s: &str) -> Option<Vec<u128>> {
    let mut out = Vec::new();
    for g in s.split(':') {
        if g.is_empty() || g.len() > 4 || !g.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        out.push(u128::from_str_radix(g, 16).ok()?);
    }
    Some(out)
}

fn parse_ipv6(host: &str) -> Option<u128> {
    if host.matches("::").count() > 1 {
        return None;
    }
    let (head, tail) = match host.split_once("::") {
        Some((h, t)) => (h, Some(t)),
        None => (host, None),
    };
    let (head_groups, head_v4) = parse_ipv6_side(head)?;
    let (tail_groups, tail_v4) = match tail {
        Some(t) => parse_ipv6_side(t)?,
        None => (Vec::new(), None),
    };
    let explicit = head_groups.len()
        + tail_groups.len()
        + usize::from(head_v4.is_some()) * 2
        + usize::from(tail_v4.is_some()) * 2;
    let fill = if tail.is_none() {
        if explicit != 8 {
            return None;
        }
        0
    } else {
        // "::" stands for at least one zero group.
        if explicit >= 8 {
            return None;
        }
        8 - explicit
    };
    let mut value: u128 = 0;
    for g in &head_groups {
        value = (value << 16) | *g;
    }
    if let Some(v4) = head_v4 {
        value = (value << 16) | ((v4 >> 16) as u128);
        value = (value << 16) | ((v4 & 0xffff) as u128);
    }
    for _ in 0..fill {
        value = value << 16;
    }
    for g in &tail_groups {
        value = (value << 16) | *g;
    }
    if let Some(v4) = tail_v4 {
        value = (value << 16) | ((v4 >> 16) as u128);
        value = (value << 16) | ((v4 & 0xffff) as u128);
    }
    Some(value)
}

/// `_is_local_host(host)` (L124-142): loopback, container-host aliases,
/// `*.local` names and private/link-local addresses.
fn is_local_host(host: &str) -> bool {
    let host = host
        .trim()
        .trim_matches(|c| c == '[' || c == ']')
        .trim_end_matches('.')
        .to_lowercase();
    if host.is_empty() {
        return false;
    }
    if LOCAL_HOSTNAMES.contains(&host.as_str())
        || host.ends_with(".localhost")
        || host.ends_with(".local")
    {
        return true;
    }
    let addr_part = host.split('%').next().unwrap_or(&host);
    let (value, v6) = match parse_ip(addr_part) {
        Some(ip) => ip,
        None => return false,
    };
    if v6 {
        value == 0
            || value == 1
            || (value >> 112) >= 0xfc00 && (value >> 112) <= 0xfdff
            || (value >> 112) >= 0xfe80 && (value >> 112) <= 0xfebf
    } else {
        // 127/8, 0.0.0.0/32, 10/8, 172.16/12, 192.168/16, 169.254/16
        (value >> 24) == 127
            || value == 0
            || (value >> 24) == 10
            || (value >> 20) == 0xac1
            || (value >> 16) == 0xc0a8
            || (value >> 16) == 0xa9fe
    }
}

fn is_local_url(url: Option<&str>) -> bool {
    let url = match url {
        Some(u) if !u.is_empty() => u,
        _ => return false,
    };
    let parsed = urlparse(url);
    if parsed.netloc.is_empty() {
        return false;
    }
    let hostname = url_hostname(&parsed.netloc);
    if hostname.is_empty() {
        return false;
    }
    is_local_host(&hostname)
}

pub fn resolve_provider_settings(model_config: &Value, model_name: &str) -> Value {
    let api_type_value = first_config_value(model_config, &["api_type", "model_api_type"]);
    let mut api_type = normalize_api_type(api_type_value.unwrap_or(&Value::Null));
    let base_url_value = first_config_value(model_config, &["base_url", "model_base_url"]);
    let api_version_value = first_config_value(model_config, &["api_version", "model_api_version"]);
    let client_host_value = first_config_value(model_config, &["client_host", "model_client_host"]);
    let env_endpoint = openai_endpoint_from_env();
    let has_base_url = base_url_value.map(crate::intelligence::pycompat::py_truthy).unwrap_or(false);

    if api_type.is_empty() && !has_base_url && !env_endpoint {
        for (prefix, provider) in MODEL_PREFIX_PROVIDERS {
            if model_name.to_lowercase().starts_with(prefix) {
                api_type = provider.to_string();
                break;
            }
        }
    }

    let mut azure = api_type == "azure" && api_version_value.map(crate::intelligence::pycompat::py_truthy).unwrap_or(false);
    // Upstream keeps `base_url` bound from `_first_config_value(...)` — the
    // plain (non-azure/ollama) path passes the caller's value through
    // unchanged; only the azure/ollama/default branches recompute it
    let mut base_url: Option<String> = base_url_value
        .filter(|v| crate::intelligence::pycompat::py_truthy(v))
        .map(py_str_scalar);
    if azure {
        let raw = base_url_value
            .filter(|v| crate::intelligence::pycompat::py_truthy(v))
            .map(py_str_scalar);
        let (endpoint, is_v1) = azure_endpoint_or_v1(raw.as_deref());
        base_url = endpoint;
        azure = !is_v1;
    } else if api_type == "ollama" && !has_base_url {
        let host = client_host_value
            .filter(|v| crate::intelligence::pycompat::py_truthy(v))
            .map(py_str_scalar)
            .map(|h| {
                let h = h.trim().trim_end_matches('/').to_string();
                if !h.is_empty() && !h.contains("://") {
                    format!("http://{h}")
                } else {
                    h
                }
            });
        let host = match host {
            Some(h) if !h.is_empty() => {
                if h.ends_with("/v1") {
                    h
                } else {
                    format!("{h}/v1")
                }
            }
            _ => DEFAULT_OLLAMA_BASE_URL.to_string(),
        };
        base_url = Some(host);
    } else if !has_base_url && !env_endpoint {
        base_url = provider_default_base_url(&api_type).map(String::from);
    }

    let keyless = api_type == "ollama" || is_local_url(base_url.as_deref());

    let mut out = Map::new();
    out.insert("api_type".to_string(), Value::String(api_type));
    out.insert(
        "base_url".to_string(),
        base_url.map(Value::String).unwrap_or(Value::Null),
    );
    out.insert(
        "api_version".to_string(),
        api_version_value
            .filter(|v| crate::intelligence::pycompat::py_truthy(v))
            .map(py_str_scalar)
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    out.insert("azure".to_string(), Value::Bool(azure));
    out.insert("keyless".to_string(), Value::Bool(keyless));
    Value::Object(out)
}

// ---------------------------------------------------------------------------
// GraphChatResult (llm_helper.py L514-559)
// ---------------------------------------------------------------------------

pub struct GraphChatResult {
    pub messages: Value,
    pub terminate: String,
    pub last_helper_response: String,
}

/// `.get(key)` on a `parse_response` result — a non-mapping raises the
/// upstream AttributeError (uncaught inside the property).
fn dict_get<'a>(parsed: &'a Value, key: &str) -> Result<Option<&'a Value>, HerculesError> {
    match parsed.as_object() {
        Some(obj) => Ok(obj.get(key)),
        None => Err(HerculesError::attribute_error(format!(
            "'{}' object has no attribute 'get'",
            crate::intelligence::pycompat::py_type_name(parsed)
        ))),
    }
}

fn json_dumps_default(v: &Value) -> String {
    match v {
        Value::Null => "null".to_string(),
        Value::Bool(true) => "true".to_string(),
        Value::Bool(false) => "false".to_string(),
        Value::Number(n) => crate::utils::py_json::number_raw(n).to_string(),
        Value::String(s) => crate::intelligence::pycompat::json_quote_str(s, true),
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(json_dumps_default).collect();
            format!("[{}]", inner.join(", "))
        }
        Value::Object(map) => {
            let inner: Vec<String> = map
                .iter()
                .map(|(k, v)| {
                    format!("{}: {}", crate::intelligence::pycompat::json_quote_str(k, true), json_dumps_default(v))
                })
                .collect();
            format!("{{{}}}", inner.join(", "))
        }
    }
}

impl GraphChatResult {
    pub fn summary(&self) -> Result<String, HerculesError> {
        // 1) A terminal planner JSON wins.
        let planner_summary = extract_planner_summary(&self.messages);
        let planner_terminal = !planner_summary.is_empty() && {
            let parsed = parse_response(&planner_summary);
            dict_get(&parsed, "terminate")?.and_then(|t| t.as_str()) == Some("yes")
        };
        if planner_terminal {
            return Ok(planner_summary);
        }
        // 2) A terminal helper answer (PASS/FAIL verdict or terminate marker)
        // preserves the real test outcome even when the planner's latest
        // message is a non-terminal decision, provided the graph itself ended
        // (terminate == "yes"). Only a failure verdict is trusted when the
        // run was cut short (terminate == "no").
        let helper_result = parse_response(&self.last_helper_response);
        let helper_terminal = dict_get(&helper_result, "terminate")?.and_then(|t| t.as_str()) == Some("yes");
        if helper_terminal {
            let is_assert = dict_get(&helper_result, "is_assert")?.map(|v| v == &Value::Bool(true)).unwrap_or(false);
            let is_passed = dict_get(&helper_result, "is_passed")?.map(|v| v == &Value::Bool(false)).unwrap_or(false);
            let helper_failed = is_assert && is_passed;
            if self.terminate == "yes" || helper_failed {
                return Ok(json_dumps_default(&helper_result));
            }
        }
        // 3) Non-terminal planner response.
        if !planner_summary.is_empty() {
            return Ok(planner_summary);
        }
        // 4) Generic completion message, preferring any helper text over a
        // placeholder when the graph terminated without planner JSON.
        if self.terminate == "yes" {
            let helper_response = self.last_helper_response.trim();
            if !helper_response.is_empty() {
                let mut obj = Map::new();
                obj.insert("terminate".to_string(), Value::String("yes".to_string()));
                obj.insert("final_response".to_string(), Value::String(helper_response.to_string()));
                return Ok(json_dumps_default(&Value::Object(obj)));
            }
            let mut obj = Map::new();
            obj.insert("terminate".to_string(), Value::String("yes".to_string()));
            obj.insert(
                "final_response".to_string(),
                Value::String("Test ended without planner JSON.".to_string()),
            );
            return Ok(json_dumps_default(&Value::Object(obj)));
        }
        Ok(String::new())
    }
}
