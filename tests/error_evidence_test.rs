
use oxidized_hercules::utils::error_evidence::{redact_error_text, safe_tool_args};
use serde_json::json;

fn red(s: &str) -> String {
    redact_error_text(s)
}

#[test]
fn bearer_tokens_are_redacted() {
    let redacted = red("request failed with bearer xyz_123-token");
    assert!(redacted.contains("Bearer ***"));
    assert!(!redacted.contains("xyz_123-token"));

    // A header-style line collapses to a single marker: the whole value
    // (keyword included) is replaced once the token itself is redacted.
    let redacted_header = red("Authorization: Bearer eyJhbGciOi.J9.abc");
    assert!(!redacted_header.contains("eyJhbGciOi"));
    assert!(redacted_header.contains("***"));
}

#[test]
fn sk_style_keys_are_redacted() {
    let redacted = red("Authentication failed for key sk-abc123def456ghi");
    assert!(!redacted.contains("sk-abc123def456ghi"));
    assert!(redacted.contains("sk-***"));
}

#[test]
fn credential_assignments_are_redacted() {
    let cases = [
        "password=hunter2",
        "db_password: hunter2", // word match inside compound key
        "\"token\": \"super-secret-value\"",
        "secret: 'shh'",
        "api_key = abc123",
    ];
    for text in cases {
        let redacted = red(text);
        assert!(
            !redacted.contains("hunter2")
                && !redacted.contains("super-secret-value")
                && !redacted.contains("shh")
                && !redacted.contains("abc123"),
            "leak in {text}: {redacted}"
        );
    }
}

#[test]
fn authorization_header_values_are_fully_redacted() {
    let redacted = red("Authorization: Basic dXNlcjpwYXNz");
    assert!(!redacted.contains("dXNlcjpwYXNz"));
    assert!(!redacted.contains("Basic"));
    assert!(redacted.starts_with("Authorization: ***"));

    let redacted_proxy = red("Proxy-Authorization: NTLM dG9rZW4gdG9rZW4=");
    assert!(!redacted_proxy.contains("dG9rZW4"));
    assert!(redacted_proxy.starts_with("Proxy-Authorization: ***"));

    let redacted_token = red("X-Auth-Token: abc123 def456");
    assert!(!redacted_token.contains("abc123") && !redacted_token.contains("def456"));

    assert_eq!(red(&redacted), redacted, "redaction must be idempotent");
}

#[test]
fn traceback_prefixed_authorization_header_is_fully_redacted() {
    let redacted = red("RuntimeError: Authorization: Basic dXNlcjpwYXNz");
    assert!(!redacted.contains("dXNlcjpwYXNz"));
    assert!(!redacted.contains("Basic"));
    assert!(redacted.contains("Authorization: ***"));
    assert_eq!(red(&redacted), redacted, "redaction must be idempotent");
}

#[test]
fn json_inline_authorization_value_is_redacted() {
    let redacted = red("{\"Authorization\": \"Basic dXNlcjpwYXNz\"}");
    assert!(!redacted.contains("dXNlcjpwYXNz"));
    assert!(redacted.contains("Authorization"));
    assert_eq!(red(&redacted), redacted, "redaction must be idempotent");
}

#[test]
fn url_userinfo_is_redacted() {
    let redacted = red("could not connect to postgres://admin:s3cr3t@db.host/prod");
    assert!(!redacted.contains("s3cr3t") && !redacted.contains("admin"));
    assert!(redacted.contains("db.host/prod"));
    assert_eq!(red(&redacted), redacted, "redaction must be idempotent");
}

#[test]
fn private_key_assignments_are_redacted() {
    let redacted = red("loaded private_key = MIIEpAIBAAKCAQEA");
    assert!(!redacted.contains("MIIEpAIBAAKCAQEA"));
    assert!(redacted.contains("private_key = ***"));
    assert_eq!(red(&redacted), redacted, "redaction must be idempotent");
}

#[test]
fn redaction_does_not_mangle_ordinary_text() {
    let text = "Connection to database failed after 3 retries (timeout=30s, max_tokens=4096)";
    assert_eq!(red(text), text);
}

#[test]
fn safe_tool_args_masks_sensitive_keys_recursively() {
    let args = json!({
        "url": "https://example.test/login",
        "password": "hunter2",
        "api-key": "abcd1234",
        "headers": {"Authorization": "Bearer xyz", "Accept": "application/json"},
        "nested": {"access_token": "t0k3n", "visible": "keep me"},
        "items": [{"cookie": "session=1"}, "plain"]
    });
    let masked = safe_tool_args(&args).unwrap();
    let s = masked.to_string();
    assert!(!s.contains("hunter2") && !s.contains("abcd1234") && !s.contains("Bearer xyz") && !s.contains("t0k3n") && !s.contains("session=1"));
    assert!(s.contains("keep me") && s.contains("plain") && s.contains("example.test"));
}
