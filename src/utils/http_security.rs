#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/utils/http_security.py` — shared HTTP
//! hardening for the network-facing Hercules services (MCP server,
//! dashboard).
//!
//! Policy (1:1 with upstream): services bind loopback by default; binding a
//! non-loopback address is refused unless a bearer token is configured; a
//! configured token is enforced on every request; a `Host` header allowlist
//! blocks DNS-rebinding attacks against loopback binds.
//!
//! Documented adaptations (ASGI transport exclusion):
//! - Upstream ships two ASGI middleware classes (`BearerTokenMiddleware`,
//!   `HostAllowlistMiddleware`) plus the `_send_text` responder. The pure
//!   decision logic they perform is ported as
//!   [`BearerTokenAuthorizer::authorized`] and [`host_allowed`]; the ASGI
//!   `scope/receive/send` glue (status-code responses, websocket close
//!   frames, app delegation) is transport-excluded and lives with the
//!   server crate that mounts these checks.
//! - `hmac.compare_digest` is reproduced as a branch-free accumulation
//!   compare over equal-length byte strings.
//! - base64 decoding follows `base64.b64decode(..., validate=True)`:
//!   non-alphabet characters (including newlines) reject the credential.

use std::collections::HashSet;
use std::fmt;

use crate::utils::url_guard::{parse_ip, IpAddress, IpParseError};

pub const MIN_REMOTE_TOKEN_LENGTH: usize = 16;
pub const LOOPBACK_NAMES: [&str; 3] = ["localhost", "127.0.0.1", "::1"];
const WILDCARD_HOSTS: [&str; 3] = ["0.0.0.0", "::", ""];

/// `InsecureBindError(RuntimeError)` — a service would be exposed beyond
/// loopback without authentication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InsecureBindError {
    pub message: String,
}

impl fmt::Display for InsecureBindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "InsecureBindError: {}", self.message)
    }
}

impl std::error::Error for InsecureBindError {}

/// `ValueError` raised by the bearer-token middleware constructor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmptyTokenError {
    pub message: String,
}

impl fmt::Display for EmptyTokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ValueError: {}", self.message)
    }
}

impl std::error::Error for EmptyTokenError {}

/// `is_loopback_host(host)` — true for `localhost` and loopback IP literals
/// (127.0.0.0/8, ::1).
pub fn is_loopback_host(host: &str) -> bool {
    let value = (host.is_empty())
        .then(String::new)
        .unwrap_or_else(|| host.to_string())
        .trim()
        .trim_matches(|c| c == '[' || c == ']')
        .to_lowercase();
    if value == "localhost" || value.ends_with(".localhost") {
        return true;
    }
    match parse_ip(&value) {
        Ok(ip) => ip.is_loopback(),
        Err(_) => false,
    }
}

/// `is_wildcard_host(host)`.
pub fn is_wildcard_host(host: &str) -> bool {
    let value = if host.is_empty() {
        String::new()
    } else {
        host.trim().trim_matches(|c| c == '[' || c == ']').to_string()
    };
    WILDCARD_HOSTS.contains(&value.as_str())
}

/// `normalize_token(raw)` — strip whitespace; empty means "no token".
pub fn normalize_token(raw: Option<&str>) -> Option<String> {
    let token = raw.unwrap_or("").trim().to_string();
    if token.is_empty() {
        None
    } else {
        Some(token)
    }
}

/// `enforce_bind_policy(service, host, token, token_env)` — refuse to expose
/// `service` on a non-loopback host without a sufficiently long token.
///
/// Upstream tests RAW truthiness (`if not token`) and RAW `len(token)`:
/// `normalize_token` is NOT applied here, so a whitespace-only token is
/// truthy (-> "too short" message) and surrounding whitespace counts
/// towards the 16-char minimum.
pub fn enforce_bind_policy(
    service: &str,
    host: &str,
    token: Option<&str>,
    token_env: &str,
) -> Result<(), InsecureBindError> {
    if is_loopback_host(host) {
        return Ok(());
    }
    // Python `if not token:` — None and the empty string are falsy; any
    // other string (including whitespace-only) is truthy.
    let raw_token = token.unwrap_or("");
    if raw_token.is_empty() {
        return Err(InsecureBindError {
            message: format!(
                "Refusing to bind {} to non-loopback host {} without authentication. Set {} to a random secret (>= {} chars), or bind 127.0.0.1.",
                service,
                crate::utils::model_utils::python_repr_str(host),
                token_env,
                MIN_REMOTE_TOKEN_LENGTH
            ),
        });
    }
    // Python `len(token)` — codepoint count of the raw token.
    if raw_token.chars().count() < MIN_REMOTE_TOKEN_LENGTH {
        return Err(InsecureBindError {
            message: format!(
                "{} is too short for a non-loopback bind of {} (need >= {} chars).",
                token_env, service, MIN_REMOTE_TOKEN_LENGTH
            ),
        });
    }
    Ok(())
}

