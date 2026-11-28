#![forbid(unsafe_code)]
//! Pure deterministic helpers ported from `testzeus_hercules` MCP and CLI utilities.
//!
//! - Path safety: `_hercules_root`, `_allowed_roots`,
//!   `_confine_path`, `_confine_prd_path` (delegates to `path_guard`);
//! - PRD source helpers: `_normalize_prd_source`, `_is_prd_url`,
//!   `_prd_url_credentials_error` (`urllib.parse.urlsplit` validation
//!   for userinfo detection);
//! - Display and path redaction: `_display_path`, `_scrub_paths`,
//!   `_replace_path_prefix`, `_display_optional`, `_display_summary`,
//!   `_display_prd` (URL redaction reuses `redact::redact_url`);
//! - Static config helpers: `_mcp_host`, `_mcp_port`, `_mcp_path`,
//!   `_env_flag` (delegates to `env_flags::env_flag`);
//! - CLI helpers: `compute_exit_code`,
//!   `_write_classification_into_bundle` (temp-file + atomic replace),
//!   `_print_banner`.
//!
//! Out of scope here: server transport, session locks, tool handlers, and
//! HTTP bearer middleware (`_apply_explicit_overrides`, `_finalize_exit_code`,
//! `a_main`, `SessionState`, `_EXEC_LOCK`).

use crate::config::{get_global_conf, ConfigError};
use crate::reporting::bundle::UNCLASSIFIED_TEXT;
use crate::utils::path_guard::{self, PathGuardError};
use crate::utils::redact;

// ── configuration ─────────────────────────────────────────────────────────────

/// `_hercules_root()`: `os.getenv("TESTZEUS_ROOT", os.getcwd())`.
pub fn hercules_root() -> String {
    match std::env::var("TESTZEUS_ROOT") {
        Ok(v) => v,
        Err(_) => std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
    }
}

/// `_env_flag(name)`: `os.getenv(name, "").strip().lower() in ("1","true","yes","on")`.
/// Identical outcomes to `env_flags::env_flag(name)` (default false): unset or
/// blank is false either way.
pub fn env_flag(name: &str) -> bool {
    crate::utils::env_flags::env_flag(name)
}

/// `_mcp_host()`: `os.getenv("MCP_HOST", "127.0.0.1")`.
pub fn mcp_host() -> String {
    std::env::var("MCP_HOST").unwrap_or_else(|_| "127.0.0.1".to_string())
}

/// `_mcp_port()`: `int(os.getenv("MCP_PORT", "8000"))`.
///
/// # Errors
/// `ValueError` upstream (`invalid literal for int() ...`) for non-integer text.
pub fn mcp_port() -> Result<i64, PathGuardError> {
    let raw = std::env::var("MCP_PORT").unwrap_or_else(|_| "8000".to_string());
    py_int_parse(&raw)
}
/// `_mcp_path()`: `os.getenv("MCP_PATH", "/mcp")`, forced to start with `/`.
pub fn mcp_path() -> String {
    let path = std::env::var("MCP_PATH").unwrap_or_else(|_| "/mcp".to_string());
    if path.starts_with('/') {
        path
    } else {
        format!("/{}", path)
    }
}

fn py_int_parse(text: &str) -> Result<i64, PathGuardError> {
    py_int_parse_impl(text.trim())
}

fn py_int_parse_impl(t: &str) -> Result<i64, PathGuardError> {
    let (neg, rest) = if let Some(r) = t.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = t.strip_prefix('+') {
        (false, r)
    } else {
        (false, t)
    };
    let bytes: Vec<char> = rest.chars().collect();
    if bytes.is_empty() {
        return Err(PathGuardError::new("ValueError", format!(
            "invalid literal for int() with base 10: '{}'", t)));
    }
    let mut clean = String::new();
    for (idx, ch) in bytes.iter().enumerate() {
        if *ch == '_' {
            let between = idx > 0
                && idx + 1 < bytes.len()
                && bytes[idx - 1].is_ascii_digit()
                && bytes[idx + 1].is_ascii_digit();
            if !between {
                return Err(PathGuardError::new("ValueError", format!(
                    "invalid literal for int() with base 10: '{}'", t)));
            }
        } else if ch.is_ascii_digit() {
            clean.push(*ch);
        } else {
            return Err(PathGuardError::new("ValueError", format!(
                "invalid literal for int() with base 10: '{}'", t)));
        }
    }
    if clean.is_empty() {
        return Err(PathGuardError::new("ValueError", format!(
            "invalid literal for int() with base 10: '{}'", t)));
    }
    match clean.parse::<i64>() {
        Ok(v) => Ok(if neg { -v } else { v }),
        Err(_) => Ok(if neg { i64::MIN } else { i64::MAX }),
    }
}

