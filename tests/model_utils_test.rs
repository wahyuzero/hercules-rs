
use oxidized_hercules::utils::model_utils::adapt_llm_params_for_model;
use serde_json::{json, Value};

fn run(model: &str, params: Value) -> Value {
    let map = match params {
        Value::Object(m) => m,
        Value::Null => serde_json::Map::new(),
        _ => panic!("test helper expects object"),
    };
    Value::Object(adapt_llm_params_for_model(model, Some(&map)))
}

#[test]
fn claude_keeps_max_tokens_and_never_sets_legacy_name() {
    let p = run("claude-3-5-sonnet", json!({"max_tokens": 1024}));
    assert_eq!(p["max_tokens"], json!(1024));
    assert!(p.get("max_tokens_to_sample").is_none());
}

#[test]
fn claude_repairs_legacy_max_tokens_to_sample() {
    let p = run("anthropic/claude-3-opus", json!({"max_tokens_to_sample": 2048}));
    assert_eq!(p["max_tokens"], json!(2048));
    assert!(p.get("max_tokens_to_sample").is_none());
}

#[test]
fn claude_translates_max_completion_tokens_into_max_tokens() {
    let p = run("claude-sonnet-4", json!({"max_completion_tokens": 512}));
    assert_eq!(p["max_tokens"], json!(512));
    assert!(p.get("max_completion_tokens").is_none());
}

#[test]
fn claude_defaults_to_max_tokens_4096() {
    let p = run("claude-3-haiku", json!({}));
    assert_eq!(p["max_tokens"], json!(4096));
    assert!(p.get("max_tokens_to_sample").is_none());
}

#[test]
fn claude_prefers_max_tokens_over_legacy_name_when_both_present() {
    let p = run(
        "claude-3-5-sonnet",
        json!({"max_tokens": 800, "max_tokens_to_sample": 100}),
    );
    assert_eq!(p["max_tokens"], json!(800));
    assert!(p.get("max_tokens_to_sample").is_none());
}

#[test]
fn non_claude_models_keep_max_tokens() {
    let p = run("gpt-4o", json!({"max_tokens": 1234}));
    assert_eq!(p["max_tokens"], json!(1234));
    assert!(p.get("max_tokens_to_sample").is_none());
    assert!(p.get("max_completion_tokens").is_none());
}

#[test]
fn gpt5_still_converts_max_tokens_to_max_completion_tokens() {
    let p = run("gpt-5", json!({"max_tokens": 900}));
    assert_eq!(p["max_completion_tokens"], json!(900));
    assert!(p.get("max_tokens").is_none());
}
