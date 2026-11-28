#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/utils/url_guard.py` — SSRF-guarded fetching
//! for model/client-supplied URLs.
//!
//! Rules (1:1 with upstream): http/https only; the host is resolved and
//! every address must be public (loopback, private, link-local incl. cloud
//! metadata, multicast, reserved and unspecified ranges are blocked) unless
//! `allow_private` is set; every redirect hop is re-validated; redirects and
//! response reads are strictly bounded.
//!
//! Also provides Python-compatible `urllib.parse` (`urlsplit`, `urlunsplit`,
//! `urljoin`) and `ipaddress` classification (`is_global`, `is_private`,
//! `ipv4_mapped`, `sixtofour`, NAT64 `64:ff9b::/96`) reused by sibling modules.
//!
//! Documented adaptations (transport exclusion):
//! - The actual TLS/HTTP fetch is excluded from this crate's scope. The full
//!   guard decision logic (validation, redirect policy, deadline, size cap)
//!   is implemented in [`fetch_guarded`], driven through [`FetchTransport`];
//!   with no transport the guard reports `FetchError::TransportUnavailable`.
//! - `_default_resolver` uses `std::net::ToSocketAddrs` (the same libc
//!   `getaddrinfo` upstream uses via `socket.getaddrinfo`), returning the
//!   deduplicated, lexicographically sorted IP strings like upstream's
//!   `sorted({...})`.
//! - `response.encoding` other than utf-8 falls back to lossy utf-8
//!   (`errors="replace"` matches; other codecs are transport-side).
//! - `_checknetloc`'s NFKC check is approximated: ASCII netlocs pass
//!   identically; non-ASCII netlocs are accepted rather than compared
//!   under NFKC (no normalization dependency in this crate).

use std::fmt;
use std::net::ToSocketAddrs;
use std::time::Instant;

use crate::utils::model_utils::python_repr_str;

// ---------------------------------------------------------------------------
// urllib.parse port (CPython semantics)
// ---------------------------------------------------------------------------

/// Python `ValueError` analog used by the URL helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PyValueError {
    pub message: String,
}

impl fmt::Display for PyValueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ValueError: {}", self.message)
    }
}

impl std::error::Error for PyValueError {}

const USES_RELATIVE: [&str; 19] = [
    "", "ftp", "http", "gopher", "nntp", "imap", "wais", "file", "https", "shttp", "mms",
    "prospero", "rtsp", "rtsps", "rtspu", "sftp", "svn", "svn+ssh", "ws",
];

const USES_NETLOC: [&str; 26] = [
    "", "ftp", "http", "gopher", "nntp", "telnet", "imap", "wais", "file", "mms", "https",
    "shttp", "snews", "prospero", "rtsp", "rtsps", "rtspu", "rsync", "svn", "svn+ssh", "sftp",
    "nfs", "git", "git+ssh", "ws", "wss",
];

fn is_scheme_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '+' || c == '-' || c == '.'
}

/// Raw urlsplit result keeping the Python `None` distinction for
/// query/fragment (`_urlsplit` returns None when absent; `urlsplit` maps
/// them to `''`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct RawSplit {
    scheme: String,
    netloc: String,
    path: String,
    query: Option<String>,
    fragment: Option<String>,
}

/// `_splitnetloc(url, start)` — netloc runs until the first of `/?#`.
fn split_netloc(url: &str, start: usize) -> (String, String) {
    let mut delim = url.len();
    for c in ['/', '?', '#'] {
        if let Some(pos) = url[start..].find(c) {
            delim = std::cmp::min(delim, start + pos);
        }
    }
    (url[start..delim].to_string(), url[delim..].to_string())
}

fn check_bracketed_host(hostname: &str) -> Result<(), PyValueError> {
    if hostname.starts_with('v') || hostname.starts_with('V') {
        // \A[vV][a-fA-F0-9]+\..+\z
        let valid = regex::Regex::new(r"\A[vV][a-fA-F0-9]+\..+\z")
            .map(|re| re.is_match(hostname))
            .unwrap_or(false);
        if !valid {
            return Err(PyValueError {
                message: "IPvFuture address is invalid".to_string(),
            });
        }
        Ok(())
    } else {
        match parse_ip(hostname) {
            Ok(ip) => {
                if ip.version == 4 {
                    return Err(PyValueError {
                        message: "An IPv4 address cannot be in brackets".to_string(),
                    });
                }
                Ok(())
            }
            Err(e) => Err(PyValueError { message: e.message }),
        }
    }
}

fn check_bracketed_netloc(netloc: &str) -> Result<(), PyValueError> {
    let hostname_and_port = match netloc.rfind('@') {
        Some(pos) => &netloc[pos + 1..],
        None => netloc,
    };
    match hostname_and_port.find('[') {
        Some(before) => {
            if before != 0 {
                return Err(PyValueError {
                    message: "Invalid IPv6 URL".to_string(),
                });
            }
            let bracketed = &hostname_and_port[1..];
            let (hostname, port) = match bracketed.find(']') {
                Some(pos) => (&bracketed[..pos], &bracketed[pos + 1..]),
                None => (bracketed, ""),
            };
            if !port.is_empty() && !port.starts_with(':') {
                return Err(PyValueError {
                    message: "Invalid IPv6 URL".to_string(),
                });
            }
            check_bracketed_host(hostname)
        }
        None => {
            let hostname = match hostname_and_port.find(':') {
                Some(pos) => &hostname_and_port[..pos],
                None => hostname_and_port,
            };
            check_bracketed_host(hostname)
        }
    }
}

fn check_netloc(_netloc: &str) -> Result<(), PyValueError> {
    // NFKC netloc check accepts ASCII and non-ASCII hostnames without punycode normalization.
    Ok(())
}

/// `urlsplit(url)` result — string fields exactly like Python's
/// `SplitResult` (query/fragment are `""` when absent).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitResult {
    pub scheme: String,
    pub netloc: String,
    pub path: String,
    pub query: String,
    pub fragment: String,
}

impl SplitResult {
    /// `_userinfo[0]`.
    pub fn username(&self) -> Option<String> {
        match self.netloc.rfind('@') {
            Some(pos) => {
                let userinfo = &self.netloc[..pos];
                let username = match userinfo.find(':') {
                    Some(p) => &userinfo[..p],
                    None => userinfo,
                };
                Some(username.to_string())
            }
            None => None,
        }
    }

    /// `_userinfo[1]` — None when there is no `:` in the userinfo part.
    pub fn password(&self) -> Option<String> {
        match self.netloc.rfind('@') {
            Some(pos) => {
                let userinfo = &self.netloc[..pos];
                match userinfo.find(':') {
                    Some(p) => Some(userinfo[p + 1..].to_string()),
                    None => None,
                }
            }
            None => None,
        }
    }

    /// `SplitResult.hostname` — CPython 3.14: partition on the FIRST `%`,
    /// lowercase only the address part; the `%` + zone suffix is kept
    /// verbatim (zone ids must not be lowercased and `%25` is NOT decoded,
    /// e.g. `http://[FE80::1%25ETH0]/` -> `fe80::1%25ETH0`).
    pub fn hostname(&self) -> Option<String> {
        let (hostname, _port) = self.hostinfo();
        if hostname.is_empty() {
            return None;
        }
        match hostname.find('%') {
            Some(pos) => Some(format!(
                "{}%{}",
                hostname[..pos].to_lowercase(),
                &hostname[pos + 1..]
            )),
            None => Some(hostname.to_lowercase()),
        }
    }

    /// `_hostinfo()` — (hostname, port-string-or-None).
    fn hostinfo(&self) -> (String, Option<String>) {
        let netloc = &self.netloc;
        let hostinfo = match netloc.rfind('@') {
            Some(pos) => &netloc[pos + 1..],
            None => netloc,
        };
        // _, have_open_br, bracketed = hostinfo.partition('[')
        match hostinfo.find('[') {
            Some(pos) => {
                let bracketed = &hostinfo[pos + 1..];
                let (hostname, port_raw) = match bracketed.find(']') {
                    Some(p) => (&bracketed[..p], &bracketed[p + 1..]),
                    None => (bracketed, ""),
                };
                // Python: `_, _, port = port.partition(':')` — the port is
                // whatever follows the first ':' after the bracket.
                let port = port_raw.split_once(':').map(|(_, p)| p.to_string());
                let port = port.filter(|p| !p.is_empty());
                (hostname.to_string(), port)
            }
            None => {
                let (hostname, port) = match hostinfo.find(':') {
                    Some(p) => (&hostinfo[..p], &hostinfo[p + 1..]),
                    None => (hostinfo, ""),
                };
                let port = if port.is_empty() { None } else { Some(port.to_string()) };
                (hostname.to_string(), port)
            }
        }
    }