// ── path safety ───────────────────────────────────────────────────────────────

pub fn allowed_roots() -> Vec<String> {
    let mut roots = vec![hercules_root()];
    let conf_pair: Option<(String, String)> = (|| {
        let global = match get_global_conf().lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        // Both getters are evaluated before the append; a failure in either
        // drops both (upstream list construction inside `roots += [...]`).
        let project = global.get_project_source_root()?;
        let test_data = global.get_test_data_path()?;
        Ok::<(String, String), ConfigError>((project, test_data))
    })()
    .ok();
    if let Some((project, test_data)) = conf_pair {
        roots.push(project);
        roots.push(test_data);
    }
    let extra = std::env::var("HERCULES_MCP_ALLOWED_ROOTS").unwrap_or_default();
    for item in extra.split(':') {
        if !item.trim().is_empty() {
            roots.push(item.to_string());
        }
    }
    roots
}

/// `_confine_path(path, label, extra_roots=())`: realpath + prefix check inside
/// the allowed roots.
///
/// # Errors
/// `PathOutsideRootsError` when the path is outside every allowed root.
pub fn confine_path(path: &str, label: &str, extra_roots: &[String]) -> Result<String, PathGuardError> {
    let mut roots = allowed_roots();
    roots.extend(extra_roots.iter().cloned());
    path_guard::resolve_within(path, &roots, label)
}

/// `_confine_prd_path(path, extra_roots=())`: confine AND require a plain
/// document type (dotfiles / config / secret names refused even inside a root).
///
/// # Errors
/// `PathOutsideRootsError` / `ForbiddenFileError` (see `path_guard`).
pub fn confine_prd_path(path: &str, extra_roots: &[String]) -> Result<String, PathGuardError> {
    let resolved = confine_path(path, "prd_path", extra_roots)?;
    path_guard::check_prd_document(&resolved, "prd_path")?;
    Ok(resolved)
}

// ── PRD source ────────────────────────────────────────────────────────────────

/// `_normalize_prd_source(value)`: strip whitespace; lowercase the scheme of an
/// `http(s)://` URL so `HTTP://` is recognised as a URL downstream.
pub fn normalize_prd_source(value: Option<&str>) -> String {
    let text = value.unwrap_or("").trim();
    let lower = text.to_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        // scheme, sep, rest = text.partition("://")
        if let Some(idx) = text.find("://") {
            return format!("{}://{}", text[..idx].to_lowercase(), &text[idx + 3..]);
        }
    }
    text.to_string()
}

/// `_is_prd_url(value)`: case-sensitive `http://` / `https://` prefix check
/// (callers pass the normalized value).
pub fn is_prd_url(value: &str) -> bool {
    value.starts_with("http://") || value.starts_with("https://")
}

fn urlsplit_userinfo(url: &str) -> Result<(Option<&str>, Option<&str>, Option<&str>), ()> {
    let after_scheme = match url.find("://") {
        Some(idx) => &url[idx + 3..],
        None => url, // relative URL — netloc is empty
    };
    let end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let netloc = &after_scheme[..end];
    // CPython urlsplit: unbalanced brackets -> ValueError("Invalid IPv6 URL").
    if netloc.contains('[') != netloc.contains(']') {
        return Err(());
    }
    let (userinfo, _hostport) = match netloc.rfind('@') {
        Some(idx) => (Some(&netloc[..idx]), Some(&netloc[idx + 1..])),
        None => (None, Some(netloc)),
    };
    let (username, password) = match userinfo {
        Some(ui) => match ui.find(':') {
            Some(idx) => (Some(&ui[..idx]), Some(&ui[idx + 1..])),
            None => (Some(ui), None),
        },
        None => (None, None),
    };
    Ok((Some(netloc), username, password))
}

/// `_prd_url_credentials_error(url)`: error text when a PRD URL embeds userinfo
/// (it would be persisted and echoed), else `None`.
pub fn prd_url_credentials_error(url: &str) -> Option<String> {
    let has_userinfo = match urlsplit_userinfo(url) {
        Ok((netloc, username, password)) => {
            username.is_some() || password.is_some() || netloc.unwrap_or("").contains('@')
        }
        Err(()) => {
            // except ValueError: "@" in url.split("/", 3)[2] if url.count("/") >= 2 else False
            if url.matches('/').count() >= 2 {
                url.splitn(4, '/').nth(2).map(|p| p.contains('@')).unwrap_or(false)
            } else {
                false
            }
        }
    };
    if has_userinfo {
        return Some(
            "prd_path URLs must not embed credentials (user:password@host); pass a public URL, or a token via a query parameter the host accepts.".to_string(),
        );
    }
    None
}