/// `parse_csv(raw)` — comma-separated, whitespace-trimmed, empties dropped.
pub fn parse_csv(raw: Option<&str>) -> Vec<String> {
    (raw.unwrap_or(""))
        .split(',')
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty())
        .collect()
}

/// `_host_without_port(host_header)` — port-less lowercase host.
pub fn host_without_port(host_header: &str) -> String {
    let value = (host_header.is_empty())
        .then(String::new)
        .unwrap_or_else(|| host_header.to_string())
        .trim()
        .to_lowercase();
    if value.starts_with('[') {
        // [::1]:8000
        match value.find(']') {
            Some(end) => value[1..end].to_string(),
            None => value,
        }
    } else if value.matches(':').count() == 1 {
        value.split(':').next().unwrap_or(&value).to_string()
    } else {
        value
    }
}

/// `build_host_allowlist(bind_host, extra=())` — allowed `Host` values
/// (port-less, lowercase), or None when the check should be skipped.
///
/// Loopback bind: loopback names only (plus `extra`). Specific non-loopback
/// bind: that host + loopback names + `extra`. Wildcard bind with no
/// `extra`: None (the bearer token, mandatory for such binds, is the gate).
pub fn build_host_allowlist(bind_host: &str, extra: &[String]) -> Option<HashSet<String>> {
    let extras: HashSet<String> = extra
        .iter()
        .filter(|item| !item.is_empty())
        .map(|item| host_without_port(item))
        .collect();
    if is_wildcard_host(bind_host) {
        if extras.is_empty() {
            return None;
        }
        let mut allowed: HashSet<String> = LOOPBACK_NAMES
            .iter()
            .map(|s| s.to_string())
            .collect();
        allowed.extend(extras);
        return Some(allowed);
    }
    let mut allowed: HashSet<String> = LOOPBACK_NAMES
        .iter()
        .map(|s| s.to_string())
        .collect();
    allowed.extend(extras);
    let bind = bind_host
        .trim_matches(|c| c == '[' || c == ']')
        .to_string();
    allowed.insert(host_without_port(&bind));
    Some(allowed)
}

/// `HostAllowlistMiddleware` decision: the request Host header is allowed
/// when its port-less lowercase form is in the set.
pub fn host_allowed(allowed: &HashSet<String>, host_header: &str) -> bool {
    allowed.contains(&host_without_port(host_header))
}

// ---------------------------------------------------------------------------
// Bearer token check (BearerTokenMiddleware decision logic)
// ---------------------------------------------------------------------------

/// Constant-time byte comparison (`hmac.compare_digest` for equal-length
/// inputs; differing lengths return False).
fn compare_digest(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Standard base64 decode with `validate=True` semantics.
fn base64_decode_validate(input: &str) -> Option<Vec<u8>> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut vals = Vec::with_capacity(input.len());
    for c in input.bytes() {
        if c == b'=' {
            vals.push(255u8); // padding marker
            continue;
        }
        let pos = ALPHABET.iter().position(|a| *a == c)?;
        vals.push(pos as u8);
    }
    // Padding only at the end; total length must be a multiple of 4.
    let pad_start = vals.iter().position(|v| *v == 255);
    if let Some(ps) = pad_start {
        if vals[ps..].iter().any(|v| *v != 255) || (vals.len() - ps) > 2 || vals.len() % 4 != 0 {
            return None;
        }
    }
    let mut out = Vec::with_capacity(vals.len() / 4 * 3);
    for chunk in vals.chunks(4) {
        if chunk.len() != 4 {
            return None;
        }
        let pads = chunk.iter().filter(|v| **v == 255).count();
        let n0 = chunk[0] as u32;
        let n1 = chunk[1] as u32;
        let n2 = if chunk[2] == 255 { 0 } else { chunk[2] as u32 };
        let n3 = if chunk[3] == 255 { 0 } else { chunk[3] as u32 };
        let group = (n0 << 18) | (n1 << 12) | (n2 << 6) | n3;
        out.push((group >> 16) as u8);
        if pads < 2 {
            out.push((group >> 8) as u8);
        }
        if pads < 1 {
            out.push(group as u8);
        }
    }
    Some(out)
}