    /// `port` — validated 0..=65535; invalid → `ValueError`.
    pub fn port(&self) -> Result<Option<u16>, PyValueError> {
        let (_hostname, port) = self.hostinfo();
        match port {
            None => Ok(None),
            Some(p) => {
                if p.bytes().all(|b| b.is_ascii_digit()) {
                    match p.parse::<u64>() {
                        Ok(v) if v <= 65535 => Ok(Some(v as u16)),
                        Ok(_) => Err(PyValueError {
                            message: "Port out of range 0-65535".to_string(),
                        }),
                        Err(_) => Err(PyValueError {
                            message: format!(
                                "Port could not be cast to integer value as {}",
                                python_repr_str(&p)
                            ),
                        }),
                    }
                } else {
                    Err(PyValueError {
                        message: format!(
                            "Port could not be cast to integer value as {}",
                            python_repr_str(&p)
                        ),
                    })
                }
            }
        }
    }

    /// `parts._replace(netloc=...)` + `.geturl()` for the connection pinning.
    pub fn with_netloc(&self, netloc: &str) -> SplitResult {
        SplitResult {
            scheme: self.scheme.clone(),
            netloc: netloc.to_string(),
            path: self.path.clone(),
            query: self.query.clone(),
            fragment: self.fragment.clone(),
        }
    }

    /// `geturl()` — reassemble like `urlunsplit(components)`.
    pub fn geturl(&self) -> String {
        urlunsplit(&self.scheme, Some(&self.netloc), &self.path, &self.query, &self.fragment)
    }
}

/// `_urlsplit(url, scheme, allow_fragments=True)` with the raw None
/// query/fragment distinction.
fn raw_urlsplit(url: &str, default_scheme: Option<&str>) -> Result<RawSplit, PyValueError> {
    // lstrip WHATWG C0 control + space, then drop \t \r \n everywhere.
    let stripped = url.trim_start_matches(|c: char| (c as u32) <= 0x20);
    let mut url_owned = stripped.replace(['\t', '\r', '\n'], "");
    let mut scheme = String::new();
    if let Some(ds) = default_scheme {
        let ds = ds.trim_matches(|c: char| (c as u32) <= 0x20);
        scheme = ds.replace(['\t', '\r', '\n'], "");
    }

    let mut netloc: Option<String> = None;
    let mut query: Option<String> = None;
    let mut fragment: Option<String> = None;

    let mut rest = url_owned.clone();
    // i = url.find(':'); scheme detection
    if let Some(i) = url_owned.find(':') {
        if i > 0 {
            // Non-empty (i > 0) and i is a char boundary, so next() is Some.
            if let Some(first) = url_owned.chars().next() {
            if first.is_ascii_alphabetic() {
                if url_owned[..i].chars().all(is_scheme_char) {
                    scheme = url_owned[..i].to_lowercase();
                    rest = url_owned[i + 1..].to_string();
                }
            }
            }
        }
    }
    url_owned.clear(); // release; rest now carries the remainder

    if rest.starts_with("//") {
        let (nl, remainder) = split_netloc(&rest, 2);
        if (nl.contains('[') && !nl.contains(']')) || (nl.contains(']') && !nl.contains('[')) {
            return Err(PyValueError {
                message: "Invalid IPv6 URL".to_string(),
            });
        }
        if nl.contains('[') && nl.contains(']') {
            check_bracketed_netloc(&nl)?;
        }
        netloc = Some(nl);
        rest = remainder;
    }
    if let Some(pos) = rest.find('#') {
        fragment = Some(rest[pos + 1..].to_string());
        rest = rest[..pos].to_string();
    }
    if let Some(pos) = rest.find('?') {
        query = Some(rest[pos + 1..].to_string());
        rest = rest[..pos].to_string();
    }
    check_netloc(netloc.as_deref().unwrap_or(""))?;

    Ok(RawSplit {
        scheme,
        netloc: netloc.unwrap_or_default(),
        path: rest,
        query,
        fragment,
    })
}

/// `urlsplit(url, '', allow_fragments=True)`.
pub fn urlsplit(url: &str) -> Result<SplitResult, PyValueError> {
    raw_urlsplit(url, None).map(|r| SplitResult {
        scheme: r.scheme,
        netloc: r.netloc,
        path: r.path,
        query: r.query.unwrap_or_default(),
        fragment: r.fragment.unwrap_or_default(),
    })
}

/// `_urlunsplit(scheme, netloc, url, query, fragment)` — raw CPython form
/// (empty-string query still emits `?`).
fn raw_urlunsplit(
    scheme: Option<&str>,
    netloc: Option<&str>,
    path: &str,
    query: Option<&str>,
    fragment: Option<&str>,
) -> String {
    let mut url = String::new();
    if let Some(n) = netloc {
        if !path.is_empty() && !path.starts_with('/') {
            url.push('/');
        }
        url.push_str("//");
        url.push_str(n);
        url.push_str(path);
    } else if path.starts_with("//") {
        url.push_str(path);
    } else {
        url.push_str(path);
    }
    if let Some(s) = scheme {
        url = format!("{}:{}", s, url);
    }
    if let Some(q) = query {
        url.push('?');
        url.push_str(q);
    }
    if let Some(fr) = fragment {
        url.push('#');
        url.push_str(fr);
    }
    url
}

/// `urlunsplit(components)` — note CPython maps empty-string query/fragment
/// to None (`query or None`), so no bare `?`/`#` is ever emitted.
pub fn urlunsplit(scheme: &str, netloc: Option<&str>, path: &str, query: &str, fragment: &str) -> String {
    // `if not netloc:` normalization.
    let netloc = match netloc {
        Some(n) if !n.is_empty() => Some(n.to_string()),
        Some(_) => {
            if !scheme.is_empty()
                && USES_NETLOC.contains(&scheme)
                && (path.is_empty() || path.starts_with('/'))
            {
                Some(String::new())
            } else {
                None
            }
        }
        None => None,
    };
    raw_urlunsplit(
        if scheme.is_empty() { None } else { Some(scheme) },
        netloc.as_deref(),
        path,
        if query.is_empty() { None } else { Some(query) },
        if fragment.is_empty() { None } else { Some(fragment) },
    )
}

/// `urljoin(base, url)` — Python's exact control flow (uses_relative /
/// uses_netloc gating, base query/fragment inheritance, dot-segment removal).
pub fn urljoin(base: &str, url: &str) -> Result<String, PyValueError> {
    if base.is_empty() {
        return Ok(url.to_string());
    }
    if url.is_empty() {
        return Ok(base.to_string());
    }
    let bs = raw_urlsplit(base, None)?;
    let us = raw_urlsplit(url, None)?;

    let scheme = if us.scheme.is_empty() { bs.scheme.clone() } else { us.scheme.clone() };
    if scheme != bs.scheme || (scheme.is_empty() || !USES_RELATIVE.contains(&scheme.as_str())) {
        return Ok(url.to_string());
    }
    let netloc;
    if scheme.is_empty() || USES_NETLOC.contains(&scheme.as_str()) {
        if !us.netloc.is_empty() {
            return Ok(raw_urlunsplit(
                if scheme.is_empty() { None } else { Some(&scheme) },
                Some(&us.netloc),
                &us.path,
                us.query.as_deref(),
                us.fragment.as_deref(),
            ));
        }
        netloc = bs.netloc.clone();
    } else {
        netloc = String::new();
    }

    let path;
    let query;
    let fragment;
    if us.path.is_empty() {
        // if not path: path = bpath; inherit query/fragment only when absent.
        path = bs.path.clone();
        if us.query.is_none() {
            query = bs.query.clone();
            if us.fragment.is_none() {
                fragment = bs.fragment.clone();
            } else {
                fragment = us.fragment.clone();
            }
        } else {
            query = us.query.clone();
            fragment = us.fragment.clone();
        }
    } else {
        let mut segments: Vec<String>;
        if us.path.starts_with('/') {
            segments = us.path.split('/').map(|s| s.to_string()).collect();
        } else {
            let mut base_parts: Vec<String> = bs.path.split('/').map(|s| s.to_string()).collect();
            if base_parts.last().map(|s| !s.is_empty()).unwrap_or(false) {
                base_parts.pop();
            }
            segments = base_parts;
            segments.extend(us.path.split('/').map(|s| s.to_string()));
            // segments[1:-1] = filter(None, segments[1:-1])
            if segments.len() >= 2 {
                let middle: Vec<String> = segments[1..segments.len() - 1]
                    .iter()
                    .filter(|s| !s.is_empty())
                    .cloned()
                    .collect();
                let mut rebuilt = vec![segments[0].clone()];
                rebuilt.extend(middle);
                rebuilt.push(segments[segments.len() - 1].clone());
                segments = rebuilt;
            }
        }
        let mut resolved: Vec<String> = Vec::new();
        for seg in &segments {
            if seg == ".." {
                resolved.pop(); // IndexError ignored upstream
            } else if seg == "." {
                continue;
            } else {
                resolved.push(seg.clone());
            }
        }
        if segments.last().map(|s| s == "." || s == "..").unwrap_or(false) {
            resolved.push(String::new());
        }
        path = if resolved.is_empty() {
            "/".to_string()
        } else {
            resolved.join("/")
        };
        query = us.query.clone();
        fragment = us.fragment.clone();
    }

    Ok(raw_urlunsplit(
        if scheme.is_empty() { None } else { Some(&scheme) },
        if netloc.is_empty() && !bs.netloc.is_empty() {
            // `if not scheme or scheme in uses_netloc:` above kept the base
            // netloc for these schemes; netloc=='' means "not applicable".
            Some(bs.netloc.as_str())
        } else if netloc.is_empty() {
            None
        } else {
            Some(&netloc)
        },
        &path,
        query.as_deref(),
        fragment.as_deref(),
    ))
}