// ── display / scrub ───────────────────────────────────────────────────────────

/// `Path(p).name` semantics: final path component; `""` for `""`, `"/"`, `"."`,
/// `".."` endings.
fn path_name(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    let last = match trimmed.rfind('/') {
        Some(idx) => &trimmed[idx + 1..],
        None => trimmed,
    };
    if last.is_empty() || last == "." || last == ".." {
        return String::new();
    }
    last.to_string()
}

/// `Path(p).resolve()` best effort: absolute + symlink-resolved for the
/// existing prefix, `..` normalized (pathlib strict=False / os.path.realpath
/// agree for the deterministic surfaces exercised here).
fn resolve_path(path: &str) -> String {
    path_guard::realpath_best_effort(path)
}

fn relative_to_root(path: &str, root: &str) -> Option<String> {
    let p = path.trim_start_matches('/');
    let r = root.trim_start_matches('/');
    let pcomps: Vec<&str> = p.split('/').filter(|c| !c.is_empty()).collect();
    let rcomps: Vec<&str> = r.split('/').filter(|c| !c.is_empty()).collect();
    if rcomps.is_empty() {
        // root "/" — everything is inside it; relative form is the path itself.
        return Some(pcomps.join("/"));
    }
    if pcomps.len() < rcomps.len() {
        return None;
    }
    for (x, y) in pcomps.iter().zip(rcomps.iter()) {
        if x != y {
            return None;
        }
    }
    let rest = &pcomps[rcomps.len()..];
    Some(if rest.is_empty() {
        ".".to_string()
    } else {
        rest.join("/")
    })
}

/// `_display_path(path)`: tool-result echo form — path relative to the
/// Hercules root, or just the basename for paths outside it.
pub fn display_path(path: &str) -> String {
    let root_real = resolve_path(&hercules_root());
    let path_real = resolve_path(path);
    match relative_to_root(&path_real, &root_real) {
        Some(rel) => rel,
        None => path_name(path),
    }
}

/// `_display_optional(path)`: `None`/empty stay `None`.
pub fn display_optional(path: Option<&str>) -> Option<String> {
    match path {
        Some(p) if !p.is_empty() => Some(display_path(p)),
        _ => None,
    }
}

/// `_display_prd(value)`: URLs lose userinfo + secret query values
/// (`redact::redact_url`), local paths go through `display_path`.
pub fn display_prd(value: &str) -> String {
    if value.is_empty() {
        return value.to_string();
    }
    if is_prd_url(value) {
        redact::redact_url(value)
    } else {
        display_path(value)
    }
}

