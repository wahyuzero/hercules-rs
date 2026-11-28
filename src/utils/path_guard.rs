#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/utils/path_guard.py`.
//!
//! Confines model/client-supplied filesystem paths to configured roots.
//!
//! Two entry points share this module (upstream doc, verbatim):
//!
//! * [`resolve_within`](`resolve_within`): strict containment check against
//!   explicit roots (MCP session / PRD paths).
//! * [`resolve_in_roots`]: API tooling (multipart uploads, Hurl suites,
//!   OpenAPI specs); roots default to `TEST_DATA_PATH`, `PROJECT_SOURCE_ROOT`
//!   and any extra roots in `API_ALLOWED_PATHS` (`os.pathsep`-separated).
//!   Relative paths are tried against each root.
//!
//! Paths are resolved with `realpath` first, so `..` traversal and symlinks
//! that leave a root are rejected.
//!
//! Adaptations (documented, semantics-preserving):
//!
//! * The three exception classes map onto [`PathGuardError`] with
//!   `class()` == `"PathOutsideRootsError"` / `"ForbiddenFileError"` /
//!   `"PathConfinementError"` (all `ValueError` subclasses upstream).
//! * `os.path.realpath` is ported verbatim from CPython 3.14
//!   `posixpath.realpath` (non-strict): components resolve left to right,
//!   symlink tails (dangling included) resolve to their targets, missing
//!   components stay lexical (`realpath_best_effort`).
//! * `fnmatch.fnmatchcase` is a hand-rolled case-sensitive glob matcher
//!   (`*`, `?`, `[seq]`/`[!seq]` with ranges, unterminated `[` literal).
//! * Roots default-read via [`allowed_roots`] from the global configuration
//!   singleton (`crate::config::get_global_conf()`), exactly like upstream's
//!   `get_global_conf().get_config()` reads.
//! * `os.path.*` helpers are reproduced with POSIX semantics.

use std::collections::HashSet;
use std::fmt;
use std::sync::{Mutex, OnceLock};

use serde_json::Value;


pub const PRD_ALLOWED_EXTENSIONS: [&str; 6] = [".md", ".markdown", ".txt", ".rst", ".pdf", ".docx"];

/// Basenames that hold secrets/state and must never be read or served on
/// behalf of a client (matched case-insensitively with fnmatch; every
/// dotfile is refused as well). Upstream `SENSITIVE_NAME_PATTERNS`, verbatim.
pub const SENSITIVE_NAME_PATTERNS: [&str; 10] = [
    "agents_llm_config*",
    "*.env",
    ".env*",
    "*.pem",
    "*.key",
    "sessions.json",
    "selector_store.json",
    "hercules_history.db*",
    "*.db",
    "*.sqlite*",
];

/// Domain error carrying the upstream exception class name.
#[derive(Debug, Clone)]
pub struct PathGuardError {
    class: &'static str,
    message: String,
}

impl PathGuardError {
    pub fn new(class: &'static str, message: impl Into<String>) -> Self {
        Self { class, message: message.into() }
    }

    /// `PathOutsideRootsError` — the path resolves outside every allowed root.
    pub fn path_outside_roots(message: impl Into<String>) -> Self {
        Self::new("PathOutsideRootsError", message)
    }

    /// `ForbiddenFileError` — the file type or name is not permitted, even
    /// inside an allowed root.
    pub fn forbidden_file(message: impl Into<String>) -> Self {
        Self::new("ForbiddenFileError", message)
    }

    /// `PathConfinementError` — resolve_in_roots refusal (outside roots or a
    /// sensitive/secret file name).
    pub fn path_confinement(message: impl Into<String>) -> Self {
        Self::new("PathConfinementError", message)
    }

    pub fn class(&self) -> &'static str {
        self.class
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for PathGuardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

impl std::error::Error for PathGuardError {}


fn path_join(base: &str, name: &str) -> String {
    if base.is_empty() {
        return name.to_string();
    }
    if base.ends_with('/') {
        format!("{}{}", base, name)
    } else {
        format!("{}/{}", base, name)
    }
}

fn isabs(path: &str) -> bool {
    path.starts_with('/')
}

/// `os.path.normpath` (POSIX).
fn normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let absolute = path.starts_with('/');
    let mut stack: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                if let Some(top) = stack.last() {
                    if *top != ".." {
                        stack.pop();
                        continue;
                    }
                }
                if !absolute {
                    stack.push("..");
                }
            }
            other => stack.push(other),
        }
    }
    let joined = stack.join("/");
    if absolute {
        format!("/{}", joined)
    } else if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