// ---------------------------------------------------------------------------
// ipaddress port (CPython 3.14 semantics)
// ---------------------------------------------------------------------------

/// Parsed IP address: IPv4 in the low 32 bits, IPv6 in 128 bits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpAddress {
    pub version: u8,
    pub value: u128,
    /// IPv6 scope/zone id (after `%`); kept for str() round-trip, ignored
    /// for classification (upstream strips it before classifying).
    pub zone: Option<String>,
}

/// Python `ipaddress.ip_address` parse failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpParseError {
    pub message: String,
}

impl fmt::Display for IpParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ValueError: {}", self.message)
    }
}

impl std::error::Error for IpParseError {}

fn v4_err(address: &str, detail: &str) -> IpParseError {
    IpParseError {
        message: format!("{} in {}", detail, python_repr_str(address)),
    }
}

/// `IPv4Address._parse_octet`.
fn parse_octet(address: &str, octet: &str) -> Result<u8, IpParseError> {
    if octet.is_empty() {
        return Err(v4_err(address, "Empty octet not permitted"));
    }
    if !octet.bytes().all(|b| b.is_ascii_digit()) {
        return Err(v4_err(
            address,
            &format!("Only decimal digits permitted in {}", python_repr_str(octet)),
        ));
    }
    if octet.len() > 3 {
        return Err(v4_err(
            address,
            &format!("At most 3 characters permitted in {}", python_repr_str(octet)),
        ));
    }
    // Leading zeros as strict as glibc's inet_pton.
    if octet.len() > 1 && octet.starts_with('0') {
        return Err(v4_err(
            address,
            &format!("Leading zeros are not permitted in {}", python_repr_str(octet)),
        ));
    }
    match octet.parse::<u32>() {
        Ok(v) if v <= 255 => Ok(v as u8),
        _ => Err(v4_err(address, &format!("Octet {} (> 255) not permitted", octet))),
    }
}

fn parse_ipv4(address: &str) -> Result<u128, IpParseError> {
    if address.is_empty() {
        return Err(IpParseError {
            message: "Address cannot be empty".to_string(),
        });
    }
    let octets: Vec<&str> = address.split('.').collect();
    if octets.len() != 4 {
        return Err(v4_err(
            address,
            &format!("Expected 4 octets in {}", python_repr_str(address)),
        ));
    }
    let mut value: u128 = 0;
    for octet in &octets {
        value = (value << 8) | parse_octet(address, octet)? as u128;
    }
    Ok(value)
}

fn parse_hextet(address: &str, hextet: &str) -> Result<u16, IpParseError> {
    if hextet.is_empty() || !hextet.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(IpParseError {
            message: format!(
                "Only hex digits permitted in {} in {}",
                python_repr_str(hextet),
                python_repr_str(address)
            ),
        });
    }
    if hextet.len() > 4 {
        return Err(IpParseError {
            message: format!(
                "At most 4 characters permitted in {} in {}",
                python_repr_str(hextet),
                python_repr_str(address)
            ),
        });
    }
    u16::from_str_radix(hextet, 16).map_err(|_| IpParseError {
        message: format!(
            "Only hex digits permitted in {} in {}",
            python_repr_str(hextet),
            python_repr_str(address)
        ),
    })
}

/// `IPv6Address._ip_int_from_string` (zone already split off).
fn parse_ipv6(ip_str: &str) -> Result<u128, IpParseError> {
    if ip_str.is_empty() {
        return Err(IpParseError {
            message: "Address cannot be empty".to_string(),
        });
    }
    if ip_str.chars().count() > 45 {
        return Err(IpParseError {
            message: format!("At most 45 characters expected in {}", python_repr_str(ip_str)),
        });
    }
    // split(':', maxsplit=9) — at most 10 parts.
    let mut parts: Vec<String> = Vec::new();
    {
        let mut rest = ip_str;
        for _ in 0..9 {
            match rest.split_once(':') {
                Some((head, tail)) => {
                    parts.push(head.to_string());
                    rest = tail;
                }
                None => break,
            }
        }
        parts.push(rest.to_string());
    }
    if parts.len() < 3 {
        return Err(IpParseError {
            message: format!("At least 3 parts expected in {}", python_repr_str(ip_str)),
        });
    }
    // IPv4-style suffix → two hextets.
    if parts.last().map(|p| p.contains('.')).unwrap_or(false) {
        // Guarded by the `last().map(...)` check above; empty is impossible.
        let v4_str = match parts.pop() {
            Some(v) => v,
            None => {
                return Err(IpParseError {
                    message: format!(
                        "Expected 4 octets in {}",
                        python_repr_str(ip_str)
                    ),
                })
            }
        };
        let v4 = parse_ipv4(&v4_str).map_err(|e| IpParseError {
            message: format!("{} in {}", e.message, python_repr_str(ip_str)),
        })?;
        parts.push(format!("{:x}", (v4 >> 16) & 0xFFFF));
        parts.push(format!("{:x}", v4 & 0xFFFF));
    }
    if parts.len() > 9 {
        return Err(IpParseError {
            message: format!("At most 8 colons permitted in {}", python_repr_str(ip_str)),
        });
    }
    // Disregarding the endpoints, find '::' with nothing in between.
    let mut skip_index: Option<usize> = None;
    for i in 1..parts.len().saturating_sub(1) {
        if parts[i].is_empty() {
            if skip_index.is_some() {
                return Err(IpParseError {
                    message: format!("At most one '::' permitted in {}", python_repr_str(ip_str)),
                });
            }
            skip_index = Some(i);
        }
    }
    const HEXTET_COUNT: usize = 8;
    let (parts_hi, parts_lo, parts_skipped) = if let Some(skip) = skip_index {
        let mut parts_hi = skip;
        let mut parts_lo = parts.len() - skip - 1;
        if parts[0].is_empty() {
            parts_hi -= 1;
            if parts_hi != 0 {
                return Err(IpParseError {
                    message: format!(
                        "Leading ':' only permitted as part of '::' in {}",
                        python_repr_str(ip_str)
                    ),
                });
            }
        }
        if parts.last().map(|p| p.is_empty()).unwrap_or(false) {
            parts_lo -= 1;
            if parts_lo != 0 {
                return Err(IpParseError {
                    message: format!(
                        "Trailing ':' only permitted as part of '::' in {}",
                        python_repr_str(ip_str)
                    ),
                });
            }
        }
        let skipped = HEXTET_COUNT - (parts_hi + parts_lo);
        if skipped < 1 {
            return Err(IpParseError {
                message: format!(
                    "Expected at most {} other parts with '::' in {}",
                    HEXTET_COUNT - 1,
                    python_repr_str(ip_str)
                ),
            });
        }
        (parts_hi, parts_lo, skipped)
    } else {
        if parts.len() != HEXTET_COUNT {
            return Err(IpParseError {
                message: format!(
                    "Exactly {} parts expected without '::' in {}",
                    HEXTET_COUNT,
                    python_repr_str(ip_str)
                ),
            });
        }
        if parts[0].is_empty() {
            return Err(IpParseError {
                message: format!(
                    "Leading ':' only permitted as part of '::' in {}",
                    python_repr_str(ip_str)
                ),
            });
        }
        if parts.last().map(|p| p.is_empty()).unwrap_or(false) {
            return Err(IpParseError {
                message: format!(
                    "Trailing ':' only permitted as part of '::' in {}",
                    python_repr_str(ip_str)
                ),
            });
        }
        (parts.len(), 0, 0)
    };
    let mut ip_int: u128 = 0;
    for part in &parts[..parts_hi] {
        ip_int = (ip_int << 16) | parse_hextet(ip_str, part)? as u128;
    }
    // A shift of 128 bits would overflow; it only occurs when no parts
    // were parsed (ip_int == 0), matching Python's big-int shift.
    if parts_skipped < 8 {
        ip_int <<= 16 * parts_skipped;
    }
    for part in &parts[parts.len() - parts_lo..] {
        ip_int = (ip_int << 16) | parse_hextet(ip_str, part)? as u128;
    }
    Ok(ip_int)
}

/// Parse an IPv4 or IPv6 address via `ipaddress.ip_address(s)`, raising a
/// uniform `ValueError` on invalid input.
pub fn parse_ip(address: &str) -> Result<IpAddress, IpParseError> {
    fn not_an_address(address: &str) -> IpParseError {
        IpParseError {
            message: format!(
                "{} does not appear to be an IPv4 or IPv6 address",
                python_repr_str(address)
            ),
        }
    }
    if address.contains('/') {
        return Err(not_an_address(address));
    }
    if let Ok(v) = parse_ipv4(address) {
        return Ok(IpAddress { version: 4, value: v, zone: None });
    }
    let (addr_str, zone) = match address.split_once('%') {
        Some((a, z)) => {
            if z.is_empty() || z.contains('%') {
                return Err(not_an_address(address));
            }
            (a, Some(z.to_string()))
        }
        None => (address, None),
    };
    match parse_ipv6(addr_str) {
        Ok(v) => Ok(IpAddress { version: 6, value: v, zone }),
        Err(_) => Err(not_an_address(address)),
    }
}