/// The decision logic of `BearerTokenMiddleware`: require
/// `Authorization: Bearer <token>` (or, with `allow_basic`, HTTP Basic with
/// the token as password — the username is ignored). Comparison is
/// constant-time.
#[derive(Debug)]
pub struct BearerTokenAuthorizer {
    token: Vec<u8>,
    allow_basic: bool,
    #[allow(dead_code)]
    realm: String,
}

impl BearerTokenAuthorizer {
    /// `BearerTokenMiddleware(app, token, allow_basic=False, realm="hercules")`
    /// — an empty token raises `ValueError` upstream.
    pub fn new(token: &str, allow_basic: bool, realm: &str) -> Result<Self, EmptyTokenError> {
        if token.is_empty() {
            return Err(EmptyTokenError {
                message: "BearerTokenMiddleware requires a non-empty token".to_string(),
            });
        }
        Ok(BearerTokenAuthorizer {
            token: token.as_bytes().to_vec(),
            allow_basic,
            realm: realm.to_string(),
        })
    }

    /// `_authorized(authorization)` — parse the Authorization header and
    /// compare the credential.
    pub fn authorized(&self, authorization: &str) -> bool {
        // scheme, _, credential = authorization.partition(" ")
        let (scheme, credential) = match authorization.split_once(' ') {
            Some((s, rest)) => (s, rest),
            None => (authorization, ""),
        };
        let scheme = scheme.to_lowercase();
        let credential = credential.trim();
        let presented: Vec<u8> = if scheme == "bearer" {
            credential.as_bytes().to_vec()
        } else if scheme == "basic" && self.allow_basic {
            // base64.b64decode(credential, validate=True).decode("utf-8")
            let decoded = match base64_decode_validate(credential) {
                Some(bytes) => match String::from_utf8(bytes) {
                    Ok(s) => s,
                    Err(_) => return false,
                },
                None => return false,
            };
            // decoded.partition(":")[2] — the password part.
            match decoded.split_once(':') {
                Some((_, password)) => password.as_bytes().to_vec(),
                None => Vec::new(),
            }
        } else {
            return false;
        };
        compare_digest(&presented, &self.token)
    }
}