/// `os.path.abspath`.
fn abspath(path: &str) -> String {
    if path.starts_with('/') {
        normpath(path)
    } else {
        match std::env::current_dir() {
            Ok(cwd) => normpath(&format!("{}/{}", cwd.to_string_lossy(), path)),
            Err(_) => normpath(path),
        }
    }
}

/// `os.path.basename` — everything after the last separator; trailing
/// separators are NOT stripped (basename("/a/b/") == "").
fn basename(path: &str) -> String {
    match path.rfind('/') {
        Some(idx) => path[idx + 1..].to_string(),
        None => path.to_string(),
    }
}

/// `os.path.expanduser` for `~` / `~/...` (HOME-based; `~user` forms are left
/// untouched like upstream when no passwd entry is resolvable).
fn expanduser(path: &str) -> String {
    if path == "~" {
        return match std::env::var("HOME") {
            Ok(home) if !home.is_empty() => home,
            _ => path.to_string(),
        };
    }
    if let Some(rest) = path.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            if !home.is_empty() {
                return format!("{}/{}", home.trim_end_matches('/'), rest);
            }
        }
    }
    path.to_string()
}

/// `os.path.realpath` (CPython 3.14 `posixpath.realpath`, `strict=False`) —
/// ported verbatim: symlinks are resolved LEFT TO RIGHT while walking the
/// components, INCLUDING a dangling final symlink (its target is resolved
/// lexically), `..` pops the accumulated path without lstat, and components
/// whose lstat fails are kept as text. The resolved path stays absolute
/// throughout (cwd for relative inputs, `"/"` for absolute ones), so no
/// final abspath is needed.
///
/// This differs from `std::fs::canonicalize`, which refuses a path whose
/// final (or intermediate) symlink is dangling — the previous prefix-split
/// fallback therefore left a dangling tail symlink unresolved and
/// `pub(crate)` for the extra_tools file-handler port (workspace-root
/// resolution needs the identical realpath observable behavior).
pub(crate) fn realpath_best_effort(path: &str) -> String {
    let mut resolved: String = if path.starts_with('/') {
        "/".to_string()
    } else {
        std::env::current_dir()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| "/".to_string())
    };
    // Unresolved parts in stack order (pop() from the back). `None` marks the
    // pending "symlink has been resolved" record CPython pushes as (path,
    // None) after readlink; markers never decrement `part_count`.
    let mut rest: Vec<Option<String>> = path.split('/').rev().map(|p| Some(p.to_string())).collect();
    let mut part_count = rest.len();
    // Symlink path -> fully resolved target; a `None` value marks a symlink
    // currently being resolved (loop detection).
    let mut seen: std::collections::HashMap<String, Option<String>> = std::collections::HashMap::new();

    while part_count > 0 {
        match rest.pop() {
            Some(None) => {
                // Resolved symlink target reached: record it and move on.
                if let Some(Some(link_path)) = rest.pop() {
                    seen.insert(link_path, Some(resolved.clone()));
                }
            }
            Some(Some(name)) => {
                part_count -= 1;
                if name.is_empty() || name == "." {
                    continue;
                }
                if name == ".." {
                    // path = path[:path.rindex(sep)] or sep (lexical pop).
                    resolved = match resolved.rfind('/') {
                        Some(idx) if idx > 0 => resolved[..idx].to_string(),
                        _ => "/".to_string(),
                    };
                    continue;
                }
                let newpath = if resolved == "/" {
                    format!("/{}", name)
                } else {
                    format!("{}/{}", resolved, name)
                };
                match std::fs::symlink_metadata(&newpath) {
                    Ok(md) if !md.file_type().is_symlink() => resolved = newpath,
                    Ok(_) => {
                        // A symlink — including a dangling final one.
                        if let Some(Some(target)) = seen.get(&newpath) {
                            // Fully resolved earlier: reuse the cached target.
                            resolved = target.clone();
                        } else if seen.contains_key(&newpath) {
                            // Symlink loop (non-strict): keep the path as-is.
                            resolved = newpath;
                        } else {
                            match std::fs::read_link(&newpath) {
                                Ok(target) => {
                                    let target = target.to_string_lossy().to_string();
                                    if target.starts_with('/') {
                                        // Absolute target: reset the resolved path.
                                        resolved = "/".to_string();
                                    }
                                    seen.insert(newpath.clone(), None);
                                    rest.push(Some(newpath));
                                    rest.push(None);
                                    let target_parts: Vec<Option<String>> = target
                                        .split('/')
                                        .rev()
                                        .map(|p| Some(p.to_string()))
                                        .collect();
                                    part_count += target_parts.len();
                                    rest.extend(target_parts);
                                }
                                Err(_) => resolved = newpath, // readlink OSError → ignored
                            }
                        }
                    }
                    Err(_) => resolved = newpath, // lstat OSError (missing tail) → kept lexically
                }
            }
            None => break,
        }
    }
    resolved
}