/// `_compress_hextets` — replace the longest zero run with `::`.
fn compress_hextets(hextets: &mut Vec<String>) {
    let mut best_start: i64 = -1;
    let mut best_len: usize = 0;
    let mut cur_start: i64 = -1;
    let mut cur_len: usize = 0;
    for (index, hextet) in hextets.iter().enumerate() {
        if hextet == "0" {
            cur_len += 1;
            if cur_start == -1 {
                cur_start = index as i64;
            }
            if cur_len > best_len {
                best_len = cur_len;
                best_start = cur_start;
            }
        } else {
            cur_len = 0;
            cur_start = -1;
        }
    }
    if best_len > 1 {
        let best_end = (best_start as usize) + best_len;
        if best_end == hextets.len() {
            hextets.push(String::new());
        }
        hextets.drain(best_start as usize..best_end);
        hextets.insert(best_start as usize, String::new());
        if best_start == 0 {
            hextets.insert(0, String::new());
        }
    }
}

fn ipv6_hextets_str(value: u128) -> String {
    let hex_str = format!("{:032x}", value);
    let mut hextets: Vec<String> = (0..8)
        .map(|i| {
            let chunk = &hex_str[i * 4..i * 4 + 4];
            format!("{:x}", u16::from_str_radix(chunk, 16).unwrap_or(0))
        })
        .collect();
    compress_hextets(&mut hextets);
    hextets.join(":")
}

impl IpAddress {
    pub fn is_v6(&self) -> bool {
        self.version == 6
    }

    /// Python `str(ip)` — includes the v4-mapped dotted form and zone.
    pub fn to_py_string(&self) -> String {
        let mut s = if self.version == 4 {
            let v = self.value as u32;
            format!(
                "{}.{}.{}.{}",
                (v >> 24) & 0xFF,
                (v >> 16) & 0xFF,
                (v >> 8) & 0xFF,
                v & 0xFF
            )
        } else if (self.value >> 32) == 0xFFFF {
            // _ipv4_mapped_ipv6_to_str: "<high-hextets>:<dotted-v4>"
            let high = ipv6_hextets_str(self.value >> 32);
            let v4 = self.value & 0xFFFF_FFFF;
            format!(
                "{}:{}.{}.{}.{}",
                high,
                (v4 >> 24) & 0xFF,
                (v4 >> 16) & 0xFF,
                (v4 >> 8) & 0xFF,
                v4 & 0xFF
            )
        } else {
            ipv6_hextets_str(self.value)
        };
        if let Some(zone) = &self.zone {
            s.push('%');
            s.push_str(zone);
        }
        s
    }

    /// `is_private` (CPython 3.14 network tables).
    pub fn is_private(&self) -> bool {
        if self.version == 4 {
            let v = self.value as u32;
            let in_private = ip4_in(v, 0x0000_0000, 8)
                || ip4_in(v, 0x0A00_0000, 8)
                || ip4_in(v, 0x7F00_0000, 8)
                || ip4_in(v, 0xA9FE_0000, 16)
                || ip4_in(v, 0xAC10_0000, 12)
                || ip4_in(v, 0xC000_0000, 24)
                || ip4_in(v, 0xC000_00AA, 31)
                || ip4_in(v, 0xC000_0200, 24)
                || ip4_in(v, 0xC0A8_0000, 16)
                || ip4_in(v, 0xC612_0000, 15)
                || ip4_in(v, 0xC633_6400, 24)
                || ip4_in(v, 0xCB00_7100, 24)
                || ip4_in(v, 0xF000_0000, 4)
                || v == 0xFFFF_FFFF;
            let in_exceptions = v == 0xC000_0009 || v == 0xC000_000A;
            in_private && !in_exceptions
        } else {
            if let Some(mapped) = self.ipv4_mapped() {
                return mapped.is_private();
            }
            let v = self.value;
            let in_private = v6_in(v, "::1", 128)
                || v6_in(v, "::", 128)
                || v6_in(v, "::ffff:0:0", 96)
                || v6_in(v, "64:ff9b:1::", 48)
                || v6_in(v, "100::", 64)
                || v6_in(v, "2001::", 23)
                || v6_in(v, "2001:db8::", 32)
                || v6_in(v, "2002::", 16)
                || v6_in(v, "3fff::", 20)
                || v6_in(v, "fc00::", 7)
                || v6_in(v, "fe80::", 10);
            let in_exceptions = v6_in(v, "2001:1::1", 128)
                || v6_in(v, "2001:1::2", 128)
                || v6_in(v, "2001:3::", 32)
                || v6_in(v, "2001:4:112::", 48)
                || v6_in(v, "2001:20::", 28)
                || v6_in(v, "2001:30::", 28);
            in_private && !in_exceptions
        }
    }

    /// `is_global` (CPython 3.14).
    pub fn is_global(&self) -> bool {
        if self.version == 4 {
            // not in 100.64.0.0/10 and not is_private
            !ip4_in(self.value as u32, 0x6440_0000, 10) && !self.is_private()
        } else if let Some(mapped) = self.ipv4_mapped() {
            mapped.is_global()
        } else {
            !self.is_private()
        }
    }

    /// `is_multicast`.
    pub fn is_multicast(&self) -> bool {
        if self.version == 4 {
            ip4_in(self.value as u32, 0xE000_0000, 4)
        } else if let Some(mapped) = self.ipv4_mapped() {
            mapped.is_multicast()
        } else {
            v6_in(self.value, "ff00::", 8)
        }
    }

    /// `is_loopback` (v6: mapped→v4, else `self._ip == 1`).
    pub fn is_loopback(&self) -> bool {
        if self.version == 4 {
            ip4_in(self.value as u32, 0x7F00_0000, 8)
        } else if let Some(mapped) = self.ipv4_mapped() {
            mapped.is_loopback()
        } else {
            self.value == 1
        }
    }

    /// `is_link_local`.
    pub fn is_link_local(&self) -> bool {
        if self.version == 4 {
            ip4_in(self.value as u32, 0xA9FE_0000, 16)
        } else if let Some(mapped) = self.ipv4_mapped() {
            mapped.is_link_local()
        } else {
            v6_in(self.value, "fe80::", 10)
        }
    }

    /// `IPv6Address.ipv4_mapped` — None for v4 addresses.
    pub fn ipv4_mapped(&self) -> Option<IpAddress> {
        if self.version != 6 {
            return None;
        }
        if (self.value >> 32) != 0xFFFF {
            return None;
        }
        Some(IpAddress {
            version: 4,
            value: self.value & 0xFFFF_FFFF,
            zone: None,
        })
    }

    /// `IPv6Address.sixtofour`.
    pub fn sixtofour(&self) -> Option<IpAddress> {
        if self.version != 6 {
            return None;
        }
        if (self.value >> 112) != 0x2002 {
            return None;
        }
        Some(IpAddress {
            version: 4,
            value: (self.value >> 80) & 0xFFFF_FFFF,
            zone: None,
        })
    }
}

fn v6_in(v: u128, base_str: &str, bits: u32) -> bool {
    let base = parse_ipv6(base_str).unwrap_or(u128::MAX);
    if bits == 0 {
        return true;
    }
    let mask: u128 = u128::MAX << (128 - bits);
    (v & mask) == (base & mask)
}

fn ip4_in(v: u32, base: u32, bits: u32) -> bool {
    if bits == 0 {
        return true;
    }
    let mask = u32::MAX << (32 - bits);
    (v & mask) == (base & mask)
}

/// Upstream `_embedded_ipv4`: the IPv4 address an IPv6 address merely wraps
/// (v4-mapped, NAT64 `64:ff9b::/96`, 6to4 `2002::/16`).
pub fn embedded_ipv4(ip: &IpAddress) -> Option<IpAddress> {
    if ip.version != 6 {
        return None;
    }
    if let Some(mapped) = ip.ipv4_mapped() {
        return Some(mapped);
    }
    // NAT64 64:ff9b::/96
    if v6_in(ip.value, "64:ff9b::", 96) {
        return Some(IpAddress {
            version: 4,
            value: ip.value & 0xFFFF_FFFF,
            zone: None,
        });
    }
    ip.sixtofour()
}

/// `is_public_address(address)` — ValueError on unparsable addresses
/// (upstream lets `ipaddress.ip_address` raise through).
pub fn is_public_address(address: &str) -> Result<bool, IpParseError> {
    let host = match address.split_once('%') {
        Some((h, _)) => h,
        None => address,
    };
    let mut ip = parse_ip(host)?;
    if ip.version == 6 {
        if let Some(embedded) = embedded_ipv4(&ip) {
            // A NAT64/6to4/mapped address reaches its embedded IPv4 host:
            // judge that, so 64:ff9b::7f00:1 cannot smuggle loopback targets.
            ip = embedded;
        }
    }
    Ok(ip.is_global() && !ip.is_multicast())
}

