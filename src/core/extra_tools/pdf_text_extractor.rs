#![forbid(unsafe_code)]

use crate::core::tool_registry::register_tool;
use crate::utils::redact::redact_text_urls;
use std::sync::OnceLock;

/// Upstream `MAX_DOWNLOAD_BYTES` (50 MiB).
pub const MAX_DOWNLOAD_BYTES: u64 = 50 * 1024 * 1024;

/// Upstream `@tool` registration for `extract_text_from_pdf`.
fn ensure_registered() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        register_tool(
            &["browser_nav_agent"],
            "Extracts text from PDF at given URL.",
            "extract_text_from_pdf",
        );
    });
}

/// httpx error classes; `Offline` models everything past pre-flight (real
/// hosts need the network).
#[derive(Debug, Clone)]
pub enum PdfSeamError {
    /// `httpx.UnsupportedProtocol` — missing or unsupported scheme.
    UnsupportedProtocol(String),
    /// `httpx.InvalidURL` — malformed port.
    InvalidURL(String),
    /// The `download_pdf` cap ValueError.
    ValueError(String),
    /// Anything past pre-flight (real hosts, status errors).
    Offline,
}

impl PdfSeamError {
    /// CPython `str(e)` text (class name rides separately).
    pub fn message(&self) -> String {
        match self {
            PdfSeamError::UnsupportedProtocol(msg)
            | PdfSeamError::InvalidURL(msg)
            | PdfSeamError::ValueError(msg) => msg.clone(),
            PdfSeamError::Offline => "offline: network transport disabled".to_string(),
        }
    }

    pub fn class(&self) -> &'static str {
        match self {
            PdfSeamError::UnsupportedProtocol(_) => "UnsupportedProtocol",
            PdfSeamError::InvalidURL(_) => "InvalidURL",
            PdfSeamError::ValueError(_) => "ValueError",
            PdfSeamError::Offline => "OSError",
        }
    }
}

/// Extract the scheme per the httpx URL_REGEX (`[a-zA-Z][a-zA-Z0-9+.-]*:`
/// prefix), and the authority host + port per the AUTHORITY_REGEX
/// (`(?:.*@)?(\[.*\]|[^:@]*):?(.*)`): a non-empty non-numeric port raises
/// `InvalidURL: Invalid port: '<port>'` during URL construction.
/// Returns `(scheme, host, port_text)`.
fn parse_scheme_host_port(url: &str) -> Result<(String, String, String), PdfSeamError> {
    // Scheme: greedy `[a-zA-Z][a-zA-Z0-9+.-]*:` at position 0.
    let (scheme, rest) = match url.find(':') {
        Some(pos) => {
            let head = &url[..pos];
            let valid = !head.is_empty()
                && head.chars().next().map(|c| c.is_ascii_alphabetic()).unwrap_or(false)
                && head.chars().all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '.' || c == '-');
            if valid {
                (head.to_string(), &url[pos + 1..])
            } else {
                (String::new(), url)
            }
        }
        None => (String::new(), url),
    };
    // Authority: only after a `//`.
    let (host, port) = match rest.strip_prefix("//") {
        Some(authority_all) => {
            let authority = authority_all
                .split(['/', '?', '#'])
                .next()
                .unwrap_or("");
            // userinfo = everything up to the LAST '@' (greedy `.*@`).
            let after_userinfo = match authority.rfind('@') {
                Some(pos) => &authority[pos + 1..],
                None => authority,
            };
            let (host, port): (&str, &str) = if after_userinfo.starts_with('[') {
                match after_userinfo.find(']') {
                    Some(close) => {
                        let port_start = if after_userinfo[close + 1..].starts_with(':') {
                            close + 2
                        } else {
                            close + 1
                        };
                        (&after_userinfo[..close + 1], &after_userinfo[port_start..])
                    }
                    None => match after_userinfo.find(':') {
                        Some(pos) => (&after_userinfo[..pos], &after_userinfo[pos + 1..]),
                        None => (after_userinfo, ""),
                    },
                }
            } else {
                match after_userinfo.find(':') {
                    Some(pos) => (&after_userinfo[..pos], &after_userinfo[pos + 1..]),
                    None => (after_userinfo, ""),
                }
            };
            (host.to_string(), port.to_string())
        }
        None => (String::new(), String::new()),
    };
    Ok((scheme.to_lowercase(), host, port))
}