/// `_real(path)`: `os.path.realpath(os.path.expanduser(path))`.
fn _real(path: &str) -> String {
    realpath_best_effort(&expanduser(path))
}

fn path_exists(path: &str) -> bool {
    std::fs::metadata(path).is_ok()
}

/// `os.path.lexists` — symlinks count even when broken.
fn lexists(path: &str) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn commonpath_two(a: &str, b: &str) -> Option<String> {
    let abs_a = a.starts_with('/');
    let abs_b = b.starts_with('/');
    if abs_a != abs_b {
        return None;
    }
    let comps_a: Vec<&str> = a.split('/').filter(|c| !c.is_empty()).collect();
    let comps_b: Vec<&str> = b.split('/').filter(|c| !c.is_empty()).collect();
    let mut common: Vec<&str> = Vec::new();
    for (x, y) in comps_a.iter().zip(comps_b.iter()) {
        if x != y {
            break;
        }
        common.push(*x);
    }
    if abs_a {
        Some(format!("/{}", common.join("/")))
    } else if common.is_empty() {
        None
    } else {
        Some(common.join("/"))
    }
}

/// Python `repr(float)` — shortest round-trip digits (positional inside
/// `[-4, 16)`, scientific otherwise).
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

/// Python `str()` of a JSON-decoded value (config values are almost always
/// strings; other scalars render with Python semantics).
fn python_str(v: &Value) -> String {
    match v {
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
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(|item| python_repr_value(item)).collect();
            format!("[{}]", inner.join(", "))
        }
        Value::Object(map) => {
            let inner: Vec<String> = map
                .iter()
                .map(|(k, val)| format!("{}: {}", python_repr_str(k), python_repr_value(val)))
                .collect();
            format!("{{{}}}", inner.join(", "))
        }
    }
}

fn python_repr_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    let use_double = s.contains('\'') && !s.contains('"');
    let quote = if use_double { '"' } else { '\'' };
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

fn python_repr_value(v: &Value) -> String {
    match v {
        Value::String(s) => python_repr_str(s),
        other => python_str(other),
    }
}

/// Python truthiness of a JSON-decoded value.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(u) = n.as_u64() {
                u != 0
            } else {
                n.as_f64().map(|f| f != 0.0).unwrap_or(false)
            }
        }
        Value::String(s) => !s.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// Python `fnmatch.fnmatchcase` (case-sensitive glob matching).
fn fnmatchcase(name: &str, pattern: &str) -> bool {
    let name_chars: Vec<char> = name.chars().collect();
    let pat_chars: Vec<char> = pattern.chars().collect();
    fnmatch_inner(&name_chars, &pat_chars)
}