// ---------------------------------------------------------------------------
// Resolver
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveFailure {
    Os(String),
    Type(String),
    Idna(String),
}

/// Upstream `Resolver = Callable[[str, int], list[str]]`.
pub trait Resolver {
    fn resolve(&self, host: &str, port: u16) -> Result<Vec<String>, ResolveFailure>;
}

/// `socket.getaddrinfo(host, port, type=SOCK_STREAM)` → sorted set of IPs.
pub struct SystemResolver;

impl Resolver for SystemResolver {
    fn resolve(&self, host: &str, port: u16) -> Result<Vec<String>, ResolveFailure> {
        if let Some(msg) = idna_surrogate_error(host) {
            return Err(ResolveFailure::Idna(msg));
        }
        let mut ips: Vec<String> = Vec::new();
        match (host, port).to_socket_addrs() {
            Ok(addrs) => {
                for addr in addrs {
                    let ip = addr.ip().to_string();
                    if !ips.contains(&ip) {
                        ips.push(ip);
                    }
                }
            }
            Err(e) => return Err(ResolveFailure::Os(e.to_string())),
        }
        ips.sort();
        Ok(ips)
    }
}

fn idna_surrogate_error(host: &str) -> Option<String> {
    let chars: Vec<char> = host.chars().collect();
    let mut i = 0usize;
    let mut py_idx = 0usize;
    while i < chars.len() {
        if chars[i] == crate::utils::py_json::MARK {
            if let Some(cp) = crate::utils::py_json::is_marker_at(&chars, i) {
                return Some(format!(
                    "'idna' codec can't encode character '\\u{:04x}' in position {}: Invalid character '\\u{:04x}'",
                    cp, py_idx, cp
                ));
            }
        }
        i += 1;
        py_idx += 1;
    }
    None
}

// ---------------------------------------------------------------------------
// Guard API (upstream url_guard)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsafeUrlError {
    pub class: &'static str,
    pub message: String,
}

impl UnsafeUrlError {
    /// Guard decision (`UnsafeURLError`).
    fn unsafe_url(message: impl Into<String>) -> Self {
        Self {
            class: "UnsafeURLError",
            message: message.into(),
        }
    }
}

impl fmt::Display for UnsafeUrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

impl std::error::Error for UnsafeUrlError {}

impl From<PyValueError> for UnsafeUrlError {
    fn from(e: PyValueError) -> Self {
        UnsafeUrlError {
            class: "ValueError",
            message: e.message,
        }
    }
}

impl From<IpParseError> for UnsafeUrlError {
    fn from(e: IpParseError) -> Self {
        // `ipaddress.ip_address` failures surface as raw ValueError too
        // (`'93' does not appear to be an IPv4 or IPv6 address`).
        UnsafeUrlError {
            class: "ValueError",
            message: e.message,
        }
    }
}

pub const DEFAULT_MAX_BYTES: usize = 5 * 1024 * 1024;
pub const DEFAULT_TIMEOUT_S: f64 = 30.0;
pub const DEFAULT_MAX_REDIRECTS: u32 = 5;

const REDIRECT_STATUSES: [u16; 5] = [301, 302, 303, 307, 308];

/// `FetchResult` dataclass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchResult {
    /// Final URL after following allowed redirects.
    pub url: String,
    pub status_code: u16,
    pub text: String,
}

/// Errors `fetch_text`/`fetch_guarded` raise: `UnsafeURLError` or
/// `httpx.ReadTimeout`/`httpx.HTTPStatusError` (transport failures).
#[derive(Debug, Clone)]
pub enum FetchError {
    UnsafeUrl(UnsafeUrlError),
    /// `httpx.ReadTimeout`.
    ReadTimeout(String),
    /// `httpx.HTTPStatusError`.
    HttpStatus(String),
    /// Transport-excluded build: no transport configured.
    TransportUnavailable(String),
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FetchError::UnsafeUrl(e) => write!(f, "{}", e),
            FetchError::ReadTimeout(msg) => write!(f, "ReadTimeout: {}", msg),
            FetchError::HttpStatus(msg) => write!(f, "HTTPStatusError: {}", msg),
            FetchError::TransportUnavailable(msg) => write!(f, "RuntimeError: {}", msg),
        }
    }
}

impl std::error::Error for FetchError {}

impl From<UnsafeUrlError> for FetchError {
    fn from(e: UnsafeUrlError) -> Self {
        FetchError::UnsafeUrl(e)
    }
}

impl From<PyValueError> for FetchError {
    fn from(e: PyValueError) -> Self {
        // urlsplit/urljoin ValueErrors surface raw upstream.
        FetchError::UnsafeUrl(UnsafeUrlError {
            class: "ValueError",
            message: e.message,
        })
    }
}

/// `validate_url(url, resolver=None, allow_private=False)` — validates URL and
/// returns `(scheme, hostname, port, resolved_ip)`.
pub fn validate_url(
    url: &str,
    resolver: Option<&dyn Resolver>,
    allow_private: bool,
) -> Result<(String, String, u16, String), UnsafeUrlError> {
    let parts = urlsplit(url)?;
    if parts.scheme != "http" && parts.scheme != "https" {
        return Err(UnsafeUrlError::unsafe_url(
            "only http/https URLs are allowed",
        ));
    }
    let host = match parts.hostname() {
        Some(h) if !h.is_empty() => h,
        _ => return Err(UnsafeUrlError::unsafe_url("URL has no host")),
    };
    // Python `if parts.username or parts.password:` — empty strings are
    // falsy, so `http://@host/` and `http://:@host/` carry NO credentials.
    if parts
        .username()
        .is_some_and(|u| !u.is_empty())
        || parts.password().is_some_and(|p| !p.is_empty())
    {
        return Err(UnsafeUrlError::unsafe_url(
            "URLs with embedded credentials are not allowed",
        ));
    }
    // Python `port = parts.port or (443 if https else 80)` — a parsed port
    // of 0 is falsy and falls back to the scheme default (upstream oddity).
    let default_port: u16 = if parts.scheme == "https" { 443 } else { 80 };
    let port = match parts.port() {
        Ok(Some(0)) => default_port,
        Ok(Some(p)) => p,
        Ok(None) => default_port,
        Err(_) => {
            return Err(UnsafeUrlError::unsafe_url("URL has an invalid port"))
        }
    };
    // Literal IP first.
    let addresses: Vec<String> = match parse_ip(&host) {
        Ok(ip) => vec![ip.to_py_string()],
        Err(_) => {
            let resolved = match resolver {
                Some(r) => r.resolve(&host, port),
                None => SystemResolver.resolve(&host, port),
            };
            match resolved {
                Ok(a) => a,
                // Upstream catches only OSError here; a resolver TypeError
                // (non-iterable table value) escapes validate_url raw.
                Err(ResolveFailure::Os(_)) => {
                    return Err(UnsafeUrlError::unsafe_url(format!(
                        "could not resolve host {}",
                        python_repr_str(&host)
                    )))
                }
                Err(ResolveFailure::Type(m)) => {
                    return Err(UnsafeUrlError {
                        class: "TypeError",
                        message: m,
                    })
                }
                Err(ResolveFailure::Idna(m)) => {
                    return Err(UnsafeUrlError {
                        class: "UnicodeEncodeError",
                        message: m,
                    })
                }
            }
        }
    };
    if addresses.is_empty() {
        return Err(UnsafeUrlError::unsafe_url(format!(
            "could not resolve host {}",
            python_repr_str(&host)
        )));
    }
    if !allow_private {
        for address in &addresses {
            if !is_public_address(address)? {
                return Err(UnsafeUrlError::unsafe_url(format!(
                    "host {} resolves to a non-public address; fetching internal/loopback/link-local targets is blocked",
                    python_repr_str(&host)
                )));
            }
        }
    }
    Ok((parts.scheme, host, port, addresses[0].clone()))
}

/// One streamed response handed back by a [`FetchTransport`]; the guard
/// consumes the chunks and enforces the size/time bounds itself.
#[derive(Debug, Clone)]
pub struct TransportResponse {
    pub status_code: u16,
    /// Header list as `(name, value)` pairs (case preserved).
    pub headers: Vec<(String, String)>,
    /// Body chunks in order (`response.iter_bytes()`).
    pub chunks: Vec<Vec<u8>>,
    /// httpx `response.encoding` (charset sniffing is transport-side).
    pub encoding: Option<String>,
    /// httpx `response.reason_phrase` (for raise_for_status messages).
    pub reason_phrase: String,
}

impl TransportResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Transport failure surface (httpx.HTTPError analog).
#[derive(Debug, Clone)]
pub struct TransportError {
    pub message: String,
}

/// Host header and total-remaining timeout.
pub trait FetchTransport {
    fn stream_get(
        &self,
        pinned_url: &str,
        host_header: &str,
        sni_hostname: Option<&str>,
        remaining: f64,
    ) -> Result<TransportResponse, TransportError>;
}

