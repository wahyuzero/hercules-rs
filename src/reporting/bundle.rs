#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/reporting/bundle.py` — failure bundle creation
//! for failed testcases.
//!
//! Collects the evidence referenced by a merged JUnit XML (video, screenshots,
//! network/console logs, planner thoughts, Playwright traces) into
//! self-contained per-testcase folders, each with a readable `bundle.md`
//! summary.
//!
//! Dependency substitutions (no crates added; everything hand-rolled to keep
//! the crate dependency set unchanged):
//! - `junitparser` (5.0.3 semantics):
//!   [`parse_junit_testcases`] reproduces `JUnitXml.fromfile` + suite/testcase
//!   iteration. `JUnitXml.fromroot` wraps a bare `<testsuite>` root into a
//!   synthetic `<testsuites>` (v5 always returns `JUnitXml`), nested
//!   `<testsuite>` elements contribute their testcases recursively
//!   (`TestSuite.__iter__` chains them), `TestCase.result` walks ALL
//!   descendants in document order (`_elem.iter()`), `Result.message` is the
//!   `message` *attribute* falling back to the element text, suite
//!   `<properties><property name= value=>` children are read via
//!   `TestCase.child(Properties)`, and `TestCase.time` is a `FloatAttr`
//!   (commas stripped, `float()` garbage → upstream-caught `ValueError` → 0).
//!   `xml.etree.ElementTree` itself is replaced by a private hand-rolled
//!   parser for the well-formed XML subset (elements, attributes, text,
//!   CDATA, comments/PIs skipped, the five predefined entities plus numeric
//!   character references); malformed input surfaces as class `ParseError`
//!   exactly like upstream `ElementTree.ParseError` propagation.
//! - `hashlib.sha1` — pure-Rust SHA-1 (FIPS 180-4) for the bundle-dir
//!   disambiguation digests.
//! - `zipfile` — pure-Rust ZIP reader (EOCD / zip64 / central directory,
//!   STORED + DEFLATE via a private RFC 1951 inflate, CRC-32 verification)
//!   for [`_extract_trace_dom`]-equivalent trace DOM extraction.
//! - `glob.glob` — private glob walker (`*`, `?`, `[seq]`, `**` with
//!   `recursive=True` semantics, dotfile rule), returning deterministic
//!   sorted paths.
//! - `shutil.copy2` → [`std::fs::copy`] (permissions preserved; mtime is not copied).
//! - `unicodedata.normalize("NFC")`: [`fold_dir_name`] lowercases names without
//!   NFC normalization (returned dir names still keep their sanitized original form).
//!
//! Async note: upstream `create_failure_bundles` / `create_run_bundles` are
//! `async` coroutines whose bodies are fully synchronous (the only `await`
//! is forwarding to the sibling coroutine). Ported as sync functions 1:1.
//!
//! Env flags: `bundle.py` reads none directly (feature gating happens in the
//! callers via `utils/env_flags.py`), so none are read here either.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::SystemTime;

use serde_json::{Map, Value};

use crate::intelligence::pycompat::{py_abspath, py_basename, py_normpath};
use crate::{log_error, log_info, log_warn};

// ---------------------------------------------------------------------------
// Upstream constants (verbatim)
// ---------------------------------------------------------------------------

/// Exact property names written by JUnitXMLGenerator.add_test_case (junit_helper.py).
pub const PROP_VIDEO: &str = "Proofs Video";
pub const PROP_SCREENSHOT: &str = "Proofs Screenshot";
pub const PROP_PROOFS_BASE: &str =
    "Proofs Base Folder, includes screenshots, recording, netwrok logs, api logs, sec logs, accessibility logs";
pub const PROP_NETWORK_LOGS: &str = "Network Logs";
pub const PROP_INTERNAL_LOGS: &str = "Agents Internal Logs";
pub const PROP_PLANNER_THOUGHTS: &str = "Planner Thoughts";

pub const PROP_VALUE_TRUNCATE_LEN: usize = 200;
pub const DOM_EXTRACT_LIMIT: usize = 5;
pub const UNCLASSIFIED_TEXT: &str = "Unclassified (auto-classification pending)";


/// Errors surfaced by this module. `class()` carries the upstream exception
/// class name (`"ParseError"`, `"FileNotFoundError"`, `"OSError"`,
/// `"JUnitXmlError"`, ...).
#[derive(Debug, Clone)]
pub struct BundleError {
    class: String,
    message: String,
}

impl BundleError {
    pub fn new(class: &str, message: impl Into<String>) -> Self {
        BundleError {
            class: class.to_string(),
            message: message.into(),
        }
    }

    /// The upstream exception class name.
    pub fn class(&self) -> &str {
        &self.class
    }

    /// The upstream exception message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for BundleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

impl std::error::Error for BundleError {}

/// Map an [`std::io::Error`] on `path` to the Python `OSError` subclass name
/// and the CPython str() shape `[Errno N] <text>: '<path>'`.
fn io_error_to_bundle(path: &str, err: &std::io::Error) -> BundleError {
    type IoTuple = (&'static str, usize, &'static str);
    let (class, errno, text): IoTuple = match err.kind() {
        std::io::ErrorKind::NotFound => ("FileNotFoundError", 2, "No such file or directory"),
        std::io::ErrorKind::PermissionDenied => ("PermissionError", 13, "Permission denied"),
        std::io::ErrorKind::IsADirectory => ("IsADirectoryError", 21, "Is a directory"),
        std::io::ErrorKind::NotADirectory => ("NotADirectoryError", 20, "Not a directory"),
        _ => {
            let code = err.raw_os_error().unwrap_or(5);
            let text: &'static str = match code {
                5 => "Input/output error",
                28 => "No space left on device",
                30 => "Read-only file system",
                36 => "File name too long",
                _ => "Error",
            };
            ("OSError", code as usize, text)
        }
    };
    BundleError::new(class, format!("[Errno {}] {}: '{}'", errno, text, path))
}

// ---------------------------------------------------------------------------
// Private fs helpers (os.path / os.stat semantics)
// ---------------------------------------------------------------------------

/// `os.path.dirname` (POSIX).
fn py_dirname(p: &str) -> String {
    match p.rfind('/') {
        Some(idx) if idx == 0 => "/".to_string(),
        Some(idx) => p[..idx].to_string(),
        None => String::new(),
    }
}

/// `os.path.basename` (POSIX).
fn py_base(p: &str) -> String {
    py_basename(p).to_string()
}

/// `os.path.exists` — uses stat (follows symlinks): broken links do not exist.
fn fs_exists(p: &str) -> bool {
    !p.is_empty() && Path::new(p).metadata().is_ok()
}

/// `os.path.isdir` — follows symlinks.
fn fs_isdir(p: &str) -> bool {
    if p.is_empty() {
        return false;
    }
    Path::new(p).metadata().map(|m| m.is_dir()).unwrap_or(false)
}

/// `os.path.isfile` — follows symlinks.
fn fs_isfile(p: &str) -> bool {
    if p.is_empty() {
        return false;
    }
    Path::new(p).metadata().map(|m| m.is_file()).unwrap_or(false)
}

/// `os.path.islink`.
fn fs_islink(p: &str) -> bool {
    if p.is_empty() {
        return false;
    }
    Path::new(p)
        .symlink_metadata()
        .map(|m| m.is_symlink())
        .unwrap_or(false)
}

/// `os.path.getmtime` — file modification time (None on OSError like Python).
fn fs_getmtime(p: &str) -> Option<SystemTime> {
    Path::new(p).metadata().ok().map(|m| m.modified().ok()).flatten()
}

/// `os.path.realpath` (non-strict): resolve symlinks in the longest existing
/// prefix, then append the remainder lexically.
fn fs_realpath(p: &str) -> String {
    let abs = if Path::new(p).is_absolute() {
        p.to_string()
    } else {
        py_abspath(p)
    };
    if let Ok(real) = std::fs::canonicalize(&abs) {
        return real.to_string_lossy().to_string();
    }
    // Walk up to the deepest existing ancestor, canonicalize it, rejoin.
    let mut parts: Vec<&str> = abs.split('/').filter(|s| !s.is_empty()).collect();
    let mut popped: Vec<String> = Vec::new();
    while !parts.is_empty() {
        let candidate = format!("/{}", parts.join("/"));
        if let Ok(real) = std::fs::canonicalize(&candidate) {
            let mut out = real.to_string_lossy().to_string();
            for seg in popped.iter().rev() {
                if !out.ends_with('/') {
                    out.push('/');
                }
                out.push_str(seg);
            }
            return if out.is_empty() { "/".to_string() } else { out };
        }
        popped.push(parts.pop().unwrap_or("").to_string());
    }
    py_normpath(&abs)
}

/// `os.path.join` (POSIX): an absolute second component replaces the first;
/// empty components are skipped.
fn py_join(a: &str, b: &str) -> String {
    if b.starts_with('/') {
        return b.to_string();
    }
    if a.is_empty() {
        return b.to_string();
    }
    if b.is_empty() {
        return if a.ends_with('/') {
            a.to_string()
        } else {
            format!("{}/", a)
        };
    }
    if a.ends_with('/') {
        format!("{}{}", a, b)
    } else {
        format!("{}/{}", a, b)
    }
}

/// True when the fully-resolved `path` remains inside `base`
/// (symlinks cannot escape) — upstream `_stays_within`.
fn stays_within(path: &str, base: &str) -> bool {
    let real_base = fs_realpath(base);
    let real_base = real_base.trim_end_matches('/').to_string();
    let real = fs_realpath(path);
    // startswith(real_base + os.sep)
    real.starts_with(&format!("{}/", if real_base.is_empty() { "/".to_string() } else { real_base }))
}

// ---------------------------------------------------------------------------
// Private glob walker (glob.glob subset, recursive=True support)
// ---------------------------------------------------------------------------

/// Match one path component against a glob pattern with `fnmatch.fnmatchcase`
/// semantics (`*`, `?`, `[seq]`, `[!seq]`, literal otherwise).
fn fnmatch_component(name: &str, pattern: &str) -> bool {
    let pc: Vec<char> = pattern.chars().collect();
    let nc: Vec<char> = name.chars().collect();
    fn inner(pc: &[char], nc: &[char]) -> bool {
        if pc.is_empty() {
            return nc.is_empty();
        }
        match pc[0] {
            '*' => {
                // Match any sequence of characters (incl. empty).
                for skip in 0..=nc.len() {
                    if inner(&pc[1..], &nc[skip..]) {
                        return true;
                    }
                }
                false
            }
            '?' => !nc.is_empty() && inner(&pc[1..], &nc[1..]),
            '[' => {
                if nc.is_empty() {
                    return false;
                }
                // Find the closing ']' (a ']' as first char is literal).
                let mut i = 1usize;
                let negate = if i < pc.len() && (pc[i] == '!' || pc[i] == '^') {
                    i += 1;
                    true
                } else {
                    false
                };
                let mut matched = false;
                let mut first = true;
                while i < pc.len() {
                    if pc[i] == ']' && !first {
                        // Build the class match.
                        return if negate { !matched } else { matched } && inner(&pc[i + 1..], &nc[1..]);
                    }
                    first = false;
                    if i + 2 < pc.len() && pc[i + 1] == '-' && pc[i + 2] != ']' {
                        if nc[0] >= pc[i] && nc[0] <= pc[i + 2] {
                            matched = true;
                        }
                        i += 3;
                    } else {
                        if nc[0] == pc[i] {
                            matched = true;
                        }
                        i += 1;
                    }
                }
                // Unterminated '[': treated as a literal '[' (fnmatch.translate
                // escapes it back to a literal).
                nc[0] == '[' && inner(&pc[1..], &nc[1..])
            }
            c => !nc.is_empty() && nc[0] == c && inner(&pc[1..], &nc[1..]),
        }
    }
    inner(&pc, &nc)
}

/// List one directory (path strings for entries), best effort.
fn list_dir(dir: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            out.push(entry.file_name().to_string_lossy().to_string());
        }
    }
    out
}

fn entry_exists(dir: &str, name: &str) -> bool {
    let full = py_join(dir, name);
    Path::new(&full).symlink_metadata().is_ok()
}

/// Expand one non-recursive wildcard component against `dir`.
fn glob_component(dir: &str, pattern: &str) -> Vec<(String, bool)> {
    // Returns (name, is_dir) pairs sorted by name. The dotfile rule: a
    // wildcard pattern not starting with '.' never matches a hidden entry.
    let mut names = list_dir(dir);
    names.sort();
    let mut out = Vec::new();
    for name in names {
        if !pattern.starts_with('.') && name.starts_with('.') {
            continue;
        }
        if fnmatch_component(&name, pattern) {
            let full = py_join(dir, &name);
            let is_dir = fs_isdir(&full);
            out.push((name, is_dir));
        }
    }
    out
}