fn fnmatch_inner(name: &[char], pat: &[char]) -> bool {
    if pat.is_empty() {
        return name.is_empty();
    }
    match pat[0] {
        '*' => {
            for k in 0..=name.len() {
                if fnmatch_inner(&name[k..], &pat[1..]) {
                    return true;
                }
            }
            false
        }
        '?' => !name.is_empty() && fnmatch_inner(&name[1..], &pat[1..]),
        '[' => {
            if name.is_empty() {
                return false;
            }
            let mut j = 1usize;
            let negate = j < pat.len() && pat[j] == '!';
            if negate {
                j += 1;
            }
            if j < pat.len() && pat[j] == ']' {
                j += 1;
            }
            let start = j;
            while j < pat.len() && pat[j] != ']' {
                j += 1;
            }
            if j >= pat.len() {
                // Unterminated bracket: literal '['.
                return name[0] == '[' && fnmatch_inner(&name[1..], &pat[1..]);
            }
            let stuff = &pat[start..j];
            let c = name[0];
            let mut matched = false;
            let mut k = 0usize;
            while k < stuff.len() {
                if k + 2 < stuff.len() && stuff[k + 1] == '-' {
                    if c >= stuff[k] && c <= stuff[k + 2] {
                        matched = true;
                    }
                    k += 3;
                } else {
                    if c == stuff[k] {
                        matched = true;
                    }
                    k += 1;
                }
            }
            if negate {
                matched = !matched;
            }
            if matched {
                fnmatch_inner(&name[1..], &pat[j + 1..])
            } else {
                false
            }
        }
        c => !name.is_empty() && name[0] == c && fnmatch_inner(&name[1..], &pat[1..]),
    }
}

/// POSIX `os.path.splitext` (`..a` has no extension; `a.` keeps the dot).
fn splitext_posix(path: &str) -> (String, String) {
    let (dir, fname) = match path.rfind('/') {
        Some(k) => (&path[..k + 1], &path[k + 1..]),
        None => ("", path),
    };
    let chars: Vec<char> = fname.chars().collect();
    let mut ext_start: Option<usize> = None;
    for idx in (0..chars.len()).rev() {
        if chars[idx] == '.' {
            if idx == 0 {
                break;
            }
            // A dot run at the start of the basename is not an extension.
            if chars[..idx].iter().all(|&c| c == '.') {
                break;
            }
            ext_start = Some(idx);
            break;
        }
    }
    match ext_start {
        Some(char_idx) => {
            let byte_idx = fname
                .char_indices()
                .nth(char_idx)
                .map(|(b, _)| b)
                .unwrap_or(fname.len());
            (format!("{}{}", dir, &fname[..byte_idx]), fname[byte_idx..].to_string())
        }
        None => (path.to_string(), String::new()),
    }
}

// ---------------------------------------------------------------------------
// Overbroad-root warning dedup (upstream `_WARNED_OVERBROAD_ROOTS`).
// ---------------------------------------------------------------------------

static _WARNED_OVERBROAD_ROOTS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn warned_overbroad_once(root: &str) -> bool {
    let set = _WARNED_OVERBROAD_ROOTS.get_or_init(|| Mutex::new(HashSet::new()));
    let mut guard = match set.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    guard.insert(root.to_string())
}

/// Emit a bare overbroad-root warning line once per root to stderr.
fn warn_overbroad_root_bare(root: &str) {
    if warned_overbroad_once(root) {
        use std::io::Write;
        let _ = writeln!(
            std::io::stderr(),
            "Ignoring allowed root {}: the filesystem root and the home directory are too broad; configure a specific project directory instead.",
            python_repr_str(root)
        );
    }
}

// ---------------------------------------------------------------------------
// Public API (1:1 upstream surface).
// ---------------------------------------------------------------------------

/// True for dotfiles and names matching `SENSITIVE_NAME_PATTERNS`
/// (basename only).
pub fn is_sensitive_name(name: &str) -> bool {
    let base = basename(&name.trim_end_matches(['/', '\\'])).to_lowercase();
    if base.is_empty() {
        return false;
    }
    base.starts_with('.') || SENSITIVE_NAME_PATTERNS.iter().any(|pattern| fnmatchcase(&base, pattern))
}