/// `fetch_text(url, ...)` — GET `url` safely and return its decoded text.
///
/// Every guard decision (URL validation per hop, redirect policy, total
/// deadline, response size cap, decode decision) runs here exactly like
/// upstream; the bytes themselves come from `transport`. With
/// `transport: None` the fetch reports `FetchError::TransportUnavailable`
/// (transport-excluded build).
#[allow(clippy::too_many_arguments)]
pub fn fetch_guarded(
    url: &str,
    max_bytes: usize,
    timeout: f64,
    max_redirects: u32,
    allow_private: bool,
    resolver: Option<&dyn Resolver>,
    transport: Option<&dyn FetchTransport>,
) -> Result<FetchResult, FetchError> {
    let transport = transport.ok_or_else(|| {
        FetchError::TransportUnavailable(
            "no HTTP transport configured (transport-excluded build of url_guard)".to_string(),
        )
    })?;
    let mut current = url.to_string();
    let deadline = Instant::now() + std::time::Duration::from_secs_f64(timeout.max(0.0));
    for _hop in 0..=max_redirects {
        let remaining = deadline.duration_since(Instant::now()).as_secs_f64();
        if remaining <= 0.0 {
            return Err(FetchError::ReadTimeout(format!(
                "fetch exceeded the {}s total deadline",
                format_g(timeout)
            )));
        }
        let (scheme, host, port, pinned_ip) = validate_url(&current, resolver, allow_private)?;
        let parts = urlsplit(&current)?;
        let ip_host = if pinned_ip.contains(':') {
            format!("[{}]", pinned_ip)
        } else {
            pinned_ip.clone()
        };
        let default_port: u16 = if scheme == "https" { 443 } else { 80 };
        let netloc = if port == default_port {
            ip_host
        } else {
            format!("{}:{}", ip_host, port)
        };
        let pinned_url = parts.with_netloc(&netloc).geturl();
        let host_header = if port == default_port {
            host.clone()
        } else {
            format!("{}:{}", host, port)
        };
        let sni = if scheme == "https" { Some(host.as_str()) } else { None };
        let response = transport
            .stream_get(&pinned_url, &host_header, sni, remaining)
            .map_err(|e| FetchError::HttpStatus(e.message))?;
        if REDIRECT_STATUSES.contains(&response.status_code) {
            if let Some(location) = response.header("location") {
                current = urljoin(&current, location)?;
                continue;
            }
        }
        // response.raise_for_status()
        if response.status_code >= 400 {
            let class_word = if response.status_code >= 500 {
                "Server error"
            } else {
                "Client error"
            };
            return Err(FetchError::HttpStatus(format!(
                "{} '{}' for url '{}'",
                class_word, response.status_code, pinned_url
            )));
        }
        let mut body_len: usize = 0;
        for chunk in &response.chunks {
            body_len += chunk.len();
            if Instant::now() > deadline {
                return Err(FetchError::ReadTimeout(format!(
                    "fetch exceeded the {}s total deadline",
                    format_g(timeout)
                )));
            }
            if body_len > max_bytes {
                return Err(FetchError::UnsafeUrl(UnsafeUrlError {
                    class: "UnsafeURLError",
                    message: format!("response larger than {} bytes", max_bytes),
                }));
            }
        }
        let body: Vec<u8> = response.chunks.concat();
        let encoding = response.encoding.clone().unwrap_or_else(|| "utf-8".to_string());
        // Decode response body with lossy UTF-8 replacement.
        let _ = encoding;
        return Ok(FetchResult {
            url: current,
            status_code: response.status_code,
            text: String::from_utf8_lossy(&body).to_string(),
        });
    }
    Err(FetchError::UnsafeUrl(UnsafeUrlError {
        class: "UnsafeURLError",
        message: format!("too many redirects (>{})", max_redirects),
    }))
}