/// The httpx URL-construction validation: a non-empty non-numeric port is
/// an `InvalidURL` (`normalize_port` → `int(port)`).
fn validate_port(port: &str) -> Result<(), PdfSeamError> {
    if port.is_empty() {
        return Ok(());
    }
    if !port.chars().all(|c| c.is_ascii_digit()) {
        return Err(PdfSeamError::InvalidURL(format!("Invalid port: '{}'", port)));
    }
    Ok(())
}

/// Offline URL validation mirroring `httpx`/`httpcore` scheme checking:
/// relative/host-less URLs raise a missing-protocol error, unsupported schemes
/// raise an unsupported-protocol error, and malformed ports raise `InvalidURL`.
pub fn url_preflight(url: &str) -> Result<(), PdfSeamError> {
    let (scheme, host, port) = parse_scheme_host_port(url)?;
    validate_port(&port)?;
    if scheme.is_empty() || host.is_empty() {
        return Err(PdfSeamError::UnsupportedProtocol(
            "Request URL is missing an 'http://' or 'https://' protocol.".to_string(),
        ));
    }
    if !matches!(scheme.as_str(), "http" | "https") {
        return Err(PdfSeamError::UnsupportedProtocol(format!(
            "Request URL has an unsupported protocol '{}://'.",
            scheme
        )));
    }
    Ok(())
}

pub trait PdfFetcher {
    fn download(&self, url: &str, dest: &str) -> Result<(), PdfSeamError>;
}

/// Fetcher that runs the URL pre-flight then fails `Offline`.
pub struct PreflightOnlyFetcher;

impl PdfFetcher for PreflightOnlyFetcher {
    fn download(&self, url: &str, _dest: &str) -> Result<(), PdfSeamError> {
        url_preflight(url)?;
        Err(PdfSeamError::Offline)
    }
}

/// Fetcher simulating a single-shot body of `bytes` through the same
/// accumulate-and-check loop (no I/O; the cap decision is the observable).
pub struct SimulatedSizeFetcher {
    pub bytes: u64,
}

impl PdfFetcher for SimulatedSizeFetcher {
    fn download(&self, _url: &str, _dest: &str) -> Result<(), PdfSeamError> {
        check_size_cap(self.bytes).map_err(PdfSeamError::ValueError)
    }
}

/// The streaming cap decision: `if bytes_written > MAX_DOWNLOAD_BYTES:`
pub fn check_size_cap(bytes_written: u64) -> Result<(), String> {
    if bytes_written > MAX_DOWNLOAD_BYTES {
        return Err(format!(
            "Downloaded PDF exceeds the maximum supported size of {} bytes.",
            MAX_DOWNLOAD_BYTES
        ));
    }
    Ok(())
}

/// Validate and execute offline PDF URL extraction, redacting credentials in error messages.
pub fn extract_text_offline(url: &str) -> String {
    ensure_registered();
    let err = match url_preflight(url) {
        Err(e) => e,
        // Past pre-flight (real http/https hosts) the offline fetcher fails.
        Ok(()) => PdfSeamError::Offline,
    };
    format!(
        "An error occurred while extracting text: {}",
        redact_text_urls(&err.message())
    )
}

/// Upstream text assembly (L41-42): `"Text found in the PDF:\n" +
/// "\n".join([str(e) for e in elements])`.
pub fn extract_text_assembly(elements: &[String]) -> String {
    ensure_registered();
    format!("Text found in the PDF:\n{}", elements.join("\n"))
}