pub fn check_prd_document(path: &str, label: &str) -> Result<(), PathGuardError> {
    if path.contains('\x00') {
        return Err(PathGuardError::forbidden_file(format!(
            "{} contains an invalid character.",
            label
        )));
    }
    let real = _real(path);
    for candidate in [path, real.as_str()] {
        if is_sensitive_name(candidate) {
            // Upstream reprs the whole `{basename or path!r}` expression
            let base = basename(&path.trim_end_matches('/'));
            let shown = python_repr_str(&if base.is_empty() { path.to_string() } else { base });
            return Err(PathGuardError::forbidden_file(format!(
                "{} {} is not an allowed PRD document.",
                label, shown
            )));
        }
    }
    let extension = splitext_posix(&real).1.to_lowercase();
    if !PRD_ALLOWED_EXTENSIONS.contains(&extension.as_str()) {
        let mut sorted: Vec<&str> = PRD_ALLOWED_EXTENSIONS.iter().copied().collect();
        sorted.sort();
        let shown = if extension.is_empty() {
            "'no extension'".to_string()
        } else {
            python_repr_str(&extension)
        };
        return Err(PathGuardError::forbidden_file(format!(
            "{} must be one of {} (got {}).",
            label,
            sorted.join(", "),
            shown
        )));
    }
    Ok(())
}

/// True for the filesystem root (or drive root) and the user's home directory.
fn _is_overbroad_root(root: &str) -> bool {
    let real_root = _real(root);
    let parent = match real_root.rfind('/') {
        Some(0) => "/".to_string(),
        Some(idx) => real_root[..idx].to_string(),
        None => String::new(),
    };
    if !parent.is_empty() && parent == real_root {
        return true;
    }
    // Python: os.path.dirname(real_root) == real_root for "/" (its dirname is
    // itself); for relative paths without separators dirname is "".
    real_root == _real("~")
}

/// True when `path` (after symlink resolution) is `root` or inside it.
pub fn is_within(path: &str, root: &str) -> bool {
    let real_root = _real(root);
    let real_path = _real(path);
    match commonpath_two(&real_path, &real_root) {
        Some(common) => common == real_root,
        None => false, // ValueError / OSError upstream
    }
}

pub fn resolve_within(path: &str, roots: &[String], label: &str) -> Result<String, PathGuardError> {
    let mut candidates: Vec<String> = Vec::new();
    for root in roots {
        if root.is_empty() {
            continue;
        }
        if _is_overbroad_root(root) {
            // "/" or $HOME would neuter confinement.
            warn_overbroad_root_bare(root);
            continue;
        }
        candidates.push(root.clone());
    }
    if path.is_empty() {
        return Err(PathGuardError::path_outside_roots(format!("{} is empty", label)));
    }
    if path.contains('\x00') {
        return Err(PathGuardError::path_outside_roots(format!(
            "{} contains an invalid character",
            label
        )));
    }
    for root in &candidates {
        if is_within(path, root) {
            return Ok(_real(path));
        }
    }
    let base = basename(&path.trim_end_matches('/'));
    let shown = python_repr_str(&if base.is_empty() { path.to_string() } else { base });
    Err(PathGuardError::path_outside_roots(format!(
        "{} {} is outside the allowed roots; place it under the project/test-data directory or add its directory to the allowed roots setting.",
        label, shown
    )))
}

/// Return the de-duplicated, symlink-resolved roots model-supplied paths may
/// live in (read from the global configuration singleton).
pub fn allowed_roots() -> Vec<String> {
    let global = match crate::config::get_global_conf().lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let config = global.get_config().clone();
    drop(global);
    let mut candidates: Vec<String> = Vec::new();
    for key in ["TEST_DATA_PATH", "PROJECT_SOURCE_ROOT"] {
        let value = config.get(key).cloned().unwrap_or(Value::Null);
        if truthy(&value) {
            candidates.push(python_str(&value));
        }
    }
    let extra = match config.get("API_ALLOWED_PATHS") {
        Some(value) if truthy(value) => python_str(value),
        _ => String::new(),
    };
    for part in extra.split(':') {
        // os.pathsep on POSIX
        let part = part.trim();
        if !part.is_empty() {
            candidates.push(part.to_string());
        }
    }
    let mut roots: Vec<String> = Vec::new();
    for candidate in candidates {
        let resolved = realpath_best_effort(&abspath(&candidate));
        if !roots.contains(&resolved) {
            roots.push(resolved);
        }
    }
    roots
}