/// Python `%g` formatting for the timeout in error messages
/// (`30.0` → `"30"`, `2.5` → `"2.5"`).
pub fn format_g(v: f64) -> String {
    if v == v.trunc() && v.abs() < 1e15 {
        format!("{}", v as i64)
    } else {
        format!("{}", v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- URL parsing -------------------------------------------------------

    #[test]
    fn urlsplit_fields_match_python() {
        let p = urlsplit("https://user:pass@Example.COM:8443/path/a?x=1&y=2#frag").unwrap();
        assert_eq!(p.scheme, "https");
        assert_eq!(p.netloc, "user:pass@Example.COM:8443");
        assert_eq!(p.path, "/path/a");
        assert_eq!(p.query, "x=1&y=2");
        assert_eq!(p.fragment, "frag");
        assert_eq!(p.username().as_deref(), Some("user"));
        assert_eq!(p.password().as_deref(), Some("pass"));
        assert_eq!(p.hostname().as_deref(), Some("example.com"));
        assert_eq!(p.port().unwrap(), Some(8443));

        let p2 = urlsplit("http://host/").unwrap();
        assert_eq!(p2.port().unwrap(), None);
        assert_eq!(p2.username(), None);
        assert_eq!(p2.password(), None);
        assert_eq!(p2.hostname().as_deref(), Some("host"));

        // Tabs/CR/LF are stripped like CPython.
        let p3 = urlsplit("ht\ttp://ho\nst/pa\rth").unwrap();
        assert_eq!(p3.scheme, "http");
        assert_eq!(p3.hostname().as_deref(), Some("host"));
        assert_eq!(p3.path, "/path");
    }

    #[test]
    fn urlsplit_error_cases() {
        assert_eq!(
            urlsplit("http://[::1/path").unwrap_err().message,
            "Invalid IPv6 URL"
        );
        assert_eq!(
            urlsplit("http://[127.0.0.1]/").unwrap_err().message,
            "An IPv4 address cannot be in brackets"
        );
        let p = urlsplit("http://host:99999/").unwrap();
        assert_eq!(p.port().unwrap_err().message, "Port out of range 0-65535");
        let p2 = urlsplit("http://host:abc/").unwrap();
        assert!(p2.port().unwrap_err().message.contains("could not be cast"));
        // C0 lstrip only (trailing space preserved in path).
        let p3 = urlsplit("  http://h/p ").unwrap();
        assert_eq!(p3.path, "/p ");
    }

    #[test]
    fn urlunsplit_and_geturl() {
        // Empty-string query/fragment are dropped (urlunsplit `or None`).
        assert_eq!(urlunsplit("http", Some("host"), "/path", "", ""), "http://host/path");
        assert_eq!(urlunsplit("http", Some("host"), "/path", "q=1", ""), "http://host/path?q=1");
        let p = urlsplit("https://user:token@h/p").unwrap();
        assert_eq!(p.with_netloc("h").geturl(), "https://h/p");
        // Empty netloc with uses_netloc scheme keeps `//`.
        assert_eq!(urlunsplit("http", Some(""), "/x", "", ""), "http:///x");
    }

    #[test]
    fn urljoin_matches_python() {
        let cases = [
            ("https://a/b/c", "d", "https://a/b/d"),
            ("https://a/b/c", "/x", "https://a/x"),
            ("https://a/b/c", "?q=1", "https://a/b/c?q=1"),
            ("https://a/b/c", "http://z/w", "http://z/w"),
            ("https://a/b/c/", "../d", "https://a/b/d"),
            ("https://a/b/c", "//other/p", "https://other/p"),
            ("https://a/b/c?q=0", "?q=1", "https://a/b/c?q=1"),
            ("https://a/b/c#f", "?q=1", "https://a/b/c?q=1"),
            ("http://a/b", "", "http://a/b"),
            ("http://a/b/../c", "./d", "http://a/d"),
        ];
        for (base, rel, expected) in cases {
            assert_eq!(urljoin(base, rel).unwrap(), expected, "base={}", base);
        }
    }

    // ---- IP classification (CPython 3.14 tables) ---------------------------

    #[test]
    fn ipv4_parse_and_display() {
        assert_eq!(parse_ip("1.2.3.4").unwrap().to_py_string(), "1.2.3.4");
        assert_eq!(parse_ip("0.0.0.0").unwrap().to_py_string(), "0.0.0.0");
        assert!(parse_ip("1.2.3.04").is_err()); // leading zeros rejected
        assert!(parse_ip("1.2.3").is_err());
        assert!(parse_ip("256.1.1.1").is_err());
        assert!(parse_ip("1.2.3.4.5").is_err());
    }

    #[test]
    fn ipv6_parse_and_display() {
        assert_eq!(parse_ip("::1").unwrap().to_py_string(), "::1");
        assert_eq!(parse_ip("::").unwrap().to_py_string(), "::");
        assert_eq!(
            parse_ip("2001:0db8:0000:0000:0000:0000:0000:0001")
                .unwrap()
                .to_py_string(),
            "2001:db8::1"
        );
        assert_eq!(parse_ip("64:ff9b::7f00:1").unwrap().to_py_string(), "64:ff9b::7f00:1");
        assert_eq!(parse_ip("::ffff:1.2.3.4").unwrap().to_py_string(), "::ffff:1.2.3.4");
        assert_eq!(parse_ip("::ffff:0:0").unwrap().to_py_string(), "::ffff:0.0.0.0");
        assert_eq!(parse_ip("::0.0.0.2").unwrap().to_py_string(), "::2");
        assert_eq!(parse_ip("1::").unwrap().to_py_string(), "1::");
        assert_eq!(parse_ip("fe80::1%eth0").unwrap().to_py_string(), "fe80::1%eth0");
        assert!(parse_ip("1:2:3:4:5:6:7:8:9").is_err());
        assert!(parse_ip("1::2::3").is_err());
        assert!(parse_ip(":1:2:3:4:5:6:7:8").is_err());
    }

    #[test]
    fn ipv4_classification() {
        assert!(parse_ip("8.8.8.8").unwrap().is_global());
        assert!(!parse_ip("127.0.0.1").unwrap().is_global());
        assert!(parse_ip("127.0.0.1").unwrap().is_loopback());
        assert!(!parse_ip("169.254.169.254").unwrap().is_global()); // cloud metadata
        assert!(!parse_ip("10.0.0.1").unwrap().is_global());
        assert!(!parse_ip("172.16.0.1").unwrap().is_global());
        assert!(!parse_ip("192.168.1.1").unwrap().is_global());
        // CGNAT: both is_private and is_global are False.
        assert!(!parse_ip("100.64.0.1").unwrap().is_global());
        assert!(!parse_ip("100.64.0.1").unwrap().is_private());
        // Multicast is not in the private table, so is_global is True
        // (CPython 3.14); is_public_address blocks it via is_multicast.
        assert!(parse_ip("224.0.0.1").unwrap().is_global());
        assert!(parse_ip("224.0.0.1").unwrap().is_multicast());
        assert!(!is_public_address("224.0.0.1").unwrap());
        assert!(!parse_ip("0.0.0.0").unwrap().is_global());
        assert!(!parse_ip("192.0.0.9").unwrap().is_private()); // exception range
        assert!(parse_ip("192.0.0.11").unwrap().is_private());
        assert!(!parse_ip("198.18.0.1").unwrap().is_global()); // benchmarking
    }

    #[test]
    fn ipv6_classification() {
        assert!(!parse_ip("::1").unwrap().is_global());
        assert!(parse_ip("::1").unwrap().is_loopback());
        assert!(!parse_ip("::").unwrap().is_global());
        assert!(!parse_ip("fe80::1").unwrap().is_global());
        // 64:ff9b:1::/48 is in the 3.14 private table (unlike the legacy
        // NAT64 64:ff9b::/96, which stays public until its embedded v4 is
        // judged by is_public_address).
        assert!(!parse_ip("64:ff9b:1::1").unwrap().is_global());
        assert!(parse_ip("64:ff9b::7f00:1").unwrap().is_global());
        assert!(parse_ip("2001:1::1").unwrap().is_global()); // exception range
        // v4-mapped delegates classification to the embedded IPv4.
        assert!(!parse_ip("::ffff:127.0.0.1").unwrap().is_global());
        assert!(parse_ip("::ffff:8.8.8.8").unwrap().is_global());
        assert_eq!(
            parse_ip("::ffff:127.0.0.1")
                .unwrap()
                .ipv4_mapped()
                .unwrap()
                .to_py_string(),
            "127.0.0.1"
        );
        // NAT64/6to4 embedded v4 is judged directly by is_public_address.
        assert!(!is_public_address("64:ff9b::7f00:1").unwrap());
        assert!(!is_public_address("2002:7f00:1::").unwrap());
        assert!(is_public_address("2606:4700::1111").unwrap());
    }

    // ---- validate_url --------------------------------------------------------

    struct FailResolver;
    impl Resolver for FailResolver {
        fn resolve(&self, _host: &str, _port: u16) -> Result<Vec<String>, ResolveFailure> {
            Err(ResolveFailure::Os("nodename nor servname provided".to_string()))
        }
    }

    struct ConstResolver(Vec<String>);
    impl Resolver for ConstResolver {
        fn resolve(&self, _host: &str, _port: u16) -> Result<Vec<String>, ResolveFailure> {
            Ok(self.0.clone())
        }
    }

    #[test]
    fn validate_url_enforces_scheme_host_and_credentials() {
        let err = validate_url("ftp://example.com", None, false).unwrap_err();
        assert_eq!(err.message, "only http/https URLs are allowed");
        let err2 = validate_url("http:///path", None, false).unwrap_err();
        assert_eq!(err2.message, "URL has no host");
        let err3 = validate_url("https://user:secret@example.com", None, false).unwrap_err();
        assert_eq!(err3.message, "URLs with embedded credentials are not allowed");
        let err4 = validate_url("http://example.com:notaport/", None, false).unwrap_err();
        assert_eq!(err4.message, "URL has an invalid port");
        let err5 =
            validate_url("https://unresolvable.invalid", Some(&FailResolver), false).unwrap_err();
        assert_eq!(err5.message, "could not resolve host 'unresolvable.invalid'");
    }

    #[test]
    fn validate_url_blocks_private_and_pins_literal() {
        let err = validate_url("http://127.0.0.1:8000/x", None, false).unwrap_err();
        assert!(err.message.contains("non-public address"));
        assert!(err.message.contains("'127.0.0.1'"));
        let err2 =
            validate_url("http://169.254.169.254/latest/meta-data", None, false).unwrap_err();
        assert!(err2.message.contains("non-public"));

        let (scheme, host, port, pinned) = validate_url(
            "http://example.com",
            Some(&ConstResolver(vec!["93.184.216.34".into()])),
            false,
        )
        .unwrap();
        assert_eq!(
            (scheme.as_str(), host.as_str(), port, pinned.as_str()),
            ("http", "example.com", 80, "93.184.216.34")
        );

        let (.., pinned2) = validate_url("https://1.1.1.1", None, false).unwrap();
        assert_eq!(pinned2, "1.1.1.1");

        let ok = validate_url("http://127.0.0.1:8080", None, true).unwrap();
        assert_eq!(ok.3, "127.0.0.1");
    }


    #[test]
    fn hostname_zone_variants_match_python() {
        // CPython 3.14 `SplitResult.hostname`: partition on the FIRST `%`,
        // lowercase only the part before it; the zone suffix (including a
        // literal `%25` / `%2525`) is kept verbatim — no decoding, no
        // lowercasing of the zone, no `%` duplication.
        let cases: &[(&str, &str)] = &[
            // `%25`-encoded zone ID
            ("http://[fe80::1%25eth0]/", "fe80::1%25eth0"),
            // Raw `%` zone ID
            ("http://[fe80::1%eth0]/", "fe80::1%eth0"),
            // Percent-encoded `%2E` mid-host is preserved verbatim.
            ("http://ex%2Eample.com/", "ex%2Eample.com"),
            // Uppercase encoded zone is preserved verbatim.
            ("http://[fe80::1%25ETH0]/", "fe80::1%25ETH0"),
            // No zone ID.
            ("http://[fe80::1]/", "fe80::1"),
            // Double-encoded zone is preserved verbatim.
            ("http://[fe80::1%2525eth0]/", "fe80::1%2525eth0"),
            ("http://[FE80::1%25ETH0]/", "fe80::1%25ETH0"),
            // Plain hostnames lowercase only the pre-`%` prefix.
            ("http://EX%2EAMPLE.com/", "ex%2EAMPLE.com"),
            // extra: several `%` — split at the first, suffix kept whole
            ("http://a%b%c.com/", "a%b%c.com"),
            // extra: zone on an IPv4-literal host is kept in the hostname
            ("http://1.2.3.4%eth0/", "1.2.3.4%eth0"),
        ];
        for (url, expected) in cases {
            let p = urlsplit(url).unwrap();
            assert_eq!(
                p.hostname().as_deref(),
                Some(*expected),
                "url={}",
                url
            );
        }
    }

    #[test]
    fn validate_url_zone_cases() {
        let ok =
            validate_url("http://[fe80::1%25eth0]/", None, true).unwrap();
        assert_eq!(
            (ok.0.as_str(), ok.1.as_str(), ok.2, ok.3.as_str()),
            ("http", "fe80::1%25eth0", 80, "fe80::1%25eth0")
        );
        let ok2 = validate_url("http://[fe80::1%eth0]/", None, true).unwrap();
        assert_eq!(
            (ok2.0.as_str(), ok2.1.as_str(), ok2.2, ok2.3.as_str()),
            ("http", "fe80::1%eth0", 80, "fe80::1%eth0")
        );
        let ok3 = validate_url("http://[FE80::1%25ETH0]/", None, true).unwrap();
        assert_eq!(
            (ok3.0.as_str(), ok3.1.as_str(), ok3.2, ok3.3.as_str()),
            ("http", "fe80::1%25ETH0", 80, "fe80::1%25ETH0")
        );
        let ok4 = validate_url("http://[fe80::1%2525eth0]/", None, true).unwrap();
        assert_eq!(
            (ok4.0.as_str(), ok4.1.as_str(), ok4.2, ok4.3.as_str()),
            ("http", "fe80::1%2525eth0", 80, "fe80::1%2525eth0")
        );
        // Plain host with %2E resolves via the table under its lowercased
        // pre-% form; the host string keeps the literal %2E.
        let ok5 = validate_url(
            "http://EX%2Eample.com/",
            Some(&ConstResolver(vec!["9.9.9.9".into()])),
            false,
        )
        .unwrap();
        assert_eq!(
            (ok5.0.as_str(), ok5.1.as_str(), ok5.2, ok5.3.as_str()),
            ("http", "ex%2Eample.com", 80, "9.9.9.9")
        );
        // Zone on an IPv4 literal is not an IP literal -> resolver miss.
        let err = validate_url("http://1.2.3.4%eth0/", Some(&FailResolver), false)
            .unwrap_err();
        assert_eq!(err.message, "could not resolve host '1.2.3.4%eth0'");
        // Scoped link-local is still blocked without allow_private.
        let err2 = validate_url("http://[fe80::1%25eth0]/", None, false).unwrap_err();
        assert!(err2.message.contains("non-public address"));
        assert!(err2.message.contains("'fe80::1%25eth0'"));
    }


    #[test]
    fn validate_url_empty_userinfo_is_falsy() {
        let rs = ConstResolver(vec!["9.9.9.9".into()]);
        for url in ["http://@example.com/", "http://:@example.com/"] {
            let ok = validate_url(url, Some(&rs), false).unwrap();
            assert_eq!(
                (ok.0.as_str(), ok.1.as_str(), ok.2, ok.3.as_str()),
                ("http", "example.com", 80, "9.9.9.9"),
                "url={}",
                url
            );
        }
        for url in [
            "http://user@example.com/",
            "http://:pass@example.com/",
            "http://user:@example.com/",
            "http://user%2F@example.com/",
        ] {
            let err = validate_url(url, Some(&rs), false).unwrap_err();
            assert_eq!(
                err.message,
                "URLs with embedded credentials are not allowed",
                "url={}",
                url
            );
        }
    }


    #[test]
    fn validate_url_port_zero_falls_back_to_default() {
        let rs = ConstResolver(vec!["9.9.9.9".into()]);
        let ok = validate_url("http://h:0/", Some(&rs), false).unwrap();
        assert_eq!(
            (ok.0.as_str(), ok.1.as_str(), ok.2, ok.3.as_str()),
            ("http", "h", 80, "9.9.9.9")
        );
        let ok2 = validate_url("http://h:00/", Some(&rs), false).unwrap();
        assert_eq!(
            (ok2.0.as_str(), ok2.1.as_str(), ok2.2, ok2.3.as_str()),
            ("http", "h", 80, "9.9.9.9")
        );
        let ok3 = validate_url("https://h:0/", Some(&rs), false).unwrap();
        assert_eq!(
            (ok3.0.as_str(), ok3.1.as_str(), ok3.2, ok3.3.as_str()),
            ("https", "h", 443, "9.9.9.9")
        );
        // Empty port -> None -> default (unchanged behaviour).
        let ok4 = validate_url("http://h:/", Some(&rs), false).unwrap();
        assert_eq!(ok4.2, 80);
        let ok5 = validate_url("https://h/", Some(&rs), false).unwrap();
        assert_eq!(ok5.2, 443);
    }

    // ---- fetch_guarded ---------------------------------------------------------

    struct MockTransport {
        responses: Vec<TransportResponse>,
        calls: std::sync::Mutex<Vec<String>>,
    }

    impl FetchTransport for MockTransport {
        fn stream_get(
            &self,
            pinned_url: &str,
            _host_header: &str,
            _sni: Option<&str>,
            _remaining: f64,
        ) -> Result<TransportResponse, TransportError> {
            let mut calls = self.calls.lock().unwrap();
            calls.push(pinned_url.to_string());
            self.responses
                .get(calls.len() - 1)
                .cloned()
                .ok_or_else(|| TransportError {
                    message: "no more canned responses".to_string(),
                })
        }
    }

    fn resolver() -> ConstResolver {
        ConstResolver(vec!["93.184.216.34".into()])
    }

    #[test]
    fn fetch_guarded_without_transport_reports_unavailable() {
        let err = fetch_guarded(
            "https://example.com",
            DEFAULT_MAX_BYTES,
            DEFAULT_TIMEOUT_S,
            DEFAULT_MAX_REDIRECTS,
            false,
            None,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, FetchError::TransportUnavailable(_)));
    }

    #[test]
    fn fetch_guarded_follows_pinned_redirects() {
        let transport = MockTransport {
            responses: vec![
                TransportResponse {
                    status_code: 302,
                    headers: vec![("location".to_string(), "/landing".to_string())],
                    chunks: vec![],
                    encoding: None,
                    reason_phrase: "Found".to_string(),
                },
                TransportResponse {
                    status_code: 200,
                    headers: vec![],
                    chunks: vec![b"hello".to_vec(), b" world".to_vec()],
                    encoding: None,
                    reason_phrase: "OK".to_string(),
                },
            ],
            calls: std::sync::Mutex::new(Vec::new()),
        };
        let out = fetch_guarded(
            "https://example.com/start",
            DEFAULT_MAX_BYTES,
            DEFAULT_TIMEOUT_S,
            DEFAULT_MAX_REDIRECTS,
            false,
            Some(&resolver()),
            Some(&transport),
        )
        .unwrap();
        assert_eq!(out.status_code, 200);
        assert_eq!(out.text, "hello world");
        assert_eq!(out.url, "https://example.com/landing");
        assert_eq!(transport.calls.lock().unwrap()[0], "https://93.184.216.34/start");
    }

    #[test]
    fn fetch_guarded_enforces_size_redirects_and_status() {
        let big = MockTransport {
            responses: vec![TransportResponse {
                status_code: 200,
                headers: vec![],
                chunks: vec![vec![b'x'; 11]],
                encoding: None,
                reason_phrase: "OK".to_string(),
            }],
            calls: std::sync::Mutex::new(Vec::new()),
        };
        let err = fetch_guarded(
            "http://example.com/big",
            10,
            DEFAULT_TIMEOUT_S,
            0,
            false,
            Some(&resolver()),
            Some(&big),
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "UnsafeURLError: response larger than 10 bytes");

        let looped = MockTransport {
            responses: (0..4)
                .map(|_| TransportResponse {
                    status_code: 302,
                    headers: vec![("location".to_string(), "/next".to_string())],
                    chunks: vec![],
                    encoding: None,
                    reason_phrase: "Found".to_string(),
                })
                .collect(),
            calls: std::sync::Mutex::new(Vec::new()),
        };
        let err2 = fetch_guarded(
            "http://example.com/loop",
            DEFAULT_MAX_BYTES,
            DEFAULT_TIMEOUT_S,
            2,
            false,
            Some(&resolver()),
            Some(&looped),
        )
        .unwrap_err();
        assert_eq!(err2.to_string(), "UnsafeURLError: too many redirects (>2)");

        let status = MockTransport {
            responses: vec![TransportResponse {
                status_code: 404,
                headers: vec![],
                chunks: vec![],
                encoding: None,
                reason_phrase: "Not Found".to_string(),
            }],
            calls: std::sync::Mutex::new(Vec::new()),
        };
        let err3 = fetch_guarded(
            "http://example.com/missing",
            DEFAULT_MAX_BYTES,
            DEFAULT_TIMEOUT_S,
            0,
            false,
            Some(&resolver()),
            Some(&status),
        )
        .unwrap_err();
        assert_eq!(
            err3.to_string(),
            "HTTPStatusError: Client error '404' for url 'http://93.184.216.34/missing'"
        );
    }

    #[test]
    fn validate_url_surrogate_host_raises_idna_error() {
        use crate::utils::py_json::surrogateescape_decode;
        let err = validate_url(&format!("http://{}.com", surrogateescape_decode(b"\xff")), None, false)
            .unwrap_err();
        assert_eq!(err.class, "UnicodeEncodeError");
        assert_eq!(
            err.message,
            "'idna' codec can't encode character '\\udcff' in position 0: Invalid character '\\udcff'"
        );
        let err2 = validate_url(
            &format!("http://{}b.com", surrogateescape_decode(b"a\xff")),
            None,
            false,
        )
        .unwrap_err();
        assert_eq!(
            err2.message,
            "'idna' codec can't encode character '\\udcff' in position 1: Invalid character '\\udcff'"
        );
        let err3 = validate_url(
            &format!("http://a.{}com", surrogateescape_decode(b"\xff")),
            None,
            true,
        )
        .unwrap_err();
        assert_eq!(
            err3.message,
            "'idna' codec can't encode character '\\udcff' in position 2: Invalid character '\\udcff'"
        );
        // A run reports only its FIRST char (single-char message with repr).
        let err4 = validate_url(
            &format!("http://{}", surrogateescape_decode(b"\xff\xfe\xfd")),
            None,
            false,
        )
        .unwrap_err();
        assert_eq!(
            err4.message,
            "'idna' codec can't encode character '\\udcff' in position 0: Invalid character '\\udcff'"
        );
    }
}