/// Upstream `cleanup_temp_files(*file_paths)` (L64-75): `os.remove` for
/// each existing path; every failure swallowed (dirs included). Returns
/// the number of files actually removed (the upstream return is None).
pub fn cleanup_temp_files(file_paths: &[&str]) -> usize {
    ensure_registered();
    let mut removed = 0usize;
    for file_path in file_paths {
        if crate::config::py_exists(file_path) {
            if std::fs::remove_file(file_path).is_ok() {
                crate::log_info!("Cleaned file from the filesystem: {}", file_path);
                removed += 1;
            } else {
                crate::log_warn!("Failed to remove {}: swallowed", file_path);
            }
        } else {
            crate::log_info!("File not found. Unable to clean it from the filesystem: {}", file_path);
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_protocol_urls_match_httpx_message() {
        for url in ["notaurl", "http://", "://bad", "http:///path.pdf", "mailto:a@b.c", "data:x", "http://:80/x", "//host/x", "/rel/path", "x:y", "https://", "https:///x"] {
            match url_preflight(url).unwrap_err() {
                PdfSeamError::UnsupportedProtocol(msg) => {
                    assert_eq!(msg, "Request URL is missing an 'http://' or 'https://' protocol.", "url={}", url);
                }
                other => panic!("{}: unexpected {:?}", url, other),
            }
        }
    }

    #[test]
    fn unsupported_schemes_match_httpx_message() {
        match url_preflight("ftp://host/x.pdf").unwrap_err() {
            PdfSeamError::UnsupportedProtocol(msg) => {
                assert_eq!(msg, "Request URL has an unsupported protocol 'ftp://'.");
            }
            other => panic!("unexpected {:?}", other),
        }
    }

    #[test]
    fn malformed_ports_match_invalidurl_message() {
        for (url, port) in [("https://[::1", ":1"), ("https://host:notaport/", "notaport")] {
            match url_preflight(url).unwrap_err() {
                PdfSeamError::InvalidURL(msg) => {
                    assert_eq!(msg, format!("Invalid port: '{}'", port), "url={}", url);
                }
                other => panic!("{}: unexpected {:?}", url, other),
            }
        }
    }

    #[test]
    fn valid_absolute_urls_pass_the_preflight() {
        for url in ["http://host/x.pdf", "https://host:8443/a", "https://[::1]:80/x", "http://host"] {
            assert!(url_preflight(url).is_ok(), "url={}", url);
        }
    }

    #[test]
    fn size_cap_boundary_is_strict_gt() {
        assert_eq!(check_size_cap(0).unwrap(), ());
        assert_eq!(check_size_cap(100).unwrap(), ());
        // Exactly at the cap succeeds (`>` not `>=`).
        assert_eq!(check_size_cap(MAX_DOWNLOAD_BYTES).unwrap(), ());
        let err = check_size_cap(MAX_DOWNLOAD_BYTES + 1).unwrap_err();
        assert_eq!(
            err,
            "Downloaded PDF exceeds the maximum supported size of 52428800 bytes."
        );
        assert!(check_size_cap(999_999_999_999).is_err());
    }

    #[test]
    fn assembly_joins_with_the_prefix() {
        assert_eq!(extract_text_assembly(&["Hello".into(), "World".into()]), "Text found in the PDF:\nHello\nWorld");
        // Empty element list keeps the trailing break.
        assert_eq!(extract_text_assembly(&[]), "Text found in the PDF:\n");
        // Embedded newlines pass through; assembly does not redact URLs.
        assert_eq!(extract_text_assembly(&["a\nb".into()]), "Text found in the PDF:\na\nb");
        assert_eq!(
            extract_text_assembly(&["see http://u?pw=secret".into()]),
            "Text found in the PDF:\nsee http://u?pw=secret"
        );
    }

    #[test]
    fn cleanup_removes_existing_files_and_ignores_missing_and_dirs() {
        let base = format!("{}/herc_pdf_cleanup_test_{}", std::env::temp_dir().display(), std::process::id());
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("mkdir");
        let file = format!("{}/a.pdf", base);
        std::fs::write(&file, "x").expect("write");
        let dir = format!("{}/d", base);
        std::fs::create_dir_all(&dir).expect("mkdir");
        assert_eq!(cleanup_temp_files(&[&file, &dir, &format!("{}/missing.pdf", base)]), 1);
        assert!(!std::path::Path::new(&file).exists());
        // The directory removal failed (swallowed) and the dir is still there.
        assert!(std::path::Path::new(&dir).is_dir());
        // A second pass is a no-op on the missing path.
        assert_eq!(cleanup_temp_files(&[&file]), 0);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn extract_offline_wraps_the_preflight_message() {
        let out = extract_text_offline("notaurl");
        assert_eq!(
            out,
            "An error occurred while extracting text: Request URL is missing an 'http://' or 'https://' protocol."
        );
        let out = extract_text_offline("https://[::1");
        assert_eq!(out, "An error occurred while extracting text: Invalid port: ':1'");
    }
}