/// `is_sensitive_name` on the basename, ignoring the '.'/'..' directory
/// references.
fn _names_sensitive_file(path: &str) -> bool {
    let base = basename(&path.trim_end_matches(['/', '\\']));
    if base.is_empty() || base == "." || base == ".." {
        return false;
    }
    is_sensitive_name(&base)
}

/// `os.path.commonpath([resolved, root]) == root`.
fn _inside(resolved: &str, root: &str) -> bool {
    match commonpath_two(resolved, root) {
        Some(common) => common == root,
        None => false,
    }
}

/// Return the first confined, existing candidate for `text`.
fn _resolve_candidates(text: &str, allowed: &[String]) -> Result<String, PathGuardError> {
    let candidates: Vec<String> = if isabs(text) {
        vec![text.to_string()]
    } else {
        let mut candidates: Vec<String> = allowed.iter().map(|root| path_join(root, text)).collect();
        candidates.push(abspath(text));
        candidates
    };
    let mut confined: Vec<String> = Vec::new();
    let mut escaped = false;
    for candidate in &candidates {
        let resolved = realpath_best_effort(candidate);
        if allowed.iter().any(|root| _inside(&resolved, root)) {
            if path_exists(&resolved) {
                return Ok(resolved);
            }
            confined.push(resolved);
        } else if lexists(candidate) {
            // Something exists at the requested name but resolves outside the
            // roots (traversal or a symlink): refuse instead of falling back.
            escaped = true;
        }
    }
    if !confined.is_empty() && !escaped {
        return Ok(confined[0].clone());
    }
    Err(PathGuardError::path_confinement(format!(
        "Access denied: '{}' is outside the allowed roots ({}). Place the file under the test data folder or the project root, or list its folder in API_ALLOWED_PATHS.",
        text,
        if allowed.is_empty() {
            "none configured".to_string()
        } else {
            allowed.join(", ")
        }
    )))
}