/// `glob.glob(pattern, recursive=True)` subset: supports `*`, `?`, `[seq]`
/// and `**` components. Results are sorted by path (see module docs).
pub(crate) fn glob(pattern: &str) -> Vec<String> {
    let components: Vec<&str> = pattern.split('/').collect();
    let absolute = pattern.starts_with('/');
    // The literal prefix before the first wildcard component.
    let mut prefix_parts: Vec<String> = Vec::new();
    let mut idx = 0usize;
    if absolute {
        prefix_parts.push(String::new()); // empty first segment == leading '/'
        idx = 1; // skip the empty split segment that represents the leading '/'
    }
    while idx < components.len()
        && !components[idx].is_empty()
        && !components[idx].contains('*')
        && !components[idx].contains('?')
        && !components[idx].contains('[')
    {
        prefix_parts.push(components[idx].to_string());
        idx += 1;
    }
    let mut prefix = prefix_parts.join("/");
    if prefix.is_empty() {
        prefix = ".".to_string();
    }
    if idx >= components.len() {
        // Pure literal pattern: return it when it exists (lstat semantics).
        let p = pattern.trim_end_matches('/');
        let p = if p.is_empty() { "/" } else { p };
        if Path::new(p).symlink_metadata().is_ok() {
            return vec![p.to_string()];
        }
        return Vec::new();
    }

    // Breadth-first expansion over the remaining components.
    let mut current: Vec<String> = vec![prefix.clone()];
    let last = components.len() - 1;
    for (ci, comp) in components.iter().enumerate().skip(idx) {
        let mut next: Vec<String> = Vec::new();
        let is_last = ci == last;
        if *comp == "**" {
            // Match zero or more directories (hidden included, symlinked
            // dirs followed — like recursive glob); the final segment of the
            // pattern still needs to match below.
            for dir in &current {
                // Zero directories.
                if is_last {
                    if entry_exists(dir, "") || Path::new(dir).symlink_metadata().is_ok() {
                        next.push(dir.clone());
                    }
                } else {
                    next.push(dir.clone());
                }
                // One-or-more directories (depth-first, sorted per level).
                let mut queue: Vec<String> = {
                    let mut names = list_dir(dir);
                    names.sort();
                    names
                        .into_iter()
                        .filter(|n| fs_isdir(&py_join(dir, n)))
                        .map(|n| py_join(dir, &n))
                        .collect()
                };
                queue.sort();
                while let Some(sub) = queue.pop() {
                    if is_last {
                        if Path::new(&sub).symlink_metadata().is_ok() {
                            next.push(sub.clone());
                        }
                    } else {
                        next.push(sub.clone());
                    }
                    let mut subnames = list_dir(&sub);
                    subnames.sort();
                    let mut subs: Vec<String> = subnames
                        .into_iter()
                        .filter(|n| fs_isdir(&py_join(&sub, n)))
                        .map(|n| py_join(&sub, &n))
                        .collect();
                    subs.reverse(); // pop() order keeps sorted DFS
                    queue.extend(subs);
                }
            }
        } else {
            let wildcard = comp.contains('*') || comp.contains('?') || comp.contains('[');
            for dir in &current {
                if wildcard {
                    for (name, is_dir) in glob_component(dir, comp) {
                        if is_last && !is_dir {
                            // Python glob yields files for the final wildcard
                            // component (any non-directory entry).
                            if !fs_isdir(&py_join(dir, &name)) {
                                next.push(py_join(dir, &name));
                            }
                        } else {
                            next.push(py_join(dir, &name));
                        }
                    }
                } else if entry_exists(dir, comp) {
                    next.push(py_join(dir, comp));
                }
            }
        }
        current = next;
    }
    // Final wildcard components may leave dirs in the list when the pattern
    // ends on a wildcard that matched a dir: Python glob returns them too.
    let mut out: Vec<String> = current;
    out.sort();
    out.dedup();
    out
}

// ---------------------------------------------------------------------------
// SHA-1 (hashlib.sha1 used by resolve_bundle_dir_names)
// ---------------------------------------------------------------------------