/// `_replace_path_prefix(text, prefix, replacement, keep_sep)` — byte-exact
/// reimplementation of the upstream regex
/// `(?<![\w\-~.])re.escape(prefix + os.sep)` (`keep_sep`) /
/// `(?<![\w\-~.])re.escape(prefix)(?![\w\-~]|\.\w)` (`!keep_sep`).
///
/// The match must not start mid-component (root `/app` never garbles
/// `/application/x`); `re.sub` replaces every leftmost non-overlapping match.
pub fn replace_path_prefix(text: &str, prefix: &str, replacement: &str, keep_sep: bool) -> String {
    let needle: String = if keep_sep {
        format!("{}{}", prefix, '/')
    } else {
        prefix.to_string()
    };
    if needle.is_empty() {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    // Byte offsets of each char for cheap slicing.
    let mut starts: Vec<usize> = Vec::with_capacity(chars.len() + 1);
    let mut off = 0usize;
    for c in &chars {
        starts.push(off);
        off += c.len_utf8();
    }
    starts.push(off);
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize; // char index scan cursor
    while i < chars.len() {
        // try to match needle at char index i
        let mut matched = 0usize; // needle char count
        let mut j = i;
        for nc in needle.chars() {
            if j < chars.len() && chars[j] == nc {
                j += 1;
                matched += 1;
            } else {
                break;
            }
        }
        if matched == needle.chars().count() {
            let prev_ok = i == 0
                || (!is_word(chars[i - 1])
                    && chars[i - 1] != '-'
                    && chars[i - 1] != '~'
                    && chars[i - 1] != '.');
            let ahead_ok = if keep_sep {
                true
            } else {
                // (?![\w\-~]|\.\w)
                if j >= chars.len() {
                    true
                } else {
                    let c = chars[j];
                    if is_word(c) || c == '-' || c == '~' {
                        false
                    } else if c == '.' && j + 1 < chars.len() && is_word(chars[j + 1]) {
                        false
                    } else {
                        true
                    }
                }
            };
            if prev_ok && ahead_ok {
                out.push_str(replacement);
                i = j;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// `_scrub_paths(text)`: rewrite the host's absolute Hercules-root / home paths
/// inside free text. `<root>/opt/output/x` becomes `opt/output/x`; the root
/// itself becomes `.`; home becomes `~`/`~/`. Other paths are untouched.
pub fn scrub_paths(text: &str) -> String {
    if text.is_empty() {
        return text.to_string();
    }
    let mut out = text.to_string();
    let root = hercules_root();
    let mut variants: Vec<String> = Vec::new();
    variants.push(abspath(&root));
    variants.push(resolve_path(&root));
    // set(root_variants), sorted by len desc (stable): longest first.
    variants.sort();
    variants.dedup();
    variants.retain(|item| !item.is_empty() && item != "/");
    variants.sort_by_key(|item| std::cmp::Reverse(item.chars().count()));
    for root_variant in &variants {
        out = replace_path_prefix(&out, root_variant, "", true);
        out = replace_path_prefix(&out, root_variant, ".", false);
    }
    let home = std::env::var("HOME").unwrap_or_default();
    if !home.is_empty() && home != "/" {
        out = replace_path_prefix(&out, &home, "~/", true);
        out = replace_path_prefix(&out, &home, "~", false);
    }
    out
}

/// `os.path.abspath(path)`: join with cwd when relative, then normalize
/// (`.`/`..` collapsed, trailing separators removed, `//` → `/`).
fn abspath(path: &str) -> String {
    let joined = if path.starts_with('/') {
        path.to_string()
    } else {
        let cwd = std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        format!("{}/{}", cwd, path)
    };
    let mut parts: Vec<&str> = Vec::new();
    for comp in joined.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    format!("/{}", parts.join("/"))
}

const SUMMARY_PATH_KEYS: [&str; 4] = ["junit_xml", "report_md", "feature_file", "html"];

/// `_display_summary(summary)`: copy of a run summary with its filesystem paths
/// rendered via `display_path` (key order preserved). Non-dict summaries pass
/// through unchanged; a truthy non-string path value raises upstream
/// `TypeError` (pathlib `os.fspath`).
///
/// # Errors
/// `TypeError` when a truthy path-key/bundle value is not a string.
pub fn display_summary(summary: &serde_json::Value) -> Result<serde_json::Value, PathGuardError> {
    let obj = match summary {
        serde_json::Value::Object(map) => map,
        other => return Ok(other.clone()),
    };
    let mut shown = obj.clone();
    for key in SUMMARY_PATH_KEYS {
        match shown.get(key) {
            Some(serde_json::Value::String(s)) if !s.is_empty() => {
                shown.insert(key.to_string(), serde_json::Value::String(display_path(s)));
            }
        // Python truthiness: 0/0.0/false/null/{}/[] are falsy and skipped;
        // any other non-string truthy value hits Path(value) -> TypeError.
            Some(v) if crate::intelligence::pycompat::py_truthy(v) => {
                return Err(PathGuardError::new("TypeError", format!(
                    "argument should be a str or an os.PathLike object where __fspath__ returns a str, not '{}'",
                    crate::intelligence::pycompat::py_type_name(v)
                )));
            }
            _ => {}
        }
    }
    if let Some(serde_json::Value::Array(items)) = shown.get("bundles").cloned() {
        let mut shown_bundles: Vec<serde_json::Value> = Vec::new();
        for item in &items {
            match item {
                serde_json::Value::String(s) if !s.is_empty() => {
                    shown_bundles.push(serde_json::Value::String(display_path(s)));
                }
                v if crate::intelligence::pycompat::py_truthy(v) => {
                    return Err(PathGuardError::new("TypeError", format!(
                        "argument should be a str or an os.PathLike object where __fspath__ returns a str, not '{}'",
                        crate::intelligence::pycompat::py_type_name(v)
                    )));
                }
                _ => {}
            }
        }
        shown.insert("bundles".to_string(), serde_json::Value::Array(shown_bundles));
    }
    Ok(serde_json::Value::Object(shown))
}

// ── __main__.py deterministic helpers ─────────────────────────────────────────

/// `compute_exit_code(run_summaries)`: 1 when any run failed or errored, else 0.
///
/// # Errors
/// Upstream comparison/attribute semantics: a non-dict item raises
/// `AttributeError` (`... object has no attribute 'get'`), a non-numeric
/// `failed`/`errors` value raises `TypeError` (`'>' not supported ...`), a
/// non-iterable `run_summaries` raises `TypeError` (`... is not iterable`).
pub fn compute_exit_code(run_summaries: &serde_json::Value) -> Result<i64, PathGuardError> {
    let items: Vec<&serde_json::Value> = match run_summaries {
        serde_json::Value::Null => Vec::new(), // `run_summaries or []`
        serde_json::Value::Array(items) => items.iter().collect(),
        // `for summary in <dict>` iterates keys (str), which then lack `.get`.
        serde_json::Value::Object(_) => {
            return Err(PathGuardError::new(
                "AttributeError",
                "'str' object has no attribute 'get'",
            ))
        }
        other => {
            return Err(PathGuardError::new(
                "TypeError",
                format!(
                    "'{}' object is not iterable",
                    crate::intelligence::pycompat::py_type_name(other)
                ),
            ))
        }
    };
    for summary in items {
        let obj = match summary {
            serde_json::Value::Object(map) => map,
            other => {
                return Err(PathGuardError::new(
                    "AttributeError",
                    format!(
                        "'{}' object has no attribute 'get'",
                        crate::intelligence::pycompat::py_type_name(other)
                    ),
                ))
            }
        };
        for key in ["failed", "errors"] {
            // .get(key, 0): an ABSENT key defaults to 0 (no comparison); a
            // present null value is None and raises upstream TypeError.
            let value = match obj.get(key) {
                None => continue,
                Some(v) => v.clone(),
            };
            if py_number_gt_zero(&value)? {
                return Ok(1);
            }
        }
    }
    Ok(0)
}

/// `value > 0` with CPython semantics for JSON scalars: numbers and bools
/// compare numerically (bool True == 1), anything else raises `TypeError`
/// (`'>' not supported between instances of 'X' and 'int'`).
fn py_number_gt_zero(value: &serde_json::Value) -> Result<bool, PathGuardError> {
    let bad = |name: &str| {
        Err(PathGuardError::new(
            "TypeError",
            format!(
                "'>' not supported between instances of '{}' and 'int'",
                name
            ),
        ))
    };
    match value {
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i > 0)
            } else if let Some(f) = n.as_f64() {
                Ok(f > 0.0)
            } else {
                Ok(true) // u64 beyond i64 is certainly positive
            }
        }
        serde_json::Value::Bool(b) => Ok(*b),
        serde_json::Value::Null => bad("NoneType"),
        serde_json::Value::String(_) => bad("str"),
        serde_json::Value::Array(_) => bad("list"),
        serde_json::Value::Object(_) => bad("dict"),
    }
}

/// Pure transform of `_write_classification_into_bundle`: replace the
/// `UNCLASSIFIED_TEXT` placeholder everywhere, or append the classification
/// section under a normalized tail.
pub fn classification_transform(content: &str, classification_markdown: &str) -> String {
    if content.contains(UNCLASSIFIED_TEXT) {
        content.replace(UNCLASSIFIED_TEXT, classification_markdown)
    } else {
        format!(
            "{}\n\n## Classification\n\n{}\n",
            content.trim_end_matches('\n'),
            classification_markdown
        )
    }
}

/// Atomically update `bundle.md` with the failure classification markdown section.
pub fn write_classification_into_bundle(bundle_md: &str, classification_markdown: &str) {
    let tmp_path = format!("{}.{}.tmp", bundle_md, std::process::id());
    let outcome = (|| -> std::io::Result<()> {
        let content = std::fs::read_to_string(bundle_md)?;
        let content = classification_transform(&content, classification_markdown);
        std::fs::write(&tmp_path, content)?;
        os_replace(&tmp_path, bundle_md)?;
        Ok(())
    })();
    if let Err(exc) = outcome {
        crate::log_info!(
            "Could not write classification into {}: {}",
            bundle_md,
            exc
        );
        let _ = std::fs::remove_file(&tmp_path);
    }
}

/// `os.replace(src, dst)`.
fn os_replace(src: &str, dst: &str) -> std::io::Result<()> {
    std::fs::rename(src, dst)
}

pub const BANNER_TEXT: &str = "\n #######   //  ########\n   ###    //        ##\n   ###   //___     ##\n   ###      //   ##\n   ###     //   ##\n   ###    //   #########\n\n";

/// `_print_banner()` — returns the exact stdout bytes it would print.
pub fn print_banner() -> &'static str {
    BANNER_TEXT
}