pub fn resolve_in_roots(path: &str, roots: Option<&[String]>) -> Result<String, PathGuardError> {
    // Python: text = str(path or "")
    let text = if path.is_empty() { String::new() } else { path.to_string() };
    if text.trim().is_empty() || text.contains('\x00') {
        return Err(PathGuardError::path_confinement("Path is empty or invalid."));
    }
    let raw_roots: Vec<String> = match roots {
        Some(roots) => roots.iter().filter(|root| !root.is_empty()).cloned().collect(),
        None => allowed_roots(),
    };
    let mut allowed: Vec<String> = Vec::new();
    for root in &raw_roots {
        if _is_overbroad_root(root) {
            warn_overbroad_root_bare(root);
            continue;
        }
        allowed.push(realpath_best_effort(&abspath(root)));
    }
    if _names_sensitive_file(&text) {
        return Err(PathGuardError::path_confinement(format!(
            "Access denied: '{}' looks like a secret or state file and cannot be used.",
            basename(&text.trim_end_matches('/'))
        )));
    }
    let resolved_path = _resolve_candidates(&text, &allowed)?;
    if _names_sensitive_file(&resolved_path) {
        return Err(PathGuardError::path_confinement(format!(
            "Access denied: '{}' resolves to a secret or state file and cannot be used.",
            basename(&resolved_path.trim_end_matches('/'))
        )));
    }
    Ok(resolved_path)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> String {
        let dir = std::env::temp_dir().join(format!("herc_pg_{}_{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.to_string_lossy().to_string()
    }

    #[test]
    fn sensitive_name_patterns() {
        assert!(is_sensitive_name("agents_llm_config.json"));
        assert!(is_sensitive_name("/etc/project/.env"));
        assert!(is_sensitive_name(".env.local"));
        assert!(is_sensitive_name("server.pem"));
        assert!(is_sensitive_name("SECRET.KEY"));
        assert!(is_sensitive_name("sessions.json"));
        assert!(is_sensitive_name("data.sqlite3"));
        assert!(is_sensitive_name("hercules_history.db-wal"));
        assert!(!is_sensitive_name("report.md"));
        // "*.sqlite*" matches anywhere in the basename.
        assert!(is_sensitive_name("db.sqlite.bak.txt"));
        assert!(!is_sensitive_name(""));
        assert!(!is_sensitive_name("/a/b/"));
        // Dotfiles are refused.
        assert!(is_sensitive_name("/a/.hidden"));
    }

    #[test]
    fn prd_document_validation() {
        let dir = tmp_dir("prd");
        let ok = format!("{}/doc.md", dir);
        std::fs::write(&ok, "# PRD").unwrap();
        assert!(check_prd_document(&ok, "prd_path").is_ok());

        let exe = format!("{}/tool.exe", dir);
        std::fs::write(&exe, "MZ").unwrap();
        let err = check_prd_document(&exe, "prd_path").unwrap_err();
        assert_eq!(err.class(), "ForbiddenFileError");
        assert!(err.message().contains(".docx, .markdown, .md, .pdf, .rst, .txt"));
        assert!(err.message().contains("'.exe'"));

        let secret = format!("{}/.env", dir);
        std::fs::write(&secret, "X=1").unwrap();
        let err = check_prd_document(&secret, "prd_path").unwrap_err();
        assert!(err.message().contains("is not an allowed PRD document"));

        let err = check_prd_document("bad\x00name.md", "prd_path").unwrap_err();
        assert!(err.message().contains("invalid character"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_within_confines_and_rejects_traversal() {
        let dir = tmp_dir("rw");
        let root = format!("{}/project", dir);
        std::fs::create_dir_all(&root).unwrap();
        let inside = format!("{}/data/report.md", root);
        std::fs::create_dir_all(format!("{}/data", root)).unwrap();
        std::fs::write(&inside, "x").unwrap();

        let roots = vec![root.clone()];
        let resolved = resolve_within(&inside, &roots, "path").unwrap();
        assert_eq!(resolved, realpath_best_effort(&inside));

        let outside = format!("{}/elsewhere.md", dir);
        std::fs::write(&outside, "x").unwrap();
        let err = resolve_within(&outside, &roots, "path").unwrap_err();
        assert_eq!(err.class(), "PathOutsideRootsError");

        // Traversal escapes the root even though the path text stays inside.
        let traversal = format!("{}/data/../../elsewhere.md", root);
        let err = resolve_within(&traversal, &roots, "path").unwrap_err();
        assert_eq!(err.class(), "PathOutsideRootsError");

        // Empty path and NUL byte errors.
        assert_eq!(resolve_within("", &roots, "path").unwrap_err().message(), "path is empty");
        assert!(resolve_within("a\x00b", &roots, "path").is_err());

        // The filesystem root is never an allowed root.
        let err = resolve_within(&outside, &["/".to_string()], "path").unwrap_err();
        assert_eq!(err.class(), "PathOutsideRootsError");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_in_roots_resolves_relative_and_refuses_sensitive() {
        let dir = tmp_dir("rir");
        let root = format!("{}/test_data", dir);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(format!("{}/spec.yaml", root), "a: 1").unwrap();

        let resolved = resolve_in_roots("spec.yaml", Some(&[root.clone()])).unwrap();
        assert_eq!(resolved, realpath_best_effort(&format!("{}/spec.yaml", root)));

        // A missing-but-confined candidate still resolves (no existence error).
        let resolved = resolve_in_roots("missing.yaml", Some(&[root.clone()])).unwrap();
        assert_eq!(resolved, realpath_best_effort(&format!("{}/missing.yaml", root)));

        // Sensitive name refused by requested name.
        let err = resolve_in_roots(".env", Some(&[root.clone()])).unwrap_err();
        assert_eq!(err.class(), "PathConfinementError");
        assert!(err.message().contains("looks like a secret or state file"));

        // Missing relative paths within an allowed root resolve cleanly without error.
        let resolved_missing = resolve_in_roots("nope_elsewhere.bin", Some(&[root.clone()])).unwrap();
        assert_eq!(
            resolved_missing,
            realpath_best_effort(&format!("{}/nope_elsewhere.bin", root))
        );

        // An existing absolute path outside the roots -> confinement error.
        let outside = format!("{}/outside.bin", dir);
        std::fs::write(&outside, "x").unwrap();
        let err = resolve_in_roots(&outside, Some(&[root.clone()])).unwrap_err();
        assert_eq!(err.class(), "PathConfinementError");
        assert!(err.message().contains("outside the allowed roots"));

        // Empty path.
        let err = resolve_in_roots("", Some(&[root.clone()])).unwrap_err();
        assert_eq!(err.message(), "Path is empty or invalid.");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn realpath_resolves_dangling_tail_symlinks_like_cpython() {
        let dir = tmp_dir("rp");
        let root = format!("{}/ws", dir);
        std::fs::create_dir_all(&root).unwrap();
        // Dangling in-root link resolves to its lexical target (CPython
        // resolves symlink tails; canonicalize would refuse).
        std::os::unix::fs::symlink(format!("{}/missing.json", root), format!("{}/dang.json", root))
            .unwrap();
        assert_eq!(
            realpath_best_effort(&format!("{}/dang.json", root)),
            format!("{}/missing.json", root)
        );
        // Dangling link out of the root resolves to the outside target — the
        // confinement classifiers then see an escaping path, not ENOENT.
        std::os::unix::fs::symlink("../outside.json", format!("{}/out.json", root)).unwrap();
        assert_eq!(
            realpath_best_effort(&format!("{}/out.json", root)),
            format!("{}/outside.json", dir)
        );
        // A valid in-root link still canonicalizes to its target.
        std::fs::write(format!("{}/real.json", root), "x").unwrap();
        std::os::unix::fs::symlink(format!("{}/real.json", root), format!("{}/link.json", root))
            .unwrap();
        assert_eq!(
            realpath_best_effort(&format!("{}/link.json", root)),
            format!("{}/real.json", root)
        );
        // Self-loop stays on the link path (CPython non-strict loop rule).
        std::os::unix::fs::symlink("loop.json", format!("{}/loop.json", root)).unwrap();
        assert_eq!(
            realpath_best_effort(&format!("{}/loop.json", root)),
            format!("{}/loop.json", root)
        );
        // `..` after a symlink pops the resolved path's last component rather than collapsing lexically.
        std::os::unix::fs::symlink("deep/dir", format!("{}/sym", root)).unwrap();
        std::fs::create_dir_all(format!("{}/deep/dir", root)).unwrap();
        assert_eq!(
            realpath_best_effort(&format!("{}/sym/../x.json", root)),
            format!("{}/deep/x.json", root)
        );
        assert_eq!(
            realpath_best_effort(&format!("{}/no_such_dir/x.json", root)),
            format!("{}/no_such_dir/x.json", root)
        );
        assert_eq!(realpath_best_effort("/../../x"), "/x");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn splitext_and_commonpath_semantics() {
        assert_eq!(splitext_posix("..a"), ("..a".to_string(), String::new()));
        assert_eq!(splitext_posix("a."), ("a".to_string(), ".".to_string()));
        assert_eq!(splitext_posix(".bashrc"), (".bashrc".to_string(), String::new()));
        assert_eq!(splitext_posix("/x/y.tar.gz"), ("/x/y.tar".to_string(), ".gz".to_string()));
        assert_eq!(splitext_posix("/x/.hidden"), ("/x/.hidden".to_string(), String::new()));
        assert_eq!(commonpath_two("/a/b/c", "/a/b"), Some("/a/b".to_string()));
        assert_eq!(commonpath_two("/ab", "/a"), Some("/".to_string()));
        assert_eq!(commonpath_two("/a", "/a"), Some("/a".to_string()));
    }

    #[test]
    fn fnmatchcase_covers_pattern_kinds() {
        assert!(fnmatchcase("agents_llm_config.json", "agents_llm_config*"));
        assert!(fnmatchcase("a.db", "*.db"));
        assert!(fnmatchcase("abc", "a[bd]c"));
        assert!(!fnmatchcase("abc", "a[!b]c"));
        // '-' (0x2D) is outside the ASCII a-z range.
        assert!(!fnmatchcase("a-c", "a[a-z]c"));
        assert!(fnmatchcase("abc", "a[a-z]c"));
        assert!(fnmatchcase("a]b", "a]b"));
        // Unterminated '[' is a literal (matches only the exact name).
        assert!(fnmatchcase("a[", "a["));
        assert!(!fnmatchcase("a[b", "a["));
    }
}