pub(crate) mod sha1 {
    /// SHA-1 digest of `data` (FIPS 180-4), lowercase hex.
    /// (pub(crate): shared with `utils/junit_helper.rs::_results_file_path`.)
    pub fn hex_digest(data: &[u8]) -> String {
        let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
        let mut msg = data.to_vec();
        let bit_len = (data.len() as u64).wrapping_mul(8);
        msg.push(0x80);
        while msg.len() % 64 != 56 {
            msg.push(0);
        }
        msg.extend_from_slice(&bit_len.to_be_bytes());

        for chunk in msg.chunks(64) {
            let mut w = [0u32; 80];
            for (i, word) in chunk.chunks(4).enumerate() {
                w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
            }
            for i in 16..80 {
                w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
            }
            let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
            for (i, &wi) in w.iter().enumerate() {
                let (f, k) = match i {
                    0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                    20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                    40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                    _ => (b ^ c ^ d, 0xCA62C1D6),
                };
                let tmp = a
                    .rotate_left(5)
                    .wrapping_add(f)
                    .wrapping_add(e)
                    .wrapping_add(k)
                    .wrapping_add(wi);
                e = d;
                d = c;
                c = b.rotate_left(30);
                b = a;
                a = tmp;
            }
            h[0] = h[0].wrapping_add(a);
            h[1] = h[1].wrapping_add(b);
            h[2] = h[2].wrapping_add(c);
            h[3] = h[3].wrapping_add(d);
            h[4] = h[4].wrapping_add(e);
        }
        let mut out = String::with_capacity(40);
        for word in h {
            out.push_str(&format!("{:08x}", word));
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Minimal XML parser (xml.etree.ElementTree subset, for junitparser)
// ---------------------------------------------------------------------------

pub(crate) mod xml {
    use super::BundleError;

    /// ElementTree-like element: tag, ordered attributes, `.text`
    /// (text before the first non-text node), children.
    #[derive(Debug, Clone)]
    pub struct XmlElem {
        pub tag: String,
        pub attrs: Vec<(String, String)>,
        pub text: String,
        pub children: Vec<XmlElem>,
    }

    impl XmlElem {
        /// `elem.find(tag)` — first DIRECT child with `tag`.
        pub fn find(&self, tag: &str) -> Option<&XmlElem> {
            self.children.iter().find(|c| c.tag == tag)
        }

        /// `elem.findall(tag)` — all DIRECT children with `tag`.
        pub fn findall(&self, tag: &str) -> Vec<&XmlElem> {
            self.children.iter().filter(|c| c.tag == tag).collect()
        }

        /// `elem.iter()` — recursive pre-order (self first), like ElementTree.
        pub fn iter(&self) -> Vec<&XmlElem> {
            let mut out = vec![self];
            for child in &self.children {
                out.extend(child.iter());
            }
            out
        }

        pub fn attr(&self, name: &str) -> Option<&str> {
            self.attrs
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        }
    }

    fn parse_error(message: impl Into<String>) -> BundleError {
        BundleError::new("ParseError", message)
    }

    fn is_name_start(c: char) -> bool {
        c.is_ascii_alphabetic() || c == '_' || c == ':' || (c as u32) > 0x7f
    }

    fn is_name_char(c: char) -> bool {
        is_name_start(c) || c.is_ascii_digit() || c == '-' || c == '.'
    }

    /// Decode XML entity references (the five predefined + numeric).
    fn decode_entities(raw: &str, in_attr: bool) -> Result<String, BundleError> {
        if !raw.contains('&') {
            return Ok(raw.to_string());
        }
        let mut out = String::with_capacity(raw.len());
        let chars: Vec<char> = raw.chars().collect();
        let mut i = 0usize;
        while i < chars.len() {
            if chars[i] != '&' {
                out.push(chars[i]);
                i += 1;
                continue;
            }
            // Find the terminating ';'.
            let mut j = i + 1;
            while j < chars.len() && chars[j] != ';' && j - i <= 12 {
                j += 1;
            }
            if j >= chars.len() || chars[j] != ';' {
                return Err(parse_error(
                    "error parsing entity reference: invalid token",
                ));
            }
            let entity: String = chars[i + 1..j].iter().collect();
            match entity.as_str() {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" => out.push('\''),
                _ => {
                    if let Some(num) = entity.strip_prefix("#x") {
                        let cp = u32::from_str_radix(num, 16)
                            .map_err(|_| parse_error("error parsing character reference: invalid token"))?;
                        push_char_ref(&mut out, cp)?;
                    } else if let Some(num) = entity.strip_prefix('#') {
                        let cp = num
                            .parse::<u32>()
                            .map_err(|_| parse_error("error parsing character reference: invalid token"))?;
                        push_char_ref(&mut out, cp)?;
                    } else {
                        // ElementTree has no DTD: undefined named entities raise.
                        return Err(parse_error(&format!(
                            "undefined entity: line 1, column {}",
                            i + 1
                        )));
                    }
                }
            }
            i = j + 1;
        }
        let _ = in_attr;
        Ok(out)
    }

    fn push_char_ref(out: &mut String, cp: u32) -> Result<(), BundleError> {
        // XML 1.0 legal character ranges (else "reference to invalid character").
        let legal = matches!(cp,
            0x9 | 0xA | 0xD
            | 0x20..=0xD7FF
            | 0xE000..=0xFFFD
            | 0x10000..=0x10FFFF);
        if !legal {
            return Err(parse_error(
                "reference to invalid character number",
            ));
        }
        match char::from_u32(cp) {
            Some(c) => {
                out.push(c);
                Ok(())
            }
            None => Err(parse_error("reference to invalid character number")),
        }
    }

    /// Parse a complete XML document into its root element.
    pub fn parse(source: &str) -> Result<XmlElem, BundleError> {
        let mut parser = Parser {
            chars: source.chars().collect(),
            pos: 0,
            line: 1,
            col: 1,
        };
        parser.skip_prolog()?;
        let root = parser.parse_element()?;
        parser.skip_misc()?;
        if parser.pos < parser.chars.len() {
            return Err(parse_error(&format!(
                "junk after document element: line {}, column {}",
                parser.line, parser.col
            )));
        }
        Ok(root)
    }

    struct Parser {
        chars: Vec<char>,
        pos: usize,
        line: usize,
        col: usize,
    }

    impl Parser {
        fn peek(&self) -> Option<char> {
            self.chars.get(self.pos).copied()
        }

        fn bump(&mut self) -> Option<char> {
            let c = self.chars.get(self.pos).copied();
            if let Some(c) = c {
                self.pos += 1;
                if c == '\n' {
                    self.line += 1;
                    self.col = 1;
                } else {
                    self.col += 1;
                }
            }
            c
        }

        fn eat_str(&mut self, s: &str) -> bool {
            let sc: Vec<char> = s.chars().collect();
            if self.chars.len() >= self.pos + sc.len()
                && self.chars[self.pos..self.pos + sc.len()] == sc[..]
            {
                for _ in 0..sc.len() {
                    self.bump();
                }
                true
            } else {
                false
            }
        }

        fn skip_ws(&mut self) {
            while matches!(self.peek(), Some(c) if c.is_whitespace()) {
                self.bump();
            }
        }

        /// XML prolog: optional declaration, comments, PIs, whitespace.
        fn skip_prolog(&mut self) -> Result<(), BundleError> {
            self.skip_misc()?;
            if self.peek() == Some('<') && self.eat_str("<?xml") {
                while self.peek().is_some() && !self.eat_str("?>") {
                    self.bump();
                }
                if self.pos >= self.chars.len() {
                    return Err(parse_error("unclosed XML declaration"));
                }
                self.skip_misc()?;
            }
            Ok(())
        }

        /// Whitespace, comments and processing instructions between nodes.
        fn skip_misc(&mut self) -> Result<(), BundleError> {
            loop {
                self.skip_ws();
                if self.peek() == Some('<') {
                    if self.eat_str("<!--") {
                        while self.pos < self.chars.len() && !self.eat_str("-->") {
                            self.bump();
                        }
                        if self.pos >= self.chars.len() {
                            return Err(parse_error("unclosed comment"));
                        }
                        continue;
                    }
                    if self.eat_str("<?") {
                        while self.pos < self.chars.len() && !self.eat_str("?>") {
                            self.bump();
                        }
                        if self.pos >= self.chars.len() {
                            return Err(parse_error("unclosed processing instruction"));
                        }
                        continue;
                    }
                    if self.eat_str("<!DOCTYPE") {
                        // Skip the declaration incl. a balanced internal subset.
                        let mut depth = 0i32;
                        while let Some(c) = self.bump() {
                            match c {
                                '[' => depth += 1,
                                ']' => depth -= 1,
                                '>' if depth <= 0 => break,
                                _ => {}
                            }
                        }
                        continue;
                    }
                }
                return Ok(());
            }
        }

        fn parse_name(&mut self) -> Result<String, BundleError> {
            let mut name = String::new();
            while let Some(c) = self.peek() {
                if name.is_empty() {
                    if is_name_start(c) {
                        name.push(c);
                        self.bump();
                    } else {
                        break;
                    }
                } else if is_name_char(c) {
                    name.push(c);
                    self.bump();
                } else {
                    break;
                }
            }
            if name.is_empty() {
                return Err(parse_error(&format!(
                    "syntax error: line {}, column {}",
                    self.line, self.col
                )));
            }
            Ok(name)
        }

        fn parse_attr_value(&mut self) -> Result<String, BundleError> {
            let quote = match self.peek() {
                Some(q @ ('"' | '\'')) => q,
                _ => {
                    return Err(parse_error(&format!(
                        "syntax error: line {}, column {}",
                        self.line, self.col
                    )))
                }
            };
            self.bump();
            let mut raw = String::new();
            loop {
                match self.bump() {
                    None => {
                        return Err(parse_error(&format!(
                            "no element found: line {}, column {}",
                            self.line, self.col
                        )))
                    }
                    Some(c) if c == quote => break,
                    Some('<') => {
                        return Err(parse_error(&format!(
                            "syntax error: line {}, column {}",
                            self.line, self.col
                        )))
                    }
                    Some('\r') => {
                        // Line-end normalization: \r\n and \r become \n.
                        if self.peek() == Some('\n') {
                            self.bump();
                        }
                        raw.push('\n');
                    }
                    Some(c) => raw.push(c),
                }
            }
            decode_entities(&raw, true)
        }

        fn parse_element(&mut self) -> Result<XmlElem, BundleError> {
            if !self.eat_str("<") {
                return Err(parse_error(&format!(
                    "syntax error: line {}, column {}",
                    self.line, self.col
                )));
            }
            let tag = self.parse_name()?;
            let mut elem = XmlElem {
                tag,
                attrs: Vec::new(),
                text: String::new(),
                children: Vec::new(),
            };
            // Attributes.
            loop {
                self.skip_ws();
                match self.peek() {
                    Some('>') => {
                        self.bump();
                        break;
                    }
                    Some('/') => {
                        self.bump();
                        if self.peek() != Some('>') {
                            return Err(parse_error(&format!(
                                "syntax error: line {}, column {}",
                                self.line, self.col
                            )));
                        }
                        self.bump();
                        return Ok(elem); // self-closing
                    }
                    Some(_) => {
                        let name = self.parse_name()?;
                        self.skip_ws();
                        if self.peek() != Some('=') {
                            return Err(parse_error(&format!(
                                "syntax error: line {}, column {}",
                                self.line, self.col
                            )));
                        }
                        self.bump();
                        self.skip_ws();
                        let value = self.parse_attr_value()?;
                        if elem.attrs.iter().any(|(k, _)| *k == name) {
                            return Err(parse_error(&format!(
                                "syntax error: line {}, column {}",
                                self.line, self.col
                            )));
                        }
                        elem.attrs.push((name, value));
                    }
                    None => {
                        return Err(parse_error(&format!(
                            "no element found: line {}, column {}",
                            self.line, self.col
                        )))
                    }
                }
            }

            // Content.
            let mut pending = String::new();
            let mut flushed = false;
            loop {
                match self.peek() {
                    None => {
                        return Err(parse_error(&format!(
                            "no element found: line {}, column {}",
                            self.line, self.col
                        )))
                    }
                    Some('<') => {
                        if self.eat_str("</") {
                            let close = self.parse_name()?;
                            self.skip_ws();
                            if close != elem.tag || self.peek() != Some('>') {
                                return Err(parse_error(&format!(
                                    "mismatched tag: line {}, column {}",
                                    self.line, self.col
                                )));
                            }
                            self.bump();
                            if !flushed {
                                elem.text = pending;
                            }
                            return Ok(elem);
                        }
                        if self.eat_str("<!--") {
                            if !flushed {
                                elem.text = std::mem::take(&mut pending);
                                flushed = true;
                            } else {
                                pending.clear();
                            }
                            while self.pos < self.chars.len() && !self.eat_str("-->") {
                                self.bump();
                            }
                            if self.pos >= self.chars.len() {
                                return Err(parse_error("unclosed comment"));
                            }
                            continue;
                        }
                        if self.eat_str("<![CDATA[") {
                            let mut cdata = String::new();
                            while self.pos < self.chars.len() && !self.eat_str("]]>") {
                                if let Some(c) = self.bump() {
                                    cdata.push(c);
                                }
                            }
                            if self.pos >= self.chars.len() {
                                return Err(parse_error("unclosed CDATA section"));
                            }
                            if !flushed {
                                pending.push_str(&cdata);
                            }
                            continue;
                        }
                        if self.eat_str("<?") {
                            if !flushed {
                                elem.text = std::mem::take(&mut pending);
                                flushed = true;
                            } else {
                                pending.clear();
                            }
                            while self.pos < self.chars.len() && !self.eat_str("?>") {
                                self.bump();
                            }
                            continue;
                        }
                        // Child element: flush pending text as .text boundary.
                        if !flushed {
                            elem.text = std::mem::take(&mut pending);
                            flushed = true;
                        } else {
                            pending.clear();
                        }
                        let child = self.parse_element()?;
                        elem.children.push(child);
                    }
                    Some('&') => {
                        // Entity: decode up to the ';' directly from source.
                        let start = self.pos;
                        let mut j = self.pos + 1;
                        while j < self.chars.len() && self.chars[j] != ';' && j - start <= 12 {
                            j += 1;
                        }
                        if j >= self.chars.len() || self.chars[j] != ';' {
                            return Err(parse_error(&format!(
                                "not well-formed (invalid token): line {}, column {}",
                                self.line, self.col
                            )));
                        }
                        let entity: String = self.chars[start + 1..j].iter().collect();
                        let decoded = decode_entities(&format!("&{};", entity), false)?;
                        pending.push_str(&decoded);
                        for _ in start..=j {
                            self.bump();
                        }
                    }
                    Some('\r') => {
                        self.bump();
                        if self.peek() == Some('\n') {
                            self.bump();
                        }
                        pending.push('\n');
                    }
                    Some(c) => {
                        self.bump();
                        pending.push(c);
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// junitparser 5.0.3 model (JUnitXml / TestSuite / TestCase semantics)
// ---------------------------------------------------------------------------

/// One `<failure>` / `<error>` / `<skipped>` descendant of a testcase.
#[derive(Debug, Clone)]
pub(crate) struct JUnitResult {
    pub tag: String,
    /// `message` attribute (may be None).
    pub message: Option<String>,
    /// Element `.text` (text before the first child).
    pub text: Option<String>,
}

/// One `<testcase>` element.
#[derive(Debug, Clone)]
pub(crate) struct JUnitTestCase {
    pub name: Option<String>,
    pub classname: Option<String>,
    /// Raw `time` attribute after FloatAttr comma-stripping (None when
    /// missing/empty; `float()` garbage propagates as an error upstream and is
    /// caught by bundle.py — carried as `Err` here).
    pub time_raw: Option<String>,
    /// All failure/error/skipped descendants in document order.
    pub results: Vec<JUnitResult>,
    /// `.text` of each DIRECT `<system-out>` child.
    pub system_outs: Vec<String>,
    /// Direct `<property name= value=>` children of the direct
    /// `<properties>` child, in document order.
    pub properties: Vec<(String, String)>,
    /// Original element (attrs + children) for the merge writer's
    /// re-serialization.
    pub raw: xml::XmlElem,
}

/// One `<testsuite>` element (nested suites contribute recursively).
#[derive(Debug, Clone)]
pub(crate) struct JUnitSuite {
    pub name: Option<String>,
    /// Original attribute order (name, value) — needed by the merge writer.
    pub attrs: Vec<(String, String)>,
    /// Direct `<property name= value=>` children of the direct
    /// `<properties>` child, in document order.
    pub properties: Vec<(String, String)>,
    pub testcases: Vec<JUnitTestCase>,
}

/// Parse a junit XML file into its `<testsuite>` list — root `<testsuite>`
/// yields the root itself (junitparser v5 `fromroot` wraps it), root
/// `<testsuites>` yields the direct `<testsuite>` children, any other root is
/// `JUnitXmlError("Invalid format.")`. Nested suites contribute their
/// testcases to their parent suite (TestSuite.__iter__).
pub(crate) fn parse_junit_root(path: &str) -> Result<Vec<JUnitSuite>, BundleError> {
    let bytes = std::fs::read(path).map_err(|e| io_error_to_bundle(path, &e))?;
    let source = String::from_utf8(bytes).map_err(|_| {
        BundleError::new("ParseError", format!("not well-formed (invalid token): '{}'", path))
    })?;
    let root = xml::parse(&source)?;
    match root.tag.as_str() {
        "testsuite" => Ok(vec![parse_suite(&root)]),
        "testsuites" => Ok(root
            .children
            .iter()
            .filter(|c| c.tag == "testsuite")
            .map(parse_suite)
            .collect()),
        _ => Err(BundleError::new("JUnitXmlError", "Invalid format.")),
    }
}

/// `TestSuite.__iter__`: direct `<testcase>` children, then nested
/// `<testsuite>` children recursively.
fn parse_suite(elem: &xml::XmlElem) -> JUnitSuite {
    let mut testcases = Vec::new();
    for child in &elem.children {
        if child.tag == "testcase" {
            testcases.push(parse_testcase(child));
        } else if child.tag == "testsuite" {
            let nested = parse_suite(child);
            testcases.extend(nested.testcases);
        }
    }
    // Suite properties: first direct <properties> child's direct <property>
    // children (TestSuite.properties()).
    JUnitSuite {
        name: elem.attr("name").map(|s| s.to_string()),
        attrs: elem.attrs.clone(),
        properties: parse_properties(elem),
        testcases,
    }
}

/// `test_case.child(Properties)` + `for prop in props_elem` semantics: the
/// FIRST direct `<properties>` child and its direct `<property>` children
/// (named ones only, `prop.value or ""`).
fn parse_properties(elem: &xml::XmlElem) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(props_elem) = elem.find("properties") {
        for prop in &props_elem.children {
            if prop.tag == "property" {
                if let Some(name) = prop.attr("name") {
                    out.push((name.to_string(), prop.attr("value").unwrap_or("").to_string()));
                }
            }
        }
    }
    out
}

fn parse_testcase(elem: &xml::XmlElem) -> JUnitTestCase {
    // TestCase.result: ALL descendants with tag failure/error/skipped
    // (document order via _elem.iter()), not only direct children.
    let mut results = Vec::new();
    for node in elem.iter() {
        if matches!(node.tag.as_str(), "failure" | "error" | "skipped") {
            results.push(JUnitResult {
                tag: node.tag.clone(),
                message: node.attr("message").map(|s| s.to_string()),
                text: if node.text.is_empty() {
                    None
                } else {
                    Some(node.text.clone())
                },
            });
        }
    }
    // _read_system_out: DIRECT <system-out> children texts (findall).
    let system_outs = elem
        .findall("system-out")
        .iter()
        .map(|e| e.text.clone())
        .collect();

    // TestCase.time: FloatAttr — commas stripped; missing/empty → None;
    // `float()` ValueError propagates (bundle.py catches it → 0.0).
    let time_raw = elem.attr("time").and_then(|raw| {
        let stripped = raw.replace(',', "");
        if stripped.is_empty() {
            None
        } else {
            Some(stripped)
        }
    });

    JUnitTestCase {
        name: elem.attr("name").map(|s| s.to_string()),
        classname: elem.attr("classname").map(|s| s.to_string()),
        time_raw,
        results,
        system_outs,
        properties: parse_properties(elem),
        raw: elem.clone(),
    }
}

/// Python `float(str)` subset (decimal/exponent/inf/infinity/nan, sign,
/// surrounding whitespace, digit underscores).
pub(crate) fn py_float_parse(s: &str) -> Option<f64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    let (neg, rest) = match t.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let lowered = rest.to_ascii_lowercase();
    if lowered == "inf" || lowered == "infinity" {
        return Some(if neg { f64::NEG_INFINITY } else { f64::INFINITY });
    }
    if lowered == "nan" {
        return Some(f64::NAN);
    }
    // [digits][.digits][e[+-]digits] | [.digits][e...]; underscores allowed
    // between digits.
    let mut mantissa = String::new();
    let mut idx = 0usize;
    let bytes: Vec<char> = lowered.chars().collect();
    let mut digits_before = 0usize;
    while idx < bytes.len() && (bytes[idx].is_ascii_digit() || bytes[idx] == '_') {
        if bytes[idx] != '_' {
            mantissa.push(bytes[idx]);
            digits_before += 1;
        } else if digits_before == 0 {
            return None;
        }
        idx += 1;
    }
    if idx < bytes.len() && bytes[idx] == '.' {
        mantissa.push('.');
        idx += 1;
        let mut digits_after = 0usize;
        while idx < bytes.len() && (bytes[idx].is_ascii_digit() || bytes[idx] == '_') {
            if bytes[idx] != '_' {
                mantissa.push(bytes[idx]);
                digits_after += 1;
            } else if digits_after == 0 && digits_before == 0 {
                return None;
            }
            idx += 1;
        }
        if digits_before == 0 && digits_after == 0 {
            return None;
        }
    } else if digits_before == 0 {
        return None;
    }
    if idx < bytes.len() && (bytes[idx] == 'e') {
        mantissa.push('e');
        idx += 1;
        if idx < bytes.len() && (bytes[idx] == '+' || bytes[idx] == '-') {
            mantissa.push(bytes[idx]);
            idx += 1;
        }
        let mut exp_digits = 0usize;
        while idx < bytes.len() && (bytes[idx].is_ascii_digit() || bytes[idx] == '_') {
            if bytes[idx] != '_' {
                mantissa.push(bytes[idx]);
                exp_digits += 1;
            }
            idx += 1;
        }
        if exp_digits == 0 {
            return None;
        }
    }
    if idx != bytes.len() {
        return None;
    }
    let value: f64 = mantissa.parse().ok()?;
    Some(if neg { -value } else { value })
}

// ---------------------------------------------------------------------------
// Name sanitization + bundle dir name resolution
// ---------------------------------------------------------------------------

/// Sanitize a testcase name into a filesystem-safe directory name.
///
/// Uses the same character replacements as stake_id derivation in __main__.py.
pub fn sanitize_name(name: &str) -> String {
    name.replace(' ', "_")
        .replace(':', "_")
        .replace('/', "_")
        .replace('\\', "_")
        .replace('.', "_")
}

/// Fold a candidate bundle dir name for uniqueness claims.
///
/// macOS and Windows filesystems match paths case-insensitively and treat NFC
/// and NFD spellings of the same text as one entry, so two names that differ
/// only by case or Unicode normalization would be distinct here yet silently
/// overwrite each other on disk. Claims are compared on this folded key while
/// the returned dir names keep their original sanitized form.
///
/// NFC composition of non-ASCII decomposed (NFD) spellings is approximated as
/// identity here (ASCII names are byte-exact); the folded value is only used
/// as a collision *key*, never returned as a directory name.
fn fold_dir_name(name: &str) -> String {
    name.to_lowercase()
}

/// Build the per-run mapping of testcase names to unique bundle directory names.
///
/// `sanitize_name` alone is not injective ("a/b" and "a_b" collapse to the
/// same directory), so names whose sanitized form is already unique within the
/// run keep their legacy name, while a name colliding with a DIFFERENT
/// testcase gets a short SHA-1 of its raw name appended (extended further on
/// the rare chance the hashed name is taken too). Uniqueness is judged on the
/// filesystem-folded key (case- and normalization-insensitive) so macOS/Windows
/// path merging cannot make one bundle overwrite another; the returned dir
/// names themselves are never renamed beyond the hash suffix.
pub fn resolve_bundle_dir_names(testcase_names: &[String]) -> Map<String, Value> {
    let mut mapping = Map::new();
    // folded bundle dir name -> testcase name that owns it
    let mut claimed: HashMap<String, String> = HashMap::new();
    for raw_name in testcase_names {
        let safe = sanitize_name(raw_name);
        let folded = fold_dir_name(&safe);
        let owner = claimed.get(&folded).cloned();
        match owner {
            None => {
                mapping.insert(raw_name.clone(), Value::from(safe.clone()));
                claimed.insert(folded, raw_name.clone());
            }
            Some(owner) if owner == *raw_name => {
                // The same testcase name appears twice: one shared bundle dir.
                mapping.insert(raw_name.clone(), Value::from(safe));
            }
            Some(_) => {
                let digest = sha1::hex_digest(raw_name.as_bytes());
                let mut length = 8usize;
                let mut dir_name = format!("{}_{}", safe, &digest[..length.min(digest.len())]);
                while claimed
                    .get(&fold_dir_name(&dir_name))
                    .map(|o| o != raw_name)
                    .unwrap_or(false)
                {
                    length += 1;
                    dir_name = format!("{}_{}", safe, &digest[..length.min(digest.len())]);
                }
                mapping.insert(raw_name.clone(), Value::from(dir_name.clone()));
                claimed.insert(fold_dir_name(&dir_name), raw_name.clone());
            }
        }
    }
    mapping
}

// ---------------------------------------------------------------------------
// Evidence resolution
// ---------------------------------------------------------------------------

/// Return the first candidate path that exists, or None
/// (upstream `_first_existing`).
fn first_existing(candidates: &[&str]) -> Option<String> {
    for candidate in candidates {
        if !candidate.is_empty() && fs_exists(candidate) {
            return Some(candidate.to_string());
        }
    }
    None
}

/// Resolve a property value to an existing file (upstream `_resolve_file`).
///
/// The value may point at the file itself or at a directory containing it;
/// when it is a directory, the given child names (in order) are tried.
fn resolve_file(value: &str, dir_children: &[&str]) -> Option<String> {
    let path = if value.is_empty() {
        None
    } else {
        first_existing(&[value])
    };
    let path = path?;
    if fs_isdir(&path) {
        let children: Vec<String> = dir_children
            .iter()
            .map(|child| py_join(&path, child))
            .collect();
        let refs: Vec<&str> = children.iter().map(|s| s.as_str()).collect();
        return first_existing(&refs);
    }
    Some(path)
}

/// Find a file by name directly under `base`, or anywhere beneath it (best
/// effort) — upstream `_find_in_tree`. Symlinks are skipped so evidence stored
/// outside the tree cannot leak into a bundle. `cache` memoizes results per
/// (base, filename) across the many per-testcase calls of one bundle run, so a
/// shared proofs tree is walked once.
fn find_in_tree(
    base: &str,
    filename: &str,
    cache: Option<&mut HashMap<(String, String), Option<String>>>,
) -> Option<String> {
    if base.is_empty() || !fs_isdir(base) {
        return None;
    }
    let cache_key = (py_abspath(base), filename.to_string());
    if let Some(cache) = &cache {
        if let Some(hit) = cache.get(&cache_key) {
            return hit.clone();
        }
    }
    let direct = py_join(base, filename);
    let result = if fs_isfile(&direct) && !fs_islink(&direct) {
        Some(direct)
    } else {
        // sorted(glob(base/**/filename)) filtered to non-link files inside base.
        glob(&format!("{}/**/{}", base.trim_end_matches('/'), filename))
            .into_iter()
            .find(|path| fs_isfile(path) && !fs_islink(path) && stays_within(path, base))
    };
    if let Some(cache) = cache {
        cache.insert(cache_key, result.clone());
    }
    result
}

// ---------------------------------------------------------------------------
// Evidence copying (never raises)
// ---------------------------------------------------------------------------

/// Copy a file into the bundle, never raising (upstream `_copy_into_bundle`).
fn copy_into_bundle(src: &str, bundle_dir: &str, rel_dest: &str, artifacts: &mut Vec<String>) {
    if fs_islink(src) {
        // A symlink inside the evidence tree may point anywhere; never follow it.
        log_warn!("Skipping symlinked evidence {} for the failure bundle.", src);
        return;
    }
    let dest = py_join(bundle_dir, rel_dest);
    let parent = py_dirname(&dest);
    if let Err(exc) = (|| -> std::io::Result<()> {
        if !parent.is_empty() {
            std::fs::create_dir_all(&parent)?;
        }
        std::fs::copy(src, &dest)?;
        Ok(())
    })() {
        log_warn!("Could not copy {} into failure bundle: {}", src, exc);
        return;
    }
    artifacts.push(rel_dest.to_string());
}

/// Bundle the referenced video(s) (upstream `_bundle_videos`).
fn bundle_videos(props: &Map<String, Value>, bundle_dir: &str, artifacts: &mut Vec<String>) {
    let prop_value = props
        .get(PROP_VIDEO)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let video_path = match resolve_file(&prop_value, &["recording.webm", "video.webm"]) {
        Some(p) => p,
        None => return,
    };
    if fs_isdir(&video_path) {
        let mut videos: Vec<String> = list_dir(&video_path)
            .into_iter()
            .filter(|name| {
                let full = py_join(&video_path, name);
                fs_isfile(&full) && !fs_islink(&full)
            })
            .map(|name| py_join(&video_path, &name))
            .collect();
        videos.sort();
        if videos.len() == 1 {
            copy_into_bundle(&videos[0], bundle_dir, "video.webm", artifacts);
        } else {
            for video in &videos {
                copy_into_bundle(video, bundle_dir, &py_base(video), artifacts);
            }
        }
    } else {
        copy_into_bundle(&video_path, bundle_dir, "video.webm", artifacts);
    }
}

/// Bundle the JSON logs referenced by properties / proofs base
/// (upstream `_bundle_json_logs`).
fn bundle_json_logs(
    props: &Map<String, Value>,
    proofs_base: Option<&str>,
    bundle_dir: &str,
    artifacts: &mut Vec<String>,
    tree_cache: &mut HashMap<(String, String), Option<String>>,
) {
    let network_value = props
        .get(PROP_NETWORK_LOGS)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if let Some(network) = resolve_file(&network_value, &["network_logs.json"]) {
        copy_into_bundle(&network, bundle_dir, "network.json", artifacts);
    }

    let planner_value = props
        .get(PROP_PLANNER_THOUGHTS)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if let Some(planner) = resolve_file(
        &planner_value,
        &["planner_thoughts.json", "agent_inner_thoughts.json"],
    ) {
        copy_into_bundle(&planner, bundle_dir, "planner_thoughts.json", artifacts);
    }

    let console = find_in_tree(proofs_base.unwrap_or(""), "console_logs.json", Some(tree_cache));
    if let Some(console) = console {
        copy_into_bundle(&console, bundle_dir, "console.json", artifacts);
    }
}

/// Resolve the screenshots directory from the screenshot property or the
/// proofs base (upstream `_resolve_screenshots_dir`).
fn resolve_screenshots_dir(props: &Map<String, Value>, proofs_base: Option<&str>) -> Option<String> {
    let shot_value = props
        .get(PROP_SCREENSHOT)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let shot_path = if shot_value.is_empty() {
        None
    } else {
        first_existing(&[&shot_value])
    };
    if let Some(shot_path) = shot_path {
        let dir_path = if fs_isdir(&shot_path) {
            shot_path
        } else {
            py_dirname(&shot_path)
        };
        if !dir_path.is_empty() && !fs_islink(&dir_path) {
            return Some(dir_path);
        }
    }
    if let Some(proofs_base) = proofs_base {
        if fs_isdir(proofs_base) && !fs_islink(proofs_base) {
            let candidate = py_join(proofs_base, "screenshots");
            if fs_isdir(&candidate) && !fs_islink(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// Bundle the most-recent screenshots plus failure-named extras
/// (upstream `_bundle_screenshots`).
fn bundle_screenshots(
    props: &Map<String, Value>,
    proofs_base: Option<&str>,
    bundle_dir: &str,
    max_screenshots: usize,
    artifacts: &mut Vec<String>,
) {
    let screenshots_dir = match resolve_screenshots_dir(props, proofs_base) {
        Some(d) => d,
        None => return,
    };

    let pattern = format!("{}/*.png", screenshots_dir.trim_end_matches('/'));
    let mut png_paths: Vec<String> = glob(&pattern)
        .into_iter()
        .filter(|path| !fs_islink(path))
        .collect();
    // Most recent first; ties fall back to the path for deterministic order
    // (reverse=True sorts by mtime DESC then path DESC, like upstream).
    png_paths.sort_by(|a, b| {
        let ma = fs_getmtime(a);
        let mb = fs_getmtime(b);
        match (ma, mb) {
            (Some(x), Some(y)) => y.cmp(&x).then_with(|| b.cmp(a)),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => b.cmp(a),
        }
    });

    let mut selected: Vec<String> = png_paths.iter().take(max_screenshots).cloned().collect();
    // Renumber oldest-first so the narrative order matches chronology.
    selected.sort_by(|a, b| {
        let ma = fs_getmtime(a);
        let mb = fs_getmtime(b);
        match (ma, mb) {
            (Some(x), Some(y)) => x.cmp(&y).then_with(|| a.cmp(b)),
            (Some(_), None) => std::cmp::Ordering::Greater,
            (None, Some(_)) => std::cmp::Ordering::Less,
            (None, None) => a.cmp(b),
        }
    });
    for (idx, src) in selected.iter().enumerate() {
        let rel = py_join("screenshots", &format!("step_{:02}.png", idx + 1));
        copy_into_bundle(src, bundle_dir, &rel, artifacts);
    }

    // Screenshots whose name mentions a failure are always included, even
    // outside the most-recent window.
    let already_copied: HashSet<String> = selected.iter().map(|src| py_base(src)).collect();
    for src in &png_paths {
        let base = py_base(src);
        if base.to_lowercase().contains("fail") && !already_copied.contains(&base) {
            let rel = py_join("screenshots", &base);
            copy_into_bundle(src, bundle_dir, &rel, artifacts);
        }
    }
}

/// Bundle the agents internal logs (upstream `_bundle_internal_logs`).
fn bundle_internal_logs(
    props: &Map<String, Value>,
    bundle_dir: &str,
    artifacts: &mut Vec<String>,
    tree_cache: &mut HashMap<(String, String), Option<String>>,
) {
    let logs_value = props
        .get(PROP_INTERNAL_LOGS)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let mut logs = match resolve_file(&logs_value, &["agent_inner_thoughts.json"]) {
        Some(l) => l,
        None => return,
    };
    if fs_isdir(&logs) {
        logs = match find_in_tree(&logs, "agent_inner_thoughts.json", Some(tree_cache)) {
            Some(l) => l,
            None => return,
        };
    }
    copy_into_bundle(&logs, bundle_dir, "agent_inner_thoughts.json", artifacts);
}

// ---------------------------------------------------------------------------
// ZIP reading + DEFLATE (zipfile subset for trace DOM extraction)
// ---------------------------------------------------------------------------

mod zip {
    use super::BundleError;

    #[derive(Debug, Clone)]
    pub struct ZipInfo {
        pub filename: String,
        pub file_size: u64,
        pub method: u16,
        pub csize: u64,
        pub crc: u32,
        pub header_offset: u64,
    }

    fn bad_zip(message: impl Into<String>) -> BundleError {
        BundleError::new("BadZipFile", message)
    }

    fn read_u16(d: &[u8], off: usize) -> u16 {
        u16::from_le_bytes([d[off], d[off + 1]])
    }

    fn read_u32(d: &[u8], off: usize) -> u32 {
        u32::from_le_bytes([d[off], d[off + 1], d[off + 2], d[off + 3]])
    }

    fn read_u64(d: &[u8], off: usize) -> u64 {
        u64::from_le_bytes([
            d[off],
            d[off + 1],
            d[off + 2],
            d[off + 3],
            d[off + 4],
            d[off + 5],
            d[off + 6],
            d[off + 7],
        ])
    }

    /// Parse a ZIP archive from raw bytes (EOCD / zip64 / central directory).
    pub fn parse(data: &[u8]) -> Result<Vec<ZipInfo>, BundleError> {
        if data.len() < 22 {
            return Err(bad_zip("File is not a zip file"));
        }
        let mut eocd = None;
        let min_start = data.len().saturating_sub(22 + 65535);
        let mut i = data.len() - 22;
        loop {
            if &data[i..i + 4] == b"PK\x05\x06" {
                let comment_len = read_u16(data, i + 20) as usize;
                if i + 22 + comment_len <= data.len() {
                    eocd = Some(i);
                    break;
                }
            }
            if i == min_start {
                break;
            }
            i -= 1;
        }
        let eocd = eocd.ok_or_else(|| bad_zip("File is not a zip file"))?;

        let mut count = read_u16(data, eocd + 10) as u64;
        let mut cd_size = read_u32(data, eocd + 12) as u64;
        let mut cd_offset = read_u32(data, eocd + 16) as u64;
        if count == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF {
            if eocd >= 20 && &data[eocd - 20..eocd - 16] == b"PK\x06\x07" {
                let z64_off = read_u64(data, eocd - 12) as usize;
                if z64_off + 56 <= data.len() && &data[z64_off..z64_off + 4] == b"PK\x06\x06" {
                    count = read_u64(data, z64_off + 32);
                    cd_size = read_u64(data, z64_off + 40);
                    cd_offset = read_u64(data, z64_off + 48);
                }
            }
        }
        if cd_offset as usize > data.len() || cd_size as usize > data.len() {
            return Err(bad_zip("Bad magic number for central directory"));
        }

        let mut entries = Vec::new();
        let mut pos = cd_offset as usize;
        for _ in 0..count {
            if pos + 46 > data.len() || &data[pos..pos + 4] != b"PK\x01\x02" {
                return Err(bad_zip("Bad magic number for central directory"));
            }
            let flags = read_u16(data, pos + 8);
            let method = read_u16(data, pos + 10);
            let crc = read_u32(data, pos + 16);
            let mut csize = read_u32(data, pos + 20) as u64;
            let mut usize_ = read_u32(data, pos + 24) as u64;
            let name_len = read_u16(data, pos + 28) as usize;
            let extra_len = read_u16(data, pos + 30) as usize;
            let comment_len = read_u16(data, pos + 32) as usize;
            let mut header_offset = read_u32(data, pos + 42) as u64;
            let name_start = pos + 46;
            if name_start + name_len > data.len() {
                return Err(bad_zip("Truncated central directory entry"));
            }
            let raw_name = &data[name_start..name_start + name_len];
            let utf8_flag = flags & 0x800 != 0;
            let filename = decode_name(raw_name, utf8_flag);
            // zip64 extra field (header id 0x0001) supplies the big sizes.
            let extra_start = name_start + name_len;
            let extra_end = extra_start + extra_len;
            if extra_end <= data.len() {
                let mut ep = extra_start;
                while ep + 4 <= extra_end {
                    let id = read_u16(data, ep);
                    let sz = read_u16(data, ep + 2) as usize;
                    if ep + 4 + sz > extra_end {
                        break;
                    }
                    if id == 0x0001 {
                        let mut fp = ep + 4;
                        if usize_ == 0xFFFF_FFFF && fp + 8 <= ep + 4 + sz {
                            usize_ = read_u64(data, fp);
                            fp += 8;
                        }
                        if csize == 0xFFFF_FFFF && fp + 8 <= ep + 4 + sz {
                            csize = read_u64(data, fp);
                            fp += 8;
                        }
                        if header_offset == 0xFFFF_FFFF && fp + 8 <= ep + 4 + sz {
                            header_offset = read_u64(data, fp);
                        }
                    }
                    ep += 4 + sz;
                }
            }
            entries.push(ZipInfo {
                filename,
                file_size: usize_,
                method,
                csize,
                crc,
                header_offset,
            });
            pos = extra_end + comment_len;
        }
        Ok(entries)
    }

    fn decode_name(raw: &[u8], utf8: bool) -> String {
        if utf8 {
            String::from_utf8_lossy(raw).to_string()
        } else if raw.is_ascii() {
            raw.iter().map(|&b| b as char).collect()
        } else {
            raw.iter()
                .map(|&b| {
                    if b.is_ascii() {
                        b as char
                    } else {
                        '\u{fffd}'
                    }
                })
                .collect()
        }
    }

    /// Read and decompress one entry (STORED + DEFLATE), verifying CRC-32.
    pub fn read_entry(data: &[u8], info: &ZipInfo) -> Result<Vec<u8>, BundleError> {
        if info.method == 0 && info.crc != 0 {
            // stored payload
        }
        let ho = info.header_offset as usize;
        if ho + 30 > data.len() || &data[ho..ho + 4] != b"PK\x03\x04" {
            return Err(bad_zip("Bad magic number for file header"));
        }
        let flags = read_u16(data, ho + 6);
        if flags & 0x1 != 0 {
            return Err(BundleError::new(
                "NotImplementedError",
                "That compression method is not supported (encrypted entry)",
            ));
        }
        let name_len = read_u16(data, ho + 26) as usize;
        let extra_len = read_u16(data, ho + 28) as usize;
        let data_start = ho + 30 + name_len + extra_len;
        let data_end = data_start.checked_add(info.csize as usize).ok_or_else(|| bad_zip("Bad compressed data size"))?;
        if data_end > data.len() {
            return Err(bad_zip("Bad compressed data size"));
        }
        let payload = &data[data_start..data_end];
        let out = match info.method {
            0 => payload.to_vec(),
            8 => inflate(payload, info.file_size)?,
            other => {
                return Err(BundleError::new(
                    "NotImplementedError",
                    format!("That compression method is not supported (method {})", other),
                ))
            }
        };
        if out.len() as u64 != info.file_size {
            return Err(bad_zip("Bad zip data (size mismatch)"));
        }
        if crc32(&out) != info.crc {
            return Err(bad_zip("Bad CRC-32 for file data"));
        }
        Ok(out)
    }

    // -- DEFLATE (RFC 1951) ------------------------------------------------

    struct BitReader<'a> {
        data: &'a [u8],
        byte_pos: usize,
        bit_pos: u32,
    }

    impl<'a> BitReader<'a> {
        fn new(data: &'a [u8]) -> Self {
            BitReader {
                data,
                byte_pos: 0,
                bit_pos: 0,
            }
        }

        fn read_bits(&mut self, n: u32) -> Result<u32, BundleError> {
            let mut out = 0u32;
            for i in 0..n {
                if self.byte_pos >= self.data.len() {
                    return Err(bad_zip("Invalid deflate stream (out of bits)"));
                }
                let bit = (self.data[self.byte_pos] >> self.bit_pos) & 1;
                out |= (bit as u32) << i;
                self.bit_pos += 1;
                if self.bit_pos == 8 {
                    self.bit_pos = 0;
                    self.byte_pos += 1;
                }
            }
            Ok(out)
        }

        fn align_byte(&mut self) {
            if self.bit_pos != 0 {
                self.bit_pos = 0;
                self.byte_pos += 1;
            }
        }
    }

    struct Huffman {
        count: [u16; 16],
        symbol: Vec<u16>,
    }

    fn build_huffman(lengths: &[u8]) -> Result<Huffman, BundleError> {
        let mut count = [0u16; 16];
        for &l in lengths {
            count[l as usize] += 1;
        }
        if count[0] as usize == lengths.len() {
            // No codes at all: empty table (valid for the distance tree).
            return Ok(Huffman {
                count,
                symbol: Vec::new(),
            });
        }
        // Check for over-subscription.
        let mut left = 1i32;
        for len in 1..16 {
            left <<= 1;
            left -= count[len] as i32;
            if left < 0 {
                return Err(bad_zip("Invalid deflate stream (oversubscribed code)"));
            }
        }
        let mut offs = [0u16; 16];
        for len in 1..15 {
            offs[len + 1] = offs[len] + count[len];
        }
        let mut symbol = vec![0u16; lengths.len()];
        for (sym, &l) in lengths.iter().enumerate() {
            if l != 0 {
                symbol[offs[l as usize] as usize] = sym as u16;
                offs[l as usize] += 1;
            }
        }
        Ok(Huffman { count, symbol })
    }

    fn decode_symbol(h: &Huffman, br: &mut BitReader) -> Result<u16, BundleError> {
        let mut code = 0i32;
        let mut first = 0i32;
        let mut index = 0i32;
        for len in 1..16 {
            code |= br.read_bits(1)? as i32;
            let count = h.count[len] as i32;
            if code - count < first {
                return Ok(h.symbol[(index + (code - first)) as usize]);
            }
            index += count;
            first += count;
            first <<= 1;
            code <<= 1;
        }
        Err(bad_zip("Invalid deflate stream (bad code)"))
    }

    const LEN_BASE: [u16; 29] = [
        3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
        131, 163, 195, 227, 258,
    ];
    const LEN_EXTRA: [u8; 29] = [
        0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
    ];
    const DIST_BASE: [u16; 30] = [
        1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
        2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
    ];
    const DIST_EXTRA: [u8; 30] = [
        0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12,
        13, 13,
    ];
    const CLEN_ORDER: [usize; 19] = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];

    /// Inflate a raw DEFLATE stream (RFC 1951).
    pub fn inflate(data: &[u8], expected_size: u64) -> Result<Vec<u8>, BundleError> {
        let mut br = BitReader::new(data);
        let mut out: Vec<u8> = Vec::with_capacity(expected_size.min(64 * 1024 * 1024) as usize);
        loop {
            let bfinal = br.read_bits(1)?;
            let btype = br.read_bits(2)?;
            match btype {
                0 => {
                    br.align_byte();
                    if br.byte_pos + 4 > data.len() {
                        return Err(bad_zip("Invalid deflate stream (stored block header)"));
                    }
                    let len = read_u16(data, br.byte_pos) as usize;
                    let nlen = read_u16(data, br.byte_pos + 2) as usize;
                    br.byte_pos += 4;
                    if len ^ 0xFFFF != nlen {
                        return Err(bad_zip("Invalid deflate stream (stored block LEN/NLEN)"));
                    }
                    if br.byte_pos + len > data.len() {
                        return Err(bad_zip("Invalid deflate stream (stored block overrun)"));
                    }
                    out.extend_from_slice(&data[br.byte_pos..br.byte_pos + len]);
                    br.byte_pos += len;
                }
                1 => {
                    // RFC 1951 predefined literal/length code lengths:
                    // 0-143: 8 bits, 144-255: 9 bits, 256-279: 7 bits,
                    // 280-287: 8 bits (canonical order is by length, then
                    // symbol, so 256-279 are the SHORTEST codes here).
                    let mut lit_lengths = [0u8; 288];
                    for (i, item) in lit_lengths.iter_mut().enumerate() {
                        *item = match i {
                            0..=143 => 8,
                            144..=255 => 9,
                            256..=279 => 7,
                            _ => 8,
                        };
                    }
                    let dist_lengths = [5u8; 30];
                    let lit = build_huffman(&lit_lengths)?;
                    let dist = build_huffman(&dist_lengths)?;
                    inflate_block(&mut br, &lit, &dist, &mut out)?;
                }
                2 => {
                    let hlit = br.read_bits(5)? as usize + 257;
                    let hdist = br.read_bits(5)? as usize + 1;
                    let hclen = br.read_bits(4)? as usize + 4;
                    if hlit > 286 || hdist > 30 {
                        return Err(bad_zip("Invalid deflate stream (bad counts)"));
                    }
                    let mut clen_lengths = [0u8; 19];
                    for i in 0..hclen {
                        clen_lengths[CLEN_ORDER[i]] = br.read_bits(3)? as u8;
                    }
                    let clen = build_huffman(&clen_lengths)?;
                    let mut lengths = vec![0u8; hlit + hdist];
                    let mut i = 0usize;
                    while i < lengths.len() {
                        let sym = decode_symbol(&clen, &mut br)?;
                        match sym {
                            0..=15 => {
                                lengths[i] = sym as u8;
                                i += 1;
                            }
                            16 => {
                                if i == 0 {
                                    return Err(bad_zip(
                                        "Invalid deflate stream (repeat with no previous)",
                                    ));
                                }
                                let prev = lengths[i - 1];
                                let rep = 3 + br.read_bits(2)? as usize;
                                for _ in 0..rep {
                                    if i >= lengths.len() {
                                        return Err(bad_zip("Invalid deflate stream (repeat overflow)"));
                                    }
                                    lengths[i] = prev;
                                    i += 1;
                                }
                            }
                            17 => {
                                let rep = 3 + br.read_bits(3)? as usize;
                                i = write_zeros(&mut lengths, i, rep)?;
                            }
                            18 => {
                                let rep = 11 + br.read_bits(7)? as usize;
                                i = write_zeros(&mut lengths, i, rep)?;
                            }
                            _ => return Err(bad_zip("Invalid deflate stream (bad clen symbol)")),
                        }
                    }
                    let lit = build_huffman(&lengths[..hlit])?;
                    let dist = build_huffman(&lengths[hlit..])?;
                    inflate_block(&mut br, &lit, &dist, &mut out)?;
                }
                _ => return Err(bad_zip("Invalid deflate stream (block type 3)")),
            }
            if bfinal == 1 {
                break;
            }
        }
        Ok(out)
    }

    fn write_zeros(lengths: &mut [u8], mut i: usize, rep: usize) -> Result<usize, BundleError> {
        for _ in 0..rep {
            if i >= lengths.len() {
                return Err(bad_zip("Invalid deflate stream (zero-run overflow)"));
            }
            lengths[i] = 0;
            i += 1;
        }
        Ok(i)
    }

    fn inflate_block(
        br: &mut BitReader,
        lit: &Huffman,
        dist: &Huffman,
        out: &mut Vec<u8>,
    ) -> Result<(), BundleError> {
        loop {
            let sym = decode_symbol(lit, br)?;
            match sym {
                0..=255 => out.push(sym as u8),
                256 => return Ok(()),
                257..=285 => {
                    let li = (sym - 257) as usize;
                    let length =
                        LEN_BASE[li] as usize + br.read_bits(LEN_EXTRA[li] as u32)? as usize;
                    let dsym = decode_symbol(dist, br)? as usize;
                    if dsym >= 30 {
                        return Err(bad_zip("Invalid deflate stream (bad distance code)"));
                    }
                    let distance =
                        DIST_BASE[dsym] as usize + br.read_bits(DIST_EXTRA[dsym] as u32)? as usize;
                    if distance > out.len() {
                        return Err(bad_zip("Invalid deflate stream (distance too far back)"));
                    }
                    let from = out.len() - distance;
                    for k in 0..length {
                        let byte = out[from + k];
                        out.push(byte);
                    }
                }
                _ => return Err(bad_zip("Invalid deflate stream (bad literal/length code)")),
            }
        }
    }

    // -- CRC-32 -------------------------------------------------------------

    /// CRC-32 (IEEE, reflected polynomial 0xEDB88320) as used by ZIP.
    /// Table rebuilt per call (256 entries, negligible next to file IO).
    pub fn crc32(data: &[u8]) -> u32 {
        let mut table = [0u32; 256];
        for (i, item) in table.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB88320 ^ (c >> 1) } else { c >> 1 };
            }
            *item = c;
        }
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            let idx = ((crc ^ b as u32) & 0xFF) as usize;
            crc = (crc >> 8) ^ table[idx];
        }
        crc ^ 0xFFFF_FFFF
    }
}

// ---------------------------------------------------------------------------
// JUnit testcase parsing (upstream parse_junit_testcases)
// ---------------------------------------------------------------------------

/// Parse a merged JUnit XML file into a JSON array of testcase objects.
///
/// One object per testcase with keys: `name`, `classname`, `status`
/// (`"passed"` | `"failed"` | `"error"`), `failure_message` (string or null),
/// `system_out`, `properties` (object, insertion order) and `time` (float).
///
/// Upstream exceptions surface as [`BundleError`]: a missing file is class
/// `"FileNotFoundError"`, malformed XML class `"ParseError"`, and a root
/// element that is neither `<testsuites>` nor `<testsuite>` class
/// `"JUnitXmlError"` (junitparser's own exception).
pub fn parse_junit_testcases(junit_xml_path: &str) -> Result<Value, BundleError> {
    let suites = parse_junit_root(junit_xml_path)?;

    let mut testcases: Vec<Value> = Vec::new();
    for suite in &suites {
        for test_case in &suite.testcases {
            let mut status = "passed";
            let mut messages: Vec<String> = Vec::new();
            for result in &test_case.results {
                match result.tag.as_str() {
                    "error" => status = "error",
                    "failure" if status != "error" => status = "failed",
                    _ => {}
                }
                // message = getattr(result, "message", None) or getattr(result, "text", None)
                let message = match &result.message {
                    Some(m) if !m.is_empty() => Some(m.clone()),
                    _ => result.text.clone().filter(|t| !t.is_empty()),
                };
                if let Some(message) = message {
                    messages.push(message);
                }
            }

            // Properties via test_case.child(Properties); prop.value or "".
            // (bundle.py wraps this in try/except purely defensively; the dict
            // build itself cannot fail.)
            let mut properties = Map::new();
            for (prop_name, prop_value) in &test_case.properties {
                properties.insert(prop_name.clone(), Value::from(prop_value.clone()));
            }

            // Duration: float(test_case.time or 0.0); TypeError/ValueError → 0.0;
            // non-finite or <= 0 → 0.0.
            let duration = match &test_case.time_raw {
                None => 0.0f64,
                Some(raw) => match py_float_parse(raw) {
                    Some(v) => {
                        if v.is_finite() && v > 0.0 {
                            v
                        } else {
                            0.0
                        }
                    }
                    None => 0.0,
                },
            };

            let system_out = read_system_out(test_case);

            testcases.push(serde_json::json!({
                "name": test_case.name.clone().unwrap_or_default(),
                "classname": test_case.classname.clone().unwrap_or_default(),
                "status": status,
                "failure_message": if messages.is_empty() { Value::Null } else { Value::from(messages.join("\n")) },
                "system_out": system_out,
                "properties": properties,
                "time": duration,
            }));
        }
    }
    Ok(Value::Array(testcases))
}

/// Read (and join) the system-out content of a testcase
/// (upstream `_read_system_out`).
fn read_system_out(test_case: &JUnitTestCase) -> String {
    let parts: Vec<String> = test_case.system_outs.clone();
    parts
        .iter()
        .filter(|part| !part.is_empty() && !part.trim().is_empty())
        .map(|part| part.trim().to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------------------
// Bundle creation
// ---------------------------------------------------------------------------

/// Copy all referenced evidence into `bundle_dir`; returns relative artifact
/// paths (upstream `_bundle_evidence`).
fn bundle_evidence(
    props: &Map<String, Value>,
    bundle_dir: &str,
    max_screenshots: usize,
    tree_cache: &mut HashMap<(String, String), Option<String>>,
) -> Vec<String> {
    let mut artifacts: Vec<String> = Vec::new();
    let proofs_base_raw = props
        .get(PROP_PROOFS_BASE)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let mut proofs_base = first_existing(&[&proofs_base_raw]);
    if let Some(pb) = &proofs_base {
        if fs_isfile(pb) {
            proofs_base = Some(py_dirname(pb));
        }
    }

    bundle_videos(props, bundle_dir, &mut artifacts);
    bundle_json_logs(props, proofs_base.as_deref(), bundle_dir, &mut artifacts, tree_cache);
    bundle_screenshots(props, proofs_base.as_deref(), bundle_dir, max_screenshots, &mut artifacts);
    bundle_internal_logs(props, bundle_dir, &mut artifacts, tree_cache);
    bundle_trace(props, proofs_base.as_deref(), bundle_dir, &mut artifacts);
    artifacts
}

/// Extract the largest `.html` entries of a Playwright trace zip into `dom/`
/// (upstream `_extract_trace_dom`). Returns the relative paths of extracted
/// files; never raises.
fn extract_trace_dom(zip_path: &str, bundle_dir: &str) -> Vec<String> {
    let mut extracted: Vec<String> = Vec::new();
    let dom_dir = py_join(bundle_dir, "dom");
    let result = (|| -> Result<Vec<String>, BundleError> {
        let raw = std::fs::read(zip_path).map_err(|e| io_error_to_bundle(zip_path, &e))?;
        let entries = zip::parse(&raw)?;
        let mut html_entries: Vec<&zip::ZipInfo> = entries
            .iter()
            .filter(|info| !info.filename.ends_with('/') && info.filename.to_lowercase().ends_with(".html"))
            .collect();
        html_entries.sort_by(|a, b| b.file_size.cmp(&a.file_size));
        if html_entries.is_empty() {
            return Ok(Vec::new());
        }
        std::fs::create_dir_all(&dom_dir).map_err(|e| io_error_to_bundle(&dom_dir, &e))?;
        let mut out = Vec::new();
        for (index, info) in html_entries.iter().take(DOM_EXTRACT_LIMIT).enumerate() {
            let entry_name = {
                let base = py_base(&info.filename);
                if base.is_empty() {
                    format!("page_{}.html", index + 1)
                } else {
                    base
                }
            };
            let dest = py_join(&dom_dir, &entry_name);
            let content = zip::read_entry(&raw, info)?;
            std::fs::write(&dest, &content).map_err(|e| io_error_to_bundle(&dest, &e))?;
            out.push(py_join("dom", &entry_name));
        }
        Ok(out)
    })();
    match result {
        Ok(paths) => extracted = paths,
        Err(exc) => {
            log_warn!("Could not extract DOM snapshots from trace {}: {}", zip_path, exc);
            for rel_path in &extracted {
                let _ = std::fs::remove_file(&py_join(bundle_dir, rel_path));
            }
            return Vec::new();
        }
    }
    extracted
}

/// Bundle the Playwright trace zip plus its DOM snapshots
/// (upstream `_bundle_trace`).
fn bundle_trace(
    props: &Map<String, Value>,
    proofs_base: Option<&str>,
    bundle_dir: &str,
    artifacts: &mut Vec<String>,
) {
    let video_value = props
        .get(PROP_VIDEO)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let screenshot_value = props
        .get(PROP_SCREENSHOT)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let video_base = first_existing(&[&video_value]);
    let screenshot_base = first_existing(&[&screenshot_value]);
    let mut bases: Vec<String> = Vec::new();
    if let Some(pb) = proofs_base {
        if !pb.is_empty() {
            bases.push(pb.to_string());
        }
    }
    if let Some(v) = video_base {
        bases.push(v);
    }
    if let Some(s) = screenshot_base {
        bases.push(s);
    }

    let mut trace_zip: Option<String> = None;
    for base in &bases {
        let base_dir = if fs_isdir(base) {
            base.clone()
        } else {
            py_dirname(base)
        };
        if base_dir.is_empty() {
            continue;
        }
        let pattern = format!("{}/*.zip", base_dir.trim_end_matches('/'));
        let candidate = glob(&pattern).into_iter().find(|path| fs_isfile(path));
        if let Some(found) = candidate {
            trace_zip = Some(found);
            break;
        }
    }
    let Some(trace_zip) = trace_zip else {
        return;
    };
    copy_into_bundle(&trace_zip, bundle_dir, "trace.zip", artifacts);
    for rel_path in extract_trace_dom(&trace_zip, bundle_dir) {
        artifacts.push(rel_path);
    }
}

// ---------------------------------------------------------------------------
// bundle.md shaping
// ---------------------------------------------------------------------------

/// Make arbitrary text safe inline in markdown (collapse newlines, escape
/// pipes) — upstream `_escape_inline`.
fn escape_inline(value: &str) -> String {
    value
        .replace("\r\n", " ")
        .replace('\r', " ")
        .replace('\n', " ")
        .replace('|', "\\|")
}

/// Pick a backtick fence that cannot be broken by the fenced content
/// (upstream `_code_fence`): one longer than the longest backtick run inside
/// the content (minimum 3).
fn code_fence(content: &str) -> String {
    let mut longest = 0usize;
    let mut run = 0usize;
    for c in content.chars() {
        if c == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    "`".repeat(3.max(longest + 1))
}

/// Truncate a property value for the table (upstream `_truncate`): escape
/// inline first, then cut at `limit` CHARACTERS (Python len semantics) and
/// append `...`.
fn truncate(value: &str, limit: usize) -> String {
    let escaped = escape_inline(value);
    let total: Vec<char> = escaped.chars().collect();
    if total.len() <= limit {
        return escaped;
    }
    let head: String = total[..limit].iter().collect();
    format!("{}...", head)
}

/// List every file in the bundle (relative paths, sorted), excluding
/// bundle.md itself (upstream `_list_bundled_files`).
fn list_bundled_files(bundle_dir: &str) -> Vec<String> {
    let mut bundled: Vec<String> = Vec::new();
    let root_abs = fs_realpath(bundle_dir);
    // os.walk(bundle_dir): top-down, does not follow symlinked directories.
    let mut queue: Vec<String> = vec![bundle_dir.trim_end_matches('/').to_string()];
    while let Some(dir) = queue.pop() {
        let mut names = list_dir(&dir);
        names.sort();
        for name in names {
            let full = py_join(&dir, &name);
            let is_symlink = fs_islink(&full);
            let is_dir = fs_isdir(&full);
            if is_dir {
                if !is_symlink {
                    queue.push(full);
                }
                continue;
            }
            // A non-dir entry (incl. file symlinks) is listed by os.walk.
            if name == "bundle.md" && fs_realpath(&dir) == root_abs {
                continue;
            }
            let rel = fs_relpath(&full, bundle_dir);
            bundled.push(rel);
        }
    }
    bundled.sort();
    bundled
}

/// `os.path.relpath(full, start)` (POSIX, lexical): walk common segments and
/// prepend `..` for the remainder.
fn fs_relpath(full: &str, start: &str) -> String {
    let norm_full = py_normpath(full);
    let norm_start = py_normpath(start);
    let a: Vec<&str> = norm_full.split('/').filter(|s| !s.is_empty()).collect();
    let b: Vec<&str> = norm_start.split('/').filter(|s| !s.is_empty()).collect();
    let abs_full = norm_full.starts_with('/');
    let abs_start = norm_start.starts_with('/');
    if abs_full != abs_start {
        // os.path.relpath between relative and absolute anchors cwd; callers
        // always pass two absolute paths here.
        return norm_full;
    }
    let mut common = 0usize;
    while common < a.len() && common < b.len() && a[common] == b[common] {
        common += 1;
    }
    let mut parts: Vec<String> = Vec::new();
    for _ in common..b.len() {
        parts.push("..".to_string());
    }
    for seg in &a[common..] {
        parts.push(seg.to_string());
    }
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

/// Write the bundle.md summary describing the failure and its artifacts
/// (upstream `_write_bundle_md`). I/O errors surface as upstream OSError.
fn write_bundle_md(bundle_dir: &str, testcase: &Value) -> Result<(), BundleError> {
    let name = testcase
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let name = if name.is_empty() {
        "unknown_testcase".to_string()
    } else {
        name
    };
    let status = testcase.get("status").and_then(|v| v.as_str()).unwrap_or("");
    let classname = testcase
        .get("classname")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let time = testcase.get("time").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let failure_message = testcase.get("failure_message").and_then(|v| v.as_str());
    let system_out = testcase.get("system_out").and_then(|v| v.as_str()).unwrap_or("");
    let properties = testcase.get("properties").and_then(|v| v.as_object());

    let mut lines: Vec<String> = vec![
        format!("# Failure bundle: {}", escape_inline(&name)),
        String::new(),
        format!("- **Status:** {}", status),
        format!(
            "- **Feature:** {}",
            escape_inline(if classname.is_empty() { "unknown" } else { classname })
        ),
        format!("- **Duration:** {:.2}s", time),
        String::new(),
        "## Failure message".to_string(),
        String::new(),
    ];
    if let Some(failure_message) = failure_message {
        let fence = code_fence(failure_message);
        lines.push(fence.clone());
        lines.push(failure_message.to_string());
        lines.push(fence);
        lines.push(String::new());
    } else {
        lines.push("(no failure message recorded)".to_string());
        lines.push(String::new());
    }
    if !system_out.is_empty() {
        let fence = code_fence(system_out);
        lines.push("## System output".to_string());
        lines.push(String::new());
        lines.push(fence.clone());
        lines.push(system_out.to_string());
        lines.push(fence);
        lines.push(String::new());
    }

    lines.push("## Properties".to_string());
    lines.push(String::new());
    lines.push("| Name | Value |".to_string());
    lines.push("| --- | --- |".to_string());
    match properties {
        Some(props) if !props.is_empty() => {
            for (prop_name, prop_value) in props {
                let pv = prop_value.as_str().map(|s| s.to_string()).unwrap_or_else(|| {
                    // Property values are strings upstream (prop.value or "");
                    // non-strings cannot occur from the parser.
                    String::new()
                });
                lines.push(format!("| {} | {} |", truncate(prop_name, PROP_VALUE_TRUNCATE_LEN), truncate(&pv, PROP_VALUE_TRUNCATE_LEN)));
            }
        }
        _ => {
            lines.push("| (none recorded) | |".to_string());
        }
    }
    lines.push(String::new());
    lines.push("## Classification".to_string());
    lines.push(String::new());
    lines.push(UNCLASSIFIED_TEXT.to_string());
    lines.push(String::new());

    let artifacts = list_bundled_files(bundle_dir);
    lines.push("## Artifacts".to_string());
    lines.push(String::new());
    if !artifacts.is_empty() {
        for path in &artifacts {
            lines.push(format!("- [{}]({})", path, path));
        }
    } else {
        lines.push("(no artifacts could be collected for this failure)".to_string());
    }
    lines.push(String::new());
    lines.push("## Suggested next steps".to_string());
    lines.push(String::new());
    lines.push("- Inspect the most recent screenshots around the moment of failure.".to_string());
    lines.push("- Check `network.json` for failing HTTP calls (4xx/5xx responses or timeouts).".to_string());
    lines.push("- Review `planner_thoughts.json` for element-identification issues (selectors that no longer match).".to_string());
    lines.push("- Re-run the scenario once to check whether the failure is flaky.".to_string());
    lines.push(String::new());

    let bundle_md = py_join(bundle_dir, "bundle.md");
    std::fs::write(&bundle_md, lines.join("\n"))
        .map_err(|e| io_error_to_bundle(&bundle_md, &e))
}

/// Create an evidence bundle for every failed/errored testcase in a merged
/// JUnit XML (upstream `create_failure_bundles`; sync port of the async
/// coroutine whose body is fully synchronous).
///
/// Args:
/// - `junit_xml_path`: path to the merged JUnit XML file.
/// - `output_dir`: directory that will contain the per-testcase bundle
///   folders; `None` defaults to `<junit xml dir>/bundles/`.
/// - `max_screenshots`: maximum number of most-recent screenshots to bundle.
///
/// Returns the paths of the created bundle directories. Fails like upstream
/// on unreadable junit XML ([`BundleError`], class `ParseError` /
/// `FileNotFoundError` / `JUnitXmlError`) and on bundle.md write errors
/// (class `OSError` subclasses).
pub fn create_failure_bundles(
    junit_xml_path: &str,
    output_dir: Option<&str>,
    max_screenshots: usize,
) -> Result<Vec<String>, BundleError> {
    let junit_xml_path = py_abspath(junit_xml_path);
    let base_dir = py_dirname(&junit_xml_path);
    let bundles_root = match output_dir {
        Some(dir) => dir.to_string(),
        None => py_join(&base_dir, "bundles"),
    };
    let mut bundles: Vec<String> = Vec::new();
    // Shared across all per-testcase evidence lookups so a proofs tree shared
    // by many failing cases is walked once instead of once per case.
    let mut tree_cache: HashMap<(String, String), Option<String>> = HashMap::new();

    let parsed = parse_junit_testcases(&junit_xml_path)?;
    let cases = parsed.as_array().cloned().unwrap_or_default();
    let failing: Vec<&Value> = cases
        .iter()
        .filter(|case| {
            matches!(
                case.get("status").and_then(|v| v.as_str()),
                Some("failed") | Some("error")
            )
        })
        .collect();
    let names: Vec<String> = failing
        .iter()
        .map(|case| {
            let name = case.get("name").and_then(|v| v.as_str()).unwrap_or("");
            if name.is_empty() {
                "unknown_testcase".to_string()
            } else {
                name.to_string()
            }
        })
        .collect();
    let dir_names = resolve_bundle_dir_names(&names);
    let mut written: HashSet<String> = HashSet::new();

    for (testcase, testcase_name) in failing.iter().zip(names.iter()) {
        let dir_value = dir_names
            .get(testcase_name.as_str())
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let bundle_dir = py_join(&bundles_root, &dir_value);
        if written.contains(&bundle_dir) {
            // Duplicate testcase name: keep one bundle dir per testcase name.
            continue;
        }
        if let Err(exc) = std::fs::create_dir_all(&bundle_dir) {
            log_error!("Could not create bundle directory {}: {}", bundle_dir, exc);
            continue;
        }

        let props = testcase
            .get("properties")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        bundle_evidence(&props, &bundle_dir, max_screenshots, &mut tree_cache);
        write_bundle_md(&bundle_dir, testcase)?;
        written.insert(bundle_dir.clone());
        bundles.push(bundle_dir.clone());
        log_info!("Created failure bundle for testcase {} at {}", testcase_name, bundle_dir);
    }

    Ok(bundles)
}

/// Create failure bundles for the newest run output under `<root>/output`
/// (upstream `create_run_bundles`; sync port of the async coroutine whose body
/// is fully synchronous). Upstream default `project_source_root="./opt"`.
///
/// Finds the newest `output/*/` directory that contains a `*_result.xml`
/// merged JUnit file and bundles the failed testcases from it. A malformed or
/// corrupt `*_result.xml` never aborts the search: it is logged and the next
/// readable result file (then older runs) is tried. Never fails.
///
/// Returns the created bundle directories (empty if no run output found).
pub fn create_run_bundles(project_source_root: &str) -> Vec<String> {
    let output_root = py_join(project_source_root, "output");
    if !fs_isdir(&output_root) {
        log_warn!(
            "No output directory found under {}; skipping failure bundles.",
            py_abspath(project_source_root)
        );
        return Vec::new();
    }

    // Newest run first; the path breaks mtime ties deterministically so
    // run_YYYYMMDD_HHMMSS names resolve chronologically.
    let mut run_dirs: Vec<String> = list_dir(&output_root)
        .into_iter()
        .map(|name| py_join(&output_root, &name))
        .filter(|path| fs_isdir(path))
        .collect();
    run_dirs.sort_by(|a, b| {
        let ma = fs_getmtime(a);
        let mb = fs_getmtime(b);
        match (ma, mb) {
            (Some(x), Some(y)) => y.cmp(&x).then_with(|| b.cmp(a)),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => b.cmp(a),
        }
    });
    for run_dir in &run_dirs {
        let pattern = format!("{}/*_result.xml", run_dir.trim_end_matches('/'));
        let mut junit_files = glob(&pattern);
        junit_files.sort_by(|a, b| {
            let ma = fs_getmtime(a);
            let mb = fs_getmtime(b);
            match (ma, mb) {
                (Some(x), Some(y)) => y.cmp(&x).then_with(|| b.cmp(a)),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => b.cmp(a),
            }
        });
        if junit_files.is_empty() {
            continue;
        }
        log_info!("Creating failure bundles for run output: {}", run_dir);
        for junit_file in &junit_files {
            match create_failure_bundles(junit_file, None, 3) {
                Ok(created) => {
                    // Upstream returns whatever the call produced (even an
                    // empty list) as soon as one result file is readable.
                    return created;
                }
                Err(exc) => {
                    // A malformed/corrupt *_result.xml must not abort bundle
                    // creation while other readable results exist in the same
                    // run dir.
                    log_warn!("Skipping unreadable junit result {}: {}", junit_file, exc);
                }
            }
        }
        log_warn!(
            "No readable *_result.xml files in {}; trying older runs.",
            run_dir
        );
    }

    log_warn!(
        "No readable *_result.xml files found under {}; skipping failure bundles.",
        output_root
    );
    Vec::new()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn tmpdir(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "herc_bundle_test_{}_{}_{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn sanitize_name_matches_stake_id_rules() {
        assert_eq!(sanitize_name("a b:c/d\\e.f"), "a_b_c_d_e_f");
        assert_eq!(sanitize_name("plain"), "plain");
    }

    #[test]
    fn resolve_bundle_dir_names_is_collision_free_and_stable() {
        let names = vec![
            "a b".to_string(),
            "a_b".to_string(),
            "plain".to_string(),
            "plain".to_string(),
        ];
        let mapping = resolve_bundle_dir_names(&names);
        // "plain" keeps its legacy name (same name twice -> one shared dir).
        assert_eq!(mapping.get("plain").unwrap().as_str().unwrap(), "plain");
        let a = mapping.get("a b").unwrap().as_str().unwrap().to_string();
        let b = mapping.get("a_b").unwrap().as_str().unwrap().to_string();
        assert_ne!(a, b);
        // Upstream keeps the LEGACY sanitized name for the first claimant and
        // hashes only from the second colliding name on.
        assert_eq!(a, "a_b");
        assert!(b.starts_with("a_b_") && b.len() == "a_b_".len() + 8);
        // SHA-1 prefix is of the COLLIDING name's own raw name (upstream
        // hashlib.sha1(raw_name.encode("utf-8"))); the first claimant's dir is
        // never hashed.
        let digest_b = sha1::hex_digest(b"a_b");
        assert!(b.ends_with(&digest_b[..8]));
        assert_ne!(fold_dir_name(&a), fold_dir_name(&b));
        assert_eq!(sha1::hex_digest(b"hello"), "aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d");
    }

    #[test]
    fn resolve_bundle_dir_names_folds_case() {
        let names = vec!["Run".to_string(), "run".to_string()];
        let mapping = resolve_bundle_dir_names(&names);
        let first = mapping.get("Run").unwrap().as_str().unwrap().to_string();
        let second = mapping.get("run").unwrap().as_str().unwrap().to_string();
        assert_eq!(first, "Run");
        assert_ne!(fold_dir_name(&first), fold_dir_name(&second));
    }

    #[test]
    fn parse_junit_testcases_statuses_and_fields() {
        let dir = tmpdir("parse");
        let path = dir.join("merged_result.xml");
        std::fs::write(
            &path,
            r#"<?xml version="1.0" encoding="utf-8"?>
<testsuites>
  <testsuite name="s1" time="0.5">
    <testcase name="ok case" classname="Feature A" time="1.25">
      <properties>
        <property name="Proofs Video" value="/tmp/v.webm"/>
        <property name="Empty" value=""/>
      </properties>
    </testcase>
    <testcase name="failed case" classname="Feature A" time="2,5">
      <failure message="boom &lt;bad&gt;" type="AssertionError">stack line
second line</failure>
      <system-out>out one</system-out>
      <system-out>out two</system-out>
    </testcase>
    <testcase name="errored case" classname="Feature A" time="junk">
      <error message="first"/>
      <failure message="second"/>
      <skipped message="meh"/>
    </testcase>
  </testsuite>
</testsuites>"#,
        )
        .unwrap();
        let cases = parse_junit_testcases(path.to_str().unwrap()).unwrap();
        let arr = cases.as_array().unwrap();
        assert_eq!(arr.len(), 3);
        assert_eq!(arr[0]["status"], "passed");
        assert_eq!(arr[0]["time"], serde_json::json!(1.25));
        assert_eq!(arr[0]["properties"]["Proofs Video"], "/tmp/v.webm");
        assert_eq!(arr[0]["properties"]["Empty"], "");
        assert!(arr[0]["failure_message"].is_null());
        assert_eq!(arr[1]["time"], serde_json::json!(25.0));
        assert_eq!(arr[1]["status"], "failed");
        assert_eq!(arr[1]["failure_message"], "boom <bad>");
        // Multiple system-out children joined, stripped.
        assert_eq!(arr[1]["system_out"], "out one\nout two");
        // error beats failure; garbage time -> 0.0; skipped only adds message.
        assert_eq!(arr[2]["status"], "error");
        assert_eq!(arr[2]["time"], serde_json::json!(0.0));
        assert_eq!(arr[2]["failure_message"], "first\nsecond\nmeh");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parse_junit_testcases_error_paths() {
        // Missing file -> FileNotFoundError.
        let err = parse_junit_testcases("/nonexistent/herc/missing.xml").unwrap_err();
        assert_eq!(err.class(), "FileNotFoundError");
        // Malformed XML -> ParseError.
        let dir = tmpdir("bad");
        let path = dir.join("bad.xml");
        std::fs::write(&path, "<testsuites><oops></testsuites>").unwrap();
        let err = parse_junit_testcases(path.to_str().unwrap()).unwrap_err();
        assert_eq!(err.class(), "ParseError");
        // Invalid root element -> JUnitXmlError.
        std::fs::write(&path, "<root><child/></root>").unwrap();
        let err = parse_junit_testcases(path.to_str().unwrap()).unwrap_err();
        assert_eq!(err.class(), "JUnitXmlError");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn negative_and_nan_junit_times_are_reported_as_zero() {
        let dir = tmpdir("time");
        let path = dir.join("j.xml");
        std::fs::write(
            &path,
            r#"<testsuite name="s">
  <testcase name="t1" time="-3.2"><failure message="x"/></testcase>
  <testcase name="t2" time="nan"><failure message="x"/></testcase>
  <testcase name="t3" time="inf"><failure message="x"/></testcase>
  <testcase name="t4" time="0"><failure message="x"/></testcase>
</testsuite>"#,
        )
        .unwrap();
        let cases = parse_junit_testcases(path.to_str().unwrap()).unwrap();
        for case in cases.as_array().unwrap() {
            assert_eq!(case["time"], serde_json::json!(0.0));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bundle_md_escapes_hostile_name_and_neutralizes_fences() {
        assert_eq!(escape_inline("a|b\nc\rd"), "a\\|b c d");
        assert_eq!(code_fence("no ticks"), "```");
        assert_eq!(code_fence("x```y"), "````");
        assert_eq!(code_fence("````"), "`````");
        // Truncate cuts at character positions (Python len semantics).
        let long = "aé".repeat(150);
        let out = truncate(&long, 200);
        assert_eq!(out.chars().count(), 203);
        assert!(out.ends_with("..."));
    }

    #[test]
    fn zip_inflate_reads_deflate_and_stored_entries() {
        const TRACE_ZIP: &[u8] = &[
            0x50, 0x4b, 0x03, 0x04, 0x14, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x21, 0x00,
            0xcf, 0x7a, 0xcb, 0x21, 0x1d, 0x00, 0x00, 0x00, 0x47, 0x01, 0x00, 0x00, 0x15, 0x00,
            0x00, 0x00, 0x72, 0x65, 0x73, 0x6f, 0x75, 0x72, 0x63, 0x65, 0x73, 0x2f, 0x70, 0x61,
            0x67, 0x65, 0x5f, 0x31, 0x2e, 0x68, 0x74, 0x6d, 0x6c, 0xb3, 0xc9, 0x28, 0xc9, 0xcd,
            0xb1, 0xb3, 0x49, 0xca, 0x4f, 0xa9, 0xb4, 0x73, 0x1c, 0x05, 0x8e, 0xc4, 0x02, 0x1b,
            0x7d, 0x70, 0x90, 0xd9, 0xe8, 0x83, 0xc3, 0x8f, 0x0b, 0x00, 0x50, 0x4b, 0x03, 0x04,
            0x14, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x21, 0x00, 0x16, 0x2a, 0xb6, 0x29,
            0x0f, 0x00, 0x00, 0x00, 0x11, 0x00, 0x00, 0x00, 0x0b, 0x00, 0x00, 0x00, 0x70, 0x61,
            0x67, 0x65, 0x5f, 0x32, 0x2e, 0x68, 0x74, 0x6d, 0x6c, 0xb3, 0xc9, 0x28, 0xc9, 0xcd,
            0xb1, 0x2b, 0xc9, 0xcc, 0xab, 0xb4, 0xd1, 0x07, 0x33, 0x01, 0x50, 0x4b, 0x03, 0x04,
            0x14, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x21, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0e, 0x00, 0x00, 0x00, 0x72, 0x65,
            0x73, 0x6f, 0x75, 0x72, 0x63, 0x65, 0x73, 0x2f, 0x64, 0x69, 0x72, 0x2f, 0x50, 0x4b,
            0x03, 0x04, 0x14, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x21, 0x00, 0xd9, 0xd3,
            0xaa, 0x1e, 0x10, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x09, 0x00, 0x00, 0x00,
            0x6e, 0x6f, 0x74, 0x65, 0x73, 0x2e, 0x74, 0x78, 0x74, 0x73, 0x74, 0x6f, 0x72, 0x65,
            0x64, 0x20, 0x64, 0x61, 0x74, 0x61, 0x20, 0x68, 0x65, 0x72, 0x65, 0x50, 0x4b, 0x01,
            0x02, 0x14, 0x03, 0x14, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x21, 0x00, 0xcf,
            0x7a, 0xcb, 0x21, 0x1d, 0x00, 0x00, 0x00, 0x47, 0x01, 0x00, 0x00, 0x15, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0x01, 0x00, 0x00, 0x00,
            0x00, 0x72, 0x65, 0x73, 0x6f, 0x75, 0x72, 0x63, 0x65, 0x73, 0x2f, 0x70, 0x61, 0x67,
            0x65, 0x5f, 0x31, 0x2e, 0x68, 0x74, 0x6d, 0x6c, 0x50, 0x4b, 0x01, 0x02, 0x14, 0x03,
            0x14, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x21, 0x00, 0x16, 0x2a, 0xb6, 0x29,
            0x0f, 0x00, 0x00, 0x00, 0x11, 0x00, 0x00, 0x00, 0x0b, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0x01, 0x50, 0x00, 0x00, 0x00, 0x70, 0x61,
            0x67, 0x65, 0x5f, 0x32, 0x2e, 0x68, 0x74, 0x6d, 0x6c, 0x50, 0x4b, 0x01, 0x02, 0x14,
            0x03, 0x14, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x21, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0e, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0x01, 0x88, 0x00, 0x00, 0x00, 0x72,
            0x65, 0x73, 0x6f, 0x75, 0x72, 0x63, 0x65, 0x73, 0x2f, 0x64, 0x69, 0x72, 0x2f, 0x50,
            0x4b, 0x01, 0x02, 0x14, 0x03, 0x14, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x21,
            0x00, 0xd9, 0xd3, 0xaa, 0x1e, 0x10, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x09,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0x01, 0xb4,
            0x00, 0x00, 0x00, 0x6e, 0x6f, 0x74, 0x65, 0x73, 0x2e, 0x74, 0x78, 0x74, 0x50, 0x4b,
            0x05, 0x06, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x04, 0x00, 0xef, 0x00, 0x00, 0x00,
            0xeb, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        let entries = zip::parse(TRACE_ZIP).unwrap();
        assert_eq!(entries.len(), 4);
        let big = entries
            .iter()
            .find(|e| e.filename == "resources/page_1.html")
            .unwrap();
        let content = zip::read_entry(TRACE_ZIP, big).unwrap();
        assert!(content.starts_with(b"<html><body>"));
        assert!(content.ends_with(b"</body></html>\n"));
        assert_eq!(content.len(), 327);
        let stored = entries
            .iter()
            .find(|e| e.filename == "notes.txt")
            .unwrap();
        assert_eq!(zip::read_entry(TRACE_ZIP, stored).unwrap(), b"stored data here");
        // Corrupt stream -> error (never panics).
        let mut corrupt = TRACE_ZIP.to_vec();
        let mid = 60;
        corrupt[mid] ^= 0xFF;
        let entries2 = zip::parse(&corrupt).unwrap();
        let big2 = entries2
            .iter()
            .find(|e| e.filename == "resources/page_1.html")
            .unwrap();
        // Either inflate fails or CRC fails; must error, not panic.
        assert!(zip::read_entry(&corrupt, big2).is_err());
    }

    #[test]
    fn extract_trace_dom_picks_largest_html_entries() {
        let dir = tmpdir("dom");
        let zip_path = dir.join("trace.zip");
        // Two deflate .html entries + one .txt (ignored).
        let mut raw: Vec<u8> = Vec::new();
        let mut central: Vec<u8> = Vec::new();
        let mut offsets: Vec<u32> = Vec::new();
        // STORED entries only here (the deflate path is covered by the
        // dedicated embedded-zip test above).
        let mk = |name: &str, data: &[u8], raw: &mut Vec<u8>, offsets: &mut Vec<u32>, central: &mut Vec<u8>| {
            let payload = data.to_vec();
            let method = 0u16;
            let crc = super::zip::crc32(data);
            let csize = data.len() as u32;
            let usize_ = data.len() as u32;
            offsets.push(raw.len() as u32);
            raw.extend_from_slice(b"PK\x03\x04");
            raw.extend_from_slice(&14u16.to_le_bytes()); // version
            raw.extend_from_slice(&0u16.to_le_bytes()); // flags
            raw.extend_from_slice(&method.to_le_bytes());
            raw.extend_from_slice(&0u16.to_le_bytes()); // time
            raw.extend_from_slice(&0u16.to_le_bytes()); // date
            raw.extend_from_slice(&crc.to_le_bytes());
            raw.extend_from_slice(&csize.to_le_bytes());
            raw.extend_from_slice(&usize_.to_le_bytes());
            raw.extend_from_slice(&(name.len() as u16).to_le_bytes());
            raw.extend_from_slice(&0u16.to_le_bytes());
            raw.extend_from_slice(name.as_bytes());
            raw.extend_from_slice(&payload);
            central.extend_from_slice(b"PK\x01\x02");
            central.extend_from_slice(&14u16.to_le_bytes());
            central.extend_from_slice(&14u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&method.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&csize.to_le_bytes());
            central.extend_from_slice(&usize_.to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&offsets.last().unwrap().to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        };
        // Only stored entries here (deflate covered by the dedicated test).
        mk("big.html", &[b'X'; 400], &mut raw, &mut offsets, &mut central);
        mk("small.html", b"<html/>", &mut raw, &mut offsets, &mut central);
        mk("skip.txt", b"nope", &mut raw, &mut offsets, &mut central);
        let cd_offset = raw.len() as u32;
        raw.extend_from_slice(&central);
        raw.extend_from_slice(b"PK\x05\x06");
        raw.extend_from_slice(&0u16.to_le_bytes());
        raw.extend_from_slice(&0u16.to_le_bytes());
        raw.extend_from_slice(&3u16.to_le_bytes());
        raw.extend_from_slice(&3u16.to_le_bytes());
        raw.extend_from_slice(&(central.len() as u32).to_le_bytes());
        raw.extend_from_slice(&cd_offset.to_le_bytes());
        raw.extend_from_slice(&0u16.to_le_bytes());
        std::fs::write(&zip_path, &raw).unwrap();

        let bundle_dir = dir.join("bundle");
        std::fs::create_dir_all(&bundle_dir).unwrap();
        let extracted = extract_trace_dom(zip_path.to_str().unwrap(), bundle_dir.to_str().unwrap());
        assert_eq!(
            extracted,
            vec!["dom/big.html", "dom/small.html"],
            "txt entries skipped, sorted by size desc"
        );
        assert!(bundle_dir.join("dom/big.html").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn create_failure_bundles_only_for_failed_testcases() {
        let dir = tmpdir("create");
        let path = dir.join("merged_result.xml");
        std::fs::write(
            &path,
            r#"<testsuite name="s">
  <testcase name="good one" classname="F" time="1"><properties><property name="Proofs Video" value="NOWHERE"/></properties></testcase>
  <testcase name="bad one" classname="F" time="2"><failure message="boom"/></testcase>
  <testcase name="bad one" classname="F" time="3"><error message="dup"/></testcase>
</testsuite>"#,
        )
        .unwrap();
        let out = dir.join("bundles");
        let bundles =
            create_failure_bundles(path.to_str().unwrap(), Some(out.to_str().unwrap()), 3).unwrap();
        // Duplicate failing testcase name -> ONE shared bundle dir; the FIRST
        // failing case owns it (upstream `if bundle_dir in written: continue`
        // keeps the first write), so the summary reflects the failure result
        // (status "failed", message "boom", time 2.0).
        assert_eq!(bundles.len(), 1);
        // sanitize_name replaces spaces: the dir name is "bad_one".
        let md = std::fs::read_to_string(out.join("bad_one/bundle.md")).unwrap();
        assert!(md.starts_with("# Failure bundle: bad one\n"));
        assert!(md.contains("- **Status:** failed"));
        assert!(md.contains("- **Duration:** 2.00s"));
        assert!(md.contains("## Failure message"));
        assert!(md.contains("boom"));
        assert!(md.contains(UNCLASSIFIED_TEXT));
        assert!(md.contains("(no artifacts could be collected for this failure)"));
        // Upstream writes "\n".join(lines) where the final element is "" — the
        // file ends with exactly one trailing newline.
        assert!(md.ends_with('\n'));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bundle_contains_expected_artifacts() {
        let dir = tmpdir("art");
        // Proofs base with screenshots + network logs.
        let proofs = dir.join("proofs");
        let shots = proofs.join("screenshots");
        std::fs::create_dir_all(&shots).unwrap();
        std::fs::write(shots.join("step_a.png"), b"png1").unwrap();
        std::fs::write(shots.join("step_b.png"), b"png2").unwrap();
        std::fs::write(shots.join("step_c.png"), b"png3").unwrap();
        std::fs::write(shots.join("step_d.png"), b"png4").unwrap();
        std::fs::write(proofs.join("console_logs.json"), b"{}").unwrap();
        std::fs::write(dir.join("net.log"), b"[]").unwrap();
        let path = dir.join("result.xml");
        std::fs::write(
            &path,
            format!(
                r#"<testsuite name="s">
  <testcase name="bad one" classname="F" time="2">
    <failure message="boom"/>
    <properties>
      <property name="Proofs Base Folder, includes screenshots, recording, netwrok logs, api logs, sec logs, accessibility logs" value="{}"/>
      <property name="Network Logs" value="{}"/>
    </properties>
  </testcase>
</testsuite>"#,
                proofs.display(),
                dir.join("net.log").display()
            ),
        )
        .unwrap();
        let bundles = create_failure_bundles(path.to_str().unwrap(), None, 3).unwrap();
        assert_eq!(bundles.len(), 1);
        let bundle_dir = Path::new(&bundles[0]);
        // bundle.md lists relative artifact paths.
        let md = std::fs::read_to_string(bundle_dir.join("bundle.md")).unwrap();
        assert!(md.contains("- [screenshots/step_01.png](screenshots/step_01.png)"));
        assert!(md.contains("- [screenshots/step_02.png](screenshots/step_02.png)"));
        assert!(md.contains("- [screenshots/step_03.png](screenshots/step_03.png)"));
        assert!(md.contains("- [network.json](network.json)"));
        assert!(md.contains("- [console.json](console.json)"));
        assert!(bundle_dir.join("network.json").exists());
        assert!(bundle_dir.join("console.json").exists());
        // max_screenshots=3 selected 3 of the 4 pngs.
        assert_eq!(list_bundled_files(bundles[0].as_str()).len(), 5);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bundle_with_missing_evidence_does_not_crash() {
        let dir = tmpdir("missing");
        let path = dir.join("result.xml");
        std::fs::write(
            &path,
            r#"<testsuite name="s">
  <testcase name="bad one" classname="F" time="2">
    <failure message="boom"/>
    <properties>
      <property name="Proofs Video" value="/definitely/not/here"/>
      <property name="Proofs Screenshot" value="/also/missing"/>
    </properties>
  </testcase>
</testsuite>"#,
        )
        .unwrap();
        let bundles = create_failure_bundles(path.to_str().unwrap(), None, 3).unwrap();
        assert_eq!(bundles.len(), 1);
        assert!(Path::new(&bundles[0]).join("bundle.md").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn symlinked_evidence_never_reaches_bundle() {
        #[cfg(unix)]
        {
            let dir = tmpdir("symlink");
            let proofs = dir.join("proofs");
            // Upstream globs <proofs_base>/screenshots/*.png only, so the
            // evidence tree needs the screenshots/ subdirectory.
            let shots = proofs.join("screenshots");
            std::fs::create_dir_all(&shots).unwrap();
            std::fs::write(shots.join("real.png"), b"png").unwrap();
            std::os::unix::fs::symlink(dir.join("outside.png"), shots.join("link.png")).unwrap();
            std::fs::write(dir.join("outside.png"), b"secret").unwrap();
            let path = dir.join("result.xml");
            std::fs::write(
                &path,
                format!(
                    r#"<testsuite name="s"><testcase name="bad one" classname="F" time="1"><failure message="x"/><properties><property name="Proofs Base Folder, includes screenshots, recording, netwrok logs, api logs, sec logs, accessibility logs" value="{}"/></properties></testcase></testsuite>"#,
                    proofs.display()
                ),
            )
            .unwrap();
            let bundles = create_failure_bundles(path.to_str().unwrap(), None, 3).unwrap();
            let md = std::fs::read_to_string(Path::new(&bundles[0]).join("bundle.md")).unwrap();
            // Upstream renumbers the most-recent window to step_NN.png; the
            // symlinked evidence is skipped entirely (islink filter).
            assert!(md.contains("- [screenshots/step_01.png](screenshots/step_01.png)"));
            assert!(!md.contains("link.png"));
            assert!(!md.contains("real.png"));
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn create_run_bundles_uses_newest_run_dir_and_skips_malformed() {
        let dir = tmpdir("runs");
        let root = dir.join("opt");
        let old = root.join("output").join("run_20200101_000000");
        let new = root.join("output").join("run_20260101_000000");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&new).unwrap();
        // Old run has a readable result; new run's is malformed.
        std::fs::write(
            old.join("a_result.xml"),
            r#"<testsuite name="s"><testcase name="bad one" classname="F" time="1"><failure message="old boom"/></testcase></testsuite>"#,
        )
        .unwrap();
        std::fs::write(new.join("a_result.xml"), "<not closed").unwrap();
        let bundles = create_run_bundles(root.to_str().unwrap());
        assert_eq!(bundles.len(), 1);
        // sanitize_name replaces spaces in the bundle dir name.
        assert!(bundles[0].contains("bad_one"));
        // No output dir at all -> empty.
        let empty_root = dir.join("nooutput");
        std::fs::create_dir_all(&empty_root).unwrap();
        assert!(create_run_bundles(empty_root.to_str().unwrap()).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn py_float_parse_and_truncate_semantics() {
        assert_eq!(py_float_parse("1.25"), Some(1.25));
        assert_eq!(py_float_parse("  2 "), Some(2.0));
        assert_eq!(py_float_parse("nan").map(|v| v.is_nan()), Some(true));
        assert_eq!(py_float_parse("inf"), Some(f64::INFINITY));
        assert_eq!(py_float_parse("1e3"), Some(1000.0));
        assert_eq!(py_float_parse("abc"), None);
        assert_eq!(py_float_parse(""), None);
        assert_eq!(py_float_parse("1_0.5"), Some(10.5));
        // Truncate cuts at CHARACTER positions and appends "...".
        assert_eq!(truncate("hello world", 5), "hello...");
        assert_eq!(truncate("héllo wörld", 5), "héllo...");
        assert_eq!(truncate("short", 200), "short");
        // Escape-inline happens before truncation.
        assert_eq!(truncate("a|b", 200), "a\\|b");
        assert_eq!(truncate("x\ny", 200), "x y");
    }
}