/// `IpParseError` re-exported for callers classifying host headers
/// (upstream: `ipaddress.ip_address` ValueError).
pub fn parse_ip_or_err(value: &str) -> Result<IpAddress, IpParseError> {
    parse_ip(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_and_wildcard_classification() {
        assert!(is_loopback_host("localhost"));
        assert!(is_loopback_host("LOCALHOST:8000".split(':').next().unwrap()));
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("127.5.5.5"));
        assert!(is_loopback_host("::1"));
        assert!(is_loopback_host("[::1]"));
        assert!(is_loopback_host("sub.localhost"));
        assert!(!is_loopback_host("example.com"));
        assert!(!is_loopback_host("127.0.0.1.evil.com"));
        assert!(!is_loopback_host("::2"));
        assert!(!is_loopback_host("fe80::1"));

        assert!(is_wildcard_host("0.0.0.0"));
        assert!(is_wildcard_host("::"));
        assert!(is_wildcard_host(""));
        assert!(is_wildcard_host(" [::] ".trim()));
        assert!(!is_wildcard_host("127.0.0.1"));
    }

    #[test]
    fn token_normalization_and_bind_policy() {
        assert_eq!(normalize_token(Some("  abc  ")).as_deref(), Some("abc"));
        assert_eq!(normalize_token(Some("   ")), None);
        assert_eq!(normalize_token(None), None);

        // Loopback binds need no token.
        assert!(enforce_bind_policy("mcp", "127.0.0.1", None, "MCP_AUTH_TOKEN").is_ok());
        assert!(enforce_bind_policy("mcp", "::1", None, "MCP_AUTH_TOKEN").is_ok());
        // Non-loopback without a token is refused.
        let err = enforce_bind_policy("mcp", "0.0.0.0", None, "MCP_AUTH_TOKEN").unwrap_err();
        assert!(err.to_string().contains("Refusing to bind mcp to non-loopback host '0.0.0.0'"));
        assert!(err.to_string().contains("MCP_AUTH_TOKEN"));
        // Too-short tokens are refused.
        let err2 =
            enforce_bind_policy("mcp", "192.168.1.5", Some("short"), "MCP_AUTH_TOKEN").unwrap_err();
        assert!(err2.to_string().contains("too short"));
        // Long enough tokens pass.
        assert!(enforce_bind_policy("mcp", "192.168.1.5", Some("0123456789abcdef"), "MCP_AUTH_TOKEN").is_ok());
    }

    #[test]
    fn bind_policy_uses_raw_token_like_python() {
        // `len(token)` — whitespace is never stripped in the bind policy.
        const REFUSING: &str = "Refusing to bind svc to non-loopback host '0.0.0.0' without authentication. Set HERC_TEST_TOKEN to a random secret (>= 16 chars), or bind 127.0.0.1.";
        const TOO_SHORT: &str =
            "HERC_TEST_TOKEN is too short for a non-loopback bind of svc (need >= 16 chars).";

        let err = enforce_bind_policy("svc", "0.0.0.0", None, "HERC_TEST_TOKEN").unwrap_err();
        assert_eq!(err.message, REFUSING);
        let err = enforce_bind_policy("svc", "0.0.0.0", Some(""), "HERC_TEST_TOKEN").unwrap_err();
        assert_eq!(err.message, REFUSING);

        let err =
            enforce_bind_policy("svc", "0.0.0.0", Some("0123456789abcde"), "HERC_TEST_TOKEN")
                .unwrap_err();
        assert_eq!(err.message, TOO_SHORT);
        assert!(enforce_bind_policy("svc", "0.0.0.0", Some("0123456789abcdef"), "HERC_TEST_TOKEN")
            .is_ok());

        assert!(
            enforce_bind_policy("svc", "0.0.0.0", Some(" 0123456789abcde "), "HERC_TEST_TOKEN")
                .is_ok()
        );

        let err = enforce_bind_policy("svc", "0.0.0.0", Some("   "), "HERC_TEST_TOKEN")
            .unwrap_err();
        assert_eq!(err.message, TOO_SHORT);

        assert!(enforce_bind_policy(
            "svc",
            "0.0.0.0",
            Some(" 0123456789abcde fgh "),
            "HERC_TEST_TOKEN"
        )
        .is_ok());
        // Tab-padded raw 17 -> ok.
        assert!(
            enforce_bind_policy("svc", "0.0.0.0", Some("\t0123456789abcde\t"), "HERC_TEST_TOKEN")
                .is_ok()
        );
        // Raw 18 with an internal newline -> ok.
        assert!(enforce_bind_policy(
            "svc",
            "0.0.0.0",
            Some("0123456789a\nbcdefg"),
            "HERC_TEST_TOKEN"
        )
        .is_ok());
        // Tab-only raw 17 -> ok.
        assert!(
            enforce_bind_policy(
                "svc",
                "0.0.0.0",
                Some("\t\t\t\t\t\t\t\t\t\t\t\t\t\t\t\t\t"),
                "HERC_TEST_TOKEN"
            )
            .is_ok()
        );
        // Loopback bind bypasses the token check entirely.
        assert!(enforce_bind_policy("svc", "127.0.0.1", Some("short"), "HERC_TEST_TOKEN").is_ok());
    }

    #[test]
    fn csv_and_host_headers() {
        assert_eq!(
            parse_csv(Some("a, b,,c")),
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
        assert_eq!(parse_csv(None), Vec::<String>::new());
        assert_eq!(parse_csv(Some("  ")), Vec::<String>::new());

        assert_eq!(host_without_port("Example.com:8000"), "example.com");
        assert_eq!(host_without_port("[::1]:8000"), "::1");
        assert_eq!(host_without_port("::1"), "::1");
        assert_eq!(host_without_port("plain"), "plain");
    }

    #[test]
    fn host_allowlist_rules() {
        // Loopback bind: loopback names only.
        let al = build_host_allowlist("127.0.0.1", &[]).unwrap();
        assert!(host_allowed(&al, "localhost:8000"));
        assert!(host_allowed(&al, "127.0.0.1"));
        assert!(!host_allowed(&al, "evil.com"));
        // Wildcard without extras → check skipped.
        assert!(build_host_allowlist("0.0.0.0", &[]).is_none());
        // Wildcard with extras → loopback + extras.
        let al2 = build_host_allowlist("::", &["myhost.local".to_string()]).unwrap();
        assert!(host_allowed(&al2, "myhost.local:9999"));
        assert!(host_allowed(&al2, "::1"));
        assert!(!host_allowed(&al2, "other.host"));
        // Non-loopback bind: itself + loopback + extras.
        let al3 = build_host_allowlist("api.example.com", &[]).unwrap();
        assert!(host_allowed(&al3, "api.example.com:443"));
        assert!(host_allowed(&al3, "localhost"));
        assert!(!host_allowed(&al3, "api2.example.com"));
    }

    #[test]
    fn bearer_token_authorization() {
        let auth = BearerTokenAuthorizer::new("sekret-token-123", false, "hercules").unwrap();
        assert!(auth.authorized("Bearer sekret-token-123"));
        assert!(auth.authorized("bearer  sekret-token-123 "));
        assert!(!auth.authorized("Bearer wrong"));
        assert!(!auth.authorized("Basic c2VrcmV0LXRva2VuLTEyMw==")); // basic disabled
        assert!(!auth.authorized(""));

        // Empty token constructor raises ValueError.
        let err = BearerTokenAuthorizer::new("", false, "hercules").unwrap_err();
        assert_eq!(
            err.to_string(),
            "ValueError: BearerTokenMiddleware requires a non-empty token"
        );

        // Basic auth when allowed: password part is the token, username ignored.
        // "user:sekret-token-123" → base64
        let basic = BearerTokenAuthorizer::new("sekret-token-123", true, "hercules").unwrap();
        use std::io::Write as _;
        let mut b64 = String::new();
        {
            // tiny local encoder (tests only)
            const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let raw = b"user:sekret-token-123";
            for chunk in raw.chunks(3) {
                let b = [
                    chunk[0],
                    chunk.get(1).copied().unwrap_or(0),
                    chunk.get(2).copied().unwrap_or(0),
                ];
                let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
                b64.push(A[(n >> 18) as usize & 63] as char);
                b64.push(A[(n >> 12) as usize & 63] as char);
                if chunk.len() > 1 {
                    b64.push(A[(n >> 6) as usize & 63] as char);
                } else {
                    b64.push('=');
                }
                if chunk.len() > 2 {
                    b64.push(A[n as usize & 63] as char);
                } else {
                    b64.push('=');
                }
            }
            let _ = std::io::sink().write_all(b"");
        }
        assert!(basic.authorized(&format!("Basic {}", b64)));
        // Bearer still works when basic is enabled; only a wrong credential
        // is rejected.
        assert!(basic.authorized("Bearer sekret-token-123"));
        assert!(!basic.authorized("Bearer wrong-token"));
        // Invalid base64 is rejected, not crashing.
        assert!(!basic.authorized("Basic !!!not-base64!!!"));
    }

    #[test]
    fn base64_validate_rejects_garbage() {
        assert!(base64_decode_validate("aGVsbG8=").is_some()); // "hello"
        assert!(base64_decode_validate("aGVs bG8=").is_none()); // space
        assert!(base64_decode_validate("aGVsbG8").is_none()); // bad length
        assert!(base64_decode_validate("a=b=").is_none()); // junk
    }
}
