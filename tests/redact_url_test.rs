
use oxidized_hercules::utils::redact::redact_url;

#[test]
fn redact_url_strips_userinfo() {
    assert_eq!(
        redact_url("https://user:tok3n@secret-host.example.com/api?x=1#frag"),
        "https://secret-host.example.com/api?x=1#frag"
    );
    assert_eq!(
        redact_url("https://user:pass@[::1]:8443/x"),
        "https://[::1]:8443/x"
    );
}

#[test]
fn redact_url_keeps_urls_without_userinfo() {
    assert_eq!(
        redact_url("https://plain-host.example.com/a/b?q=1"),
        "https://plain-host.example.com/a/b?q=1"
    );
    assert_eq!(redact_url(""), "");
}

#[test]
fn redact_url_redacts_sensitive_query_values() {
    assert_eq!(
        redact_url("https://host.example.com/api?token=abc&page=1"),
        "https://host.example.com/api?token=[REDACTED]&page=1"
    );
    assert_eq!(
        redact_url("https://host.example.com/api?API_KEY=abc&x=1"),
        "https://host.example.com/api?API_KEY=[REDACTED]&x=1"
    );
    // URL-encoded values are replaced wholesale; non-sensitive params stay verbatim
    assert_eq!(
        redact_url("https://host.example.com/api?access_token=a%20b&next=%2Flogin"),
        "https://host.example.com/api?access_token=[REDACTED]&next=%2Flogin"
    );
    assert!(!redact_url("https://host.example.com/api?Signature=sekret&signature=also-sekret").contains("sekret"));
}

#[test]
fn redact_url_strips_userinfo_and_redacts_query_together() {
    assert_eq!(
        redact_url("https://user:pass@host.example.com/login?password=hunter2&page=1"),
        "https://host.example.com/login?password=[REDACTED]&page=1"
    );
}

#[test]
fn redact_url_fallback_redacts_query_on_unparsable_urls() {
    let redacted = redact_url("https://user:pass@[::1/path?token=sekret&page=1");
    assert!(!redacted.contains("user:pass"));
    assert!(!redacted.contains("sekret"));
    assert!(redacted.contains("token=[REDACTED]"));
    assert!(redacted.contains("page=1"));
}
