#![forbid(unsafe_code)]

use serde_json::Value;
use crate::core::memory::yaml_rt::{RtNode, RtScalar};

use crate::config::{py_exists, py_join};
use crate::intelligence::pycompat::{py_splitlines, py_trim};
use crate::utils::py_json;

// ---------------------------------------------------------------------------
// Error carrier — upstream exception class + CPython `str(e)` message.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct LoaderError {
    /// Upstream exception class (`OSError`, `FileNotFoundError`,
    /// `NotADirectoryError`, `PermissionError`, `UnicodeDecodeError`).
    pub class: &'static str,
    /// Python `str(exception)` text.
    pub message: String,
}

impl LoaderError {
    pub fn class(&self) -> &'static str {
        self.class
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for LoaderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

impl std::error::Error for LoaderError {}

/// Map an `io::Error` on `path` to the CPython `OSError` subclasses
/// `os.listdir`/`open` raise (`FileNotFoundError` [Errno 2],
/// `NotADirectoryError` [Errno 20], `PermissionError` [Errno 13]).
fn io_loader_error(e: &std::io::Error, path: &str) -> LoaderError {
    let (class, text): (&'static str, String) = match e.raw_os_error() {
        Some(2) => ("FileNotFoundError", format!("[Errno 2] No such file or directory: '{}'", path)),
        Some(20) => ("NotADirectoryError", format!("[Errno 20] Not a directory: '{}'", path)),
        Some(13) => ("PermissionError", format!("[Errno 13] Permission denied: '{}'", path)),
        _ => ("OSError", format!("{}: '{}'", e, path)),
    };
    LoaderError { class, message: text }
}

/// `os.path.isfile` (follows symlinks; false for anything unreadable).
fn is_file(path: &str) -> bool {
    std::fs::metadata(path).map(|m| m.is_file()).unwrap_or(false)
}

/// `os.path.isdir` for the walker partition.
fn is_dir(path: &str) -> bool {
    std::fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false)
}

/// `os.listdir` — readdir order (deliberately NOT sorted, like CPython).
fn py_listdir(path: &str) -> Result<Vec<String>, LoaderError> {
    let mut names = Vec::new();
    let entries = std::fs::read_dir(path).map_err(|e| io_loader_error(&e, path))?;
    for entry in entries {
        let entry = entry.map_err(|e| io_loader_error(&e, path))?;
        let name = entry.file_name();
        names.push(name.to_string_lossy().into_owned());
    }
    Ok(names)
}

/// `open(path, "r", encoding="utf-8").read()` with CPython universal
/// newlines and the exact `UnicodeDecodeError` wording on bad bytes.
fn read_text_utf8(path: &str) -> Result<String, LoaderError> {
    let bytes = std::fs::read(path).map_err(|e| io_loader_error(&e, path))?;
    match String::from_utf8(bytes) {
        Ok(text) => Ok(text),
        Err(err) => {
            let pos = err.utf8_error().valid_up_to();
            let bad = err.as_bytes().get(pos).copied().unwrap_or(0);
            let detail = if err.utf8_error().error_len().is_none() {
                "unexpected end of data"
            } else if (0x80..=0xBF).contains(&bad) {
                "invalid continuation byte"
            } else {
                "invalid start byte"
            };
            Err(LoaderError {
                class: "UnicodeDecodeError",
                message: format!(
                    "'utf-8' codec can't decode byte 0x{:02x} in position {}: {}",
                    bad, pos, detail
                ),
            })
        }
    }
}

/// `name.endswith((...))` over a tuple of extensions (case-sensitive, like
/// Python `str.endswith`).
fn ends_with_any(name: &str, exts: &[&str]) -> bool {
    exts.iter().any(|ext| name.ends_with(ext))
}

const TEXT_EXTENSIONS: [&str; 6] = [".txt", ".json", ".csv", ".rft", ".yaml", ".yml"];
const HELPER_EXTENSIONS: [&str; 3] = [".json", ".yaml", ".yml"];

/// Upstream `load_data(test_data_path)` — consolidated data from all
/// text-extension files directly inside `test_data_path` (flat, not
/// recursive), plus the `helper_spec_file_paths` line for `.json/.yaml/.yml`.
pub fn load_data(test_data_path: &str) -> Result<String, LoaderError> {
    let mut selected_files: Vec<String> = Vec::new();
    let mut consolidated_data = String::new();

    for filename in py_listdir(test_data_path)? {
        let file_path = py_join(test_data_path, &filename);
        if is_file(&file_path) {
            // Skip non-text files.
            if !ends_with_any(&filename, &TEXT_EXTENSIONS) {
                crate::log_info!("Skipping non-text file: {}", file_path);
                continue;
            }
            // Keep track of .json/.yaml/.yml files.
            if ends_with_any(&filename, &HELPER_EXTENSIONS) {
                selected_files.push(file_path.clone());
            }

            // Sanitize filename for use in the data block.
            let sanitized_filename = filename
                .replace('.', "_")
                .replace(' ', "_")
                .replace('-', "_")
                .replace(':', "_")
                .replace('/', "_")
                .replace('\\', "_")
                .replace('(', "_")
                .replace(')', "_")
                .replace('[', "_")
                .replace(']', "_")
                .to_uppercase();

            let new_read = read_and_process_file(&file_path, &sanitized_filename)?;
            consolidated_data.push_str(&new_read);
        }
    }

    // Prepare a comma-separated string of selected files.
    let li_selected_files = selected_files.join(", ");
    let mut result = consolidated_data;
    if !li_selected_files.is_empty() {
        result.push_str(&format!("\nhelper_spec_file_paths: {}", li_selected_files));
    }
    Ok(result)
}

/// Upstream `list_load_data(test_data_dir)` — `(rel_path, processed_text)`
/// tuples for every file under `test_data_dir` (recursive os.walk order).
pub fn list_load_data(test_data_dir: &str) -> Result<Vec<(String, String)>, LoaderError> {
    let mut result: Vec<(String, String)> = Vec::new();
    if !test_data_dir.is_empty() && py_exists(test_data_dir) {
        let mut walk_order: Vec<String> = Vec::new();
        walk_files(test_data_dir, &mut walk_order)?;
        for file_path in walk_order {
            // Get relative path for sanitized filename; the walk builds every
            // path as `py_join(test_data_dir, ...)` so the relative part is
            // the exact remainder (os.path.relpath over walk-produced paths,
            // tolerant of a trailing slash on the base).
            let stripped = file_path.strip_prefix(test_data_dir).unwrap_or(&file_path);
            let rel_path = stripped.strip_prefix('/').unwrap_or(stripped).to_string();
            let sanitized_filename = rel_path.replace('\\', "/");
            let new_read = read_and_process_file(&file_path, &sanitized_filename)?;
            result.push((rel_path, new_read));
        }
    }
    Ok(result)
}

/// Walk `dir` recursively in `os.walk` pre-order, ignoring directory read errors.
fn walk_files(dir: &str, out: &mut Vec<String>) -> Result<(), LoaderError> {
    let mut subdirs = Vec::new();
    match py_listdir(dir) {
        Ok(names) => {
            for name in names {
                let path = py_join(dir, &name);
                if is_dir(&path) {
                    subdirs.push(path);
                } else {
                    out.push(path);
                }
            }
        }
        // os.walk with the default onerror=None ignores OSError scandir
        // failures (e.g. ENOTDIR on a file-as-top path).
        Err(_) => return Ok(()),
    }
    for sub in subdirs {
        walk_files(&sub, out)?;
    }
    Ok(())
}

/// Upstream `read_and_process_file(file_path, sanitized_filename)`.
pub fn read_and_process_file(file_path: &str, sanitized_filename: &str) -> Result<String, LoaderError> {
    let mut new_read = String::new();
    let raw = read_text_utf8(file_path)?;
    let raw_data = py_trim(&raw);
    if !raw_data.is_empty() {
        // Upstream matches on `file_path.endswith(...)` (case-sensitive).
        if ends_with_any(file_path, &[".yaml", ".yml"]) {
            // Load YAML, then dump in a minimal style; any failure keeps the
            // raw text (upstream catches Exception and logs a warning).
            match yaml_safe_dump_flow_from_text(raw_data) {
                Some(minified_yaml) => {
                    new_read.push_str(&format!(
                        "\nfollowing is test_data from {}\n{}\n",
                        sanitized_filename, minified_yaml
                    ));
                }
                None => {
                    crate::log_warn!("Failed to parse YAML");
                    new_read.push_str(&format!(
                        "\nfollowing is test_data from {}\n{}\n",
                        sanitized_filename, raw_data
                    ));
                }
            }
        } else if file_path.ends_with(".json") {
            // Load JSON, then dump with minimal separators (ensure_ascii=True
            // default); any failure keeps the raw text.
            match py_json::parse(raw_data) {
                Ok(json_data) => {
                    new_read.push_str(&format!(
                        "\nfollowing is test_data from {}\n{}\n",
                        sanitized_filename,
                        py_json_dumps_ascii(&json_data)
                    ));
                }
                Err(_) => {
                    crate::log_warn!("Failed to parse JSON");
                    new_read.push_str(&format!(
                        "\nfollowing is test_data from {}\n{}\n",
                        sanitized_filename, raw_data
                    ));
                }
            }
        } else {
            // General file types: remove redundant empty lines.
            let cleaned_data = py_splitlines(raw_data)
                .iter()
                .map(|ln| py_trim(ln))
                .filter(|ln| !ln.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            new_read.push_str(&format!(
                "\nfollowing is test_data from {}\n{}\n",
                sanitized_filename, cleaned_data
            ));
        }
    }
    crate::log_info!("Test data loaded from: {}", file_path);
    Ok(new_read)
}

/// Upstream `get_test_data_file_paths(test_data_path)` — absolute paths of
/// the text-extension files directly inside the folder (exists-check first).
pub fn get_test_data_file_paths(test_data_path: &str) -> Result<Vec<String>, LoaderError> {
    let mut file_paths = Vec::new();
    if py_exists(test_data_path) {
        for filename in py_listdir(test_data_path)? {
            let file_path = py_join(test_data_path, &filename);
            if is_file(&file_path) && ends_with_any(&filename, &TEXT_EXTENSIONS) {
                file_paths.push(file_path);
            }
        }
    }
    Ok(file_paths)
}

// ---------------------------------------------------------------------------
// JSON minification — json.dumps(obj, separators=(",", ":")) with the
// ensure_ascii=True default (every non-ASCII code point becomes \uXXXX,
// astral code points become surrogate-pair escapes).
// ---------------------------------------------------------------------------

/// Render a parsed value with Python `json.dumps(..., ensure_ascii=True)` semantics,
/// escaping non-ASCII characters and lone-surrogate markers as `\uXXXX`.
fn py_json_dumps_ascii(v: &Value) -> String {
    let base = py_json::dump(v);
    let chars: Vec<char> = base.chars().collect();
    let mut out = String::with_capacity(base.len());
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == py_json::MARK {
            if let Some(cp) = py_json::is_marker_at(&chars, i) {
                // Lone surrogate → its 6-char `\udXXX` escape text.
                out.push_str(&format!("\\u{:04x}", cp));
                i += 6;
                continue;
            }
            // Unreachable: the dump layer escapes real U+0000 (`\u0000`).
            out.push(c);
            i += 1;
            continue;
        }
        let cp = c as u32;
        if cp <= 0x7E {
            out.push(c);
        } else if cp > 0xFFFF {
            let rest = cp - 0x10000;
            let hi = 0xD800 + (rest >> 10);
            let lo = 0xDC00 + (rest & 0x3FF);
            out.push_str(&format!("\\u{:04x}\\u{:04x}", hi, lo));
        } else {
            out.push_str(&format!("\\u{:04x}", cp));
        }
        i += 1;
    }
    out
}

/// Parse + dump convenience used by [`read_and_process_file`]: YAML text in,
/// minified flow-style text out; `None` = upstream would have caught an
/// exception and kept the raw text. The parse goes through the pyyaml-
/// faithful round-trip layer ([`yaml_rt::yaml_safe_load_rt`]) — the config
/// subset parser keeps its own semantics for the config commands.
fn yaml_safe_dump_flow_from_text(raw: &str) -> Option<String> {
    match crate::core::memory::yaml_rt::yaml_safe_load_rt(raw) {
        // Upstream: `yaml.safe_dump(...).strip()` — the document-end newline
        // is trimmed before the block is assembled.
        Ok(node) => Some(py_trim(&yaml_safe_dump_rt(&node)).to_string()),
        Err(_) => None,
    }
}

// ---------------------------------------------------------------------------
// YAML flow emitter — safe-Rust port of the pyyaml 6.0.3 Emitter restricted
// to safe_dump(default_flow_style=True, sort_keys=True) output.
// ---------------------------------------------------------------------------

/// `yaml.safe_dump(data, default_flow_style=True, sort_keys=True)` (plus the
/// document-end newline `write_indent` writes, stripped by callers anyway).
/// Over the plain `Value` shape (keys are strings; values carry no tags).
pub fn yaml_safe_dump_flow(value: &Value) -> String {
    yaml_safe_dump_rt(&rt_from_value(value))
}

/// The same dump over the round-trip node type: typed scalars, insertion-
/// ordered maps, the pyyaml `open_ended` stream-end `...` after a plain
/// root scalar and the `!!timestamp` tag handling.
pub fn yaml_safe_dump_rt(node: &RtNode) -> String {
    let mut em = Emitter::default();
    em.expect_node(node, true, false);
    // expect_document_end → write_indent(): newline after the root node.
    em.write_indent();
    if em.root_plain {
        // pyyaml `write_plain` at the document root sets `open_ended`; the
        // stream end then writes the explicit `...` document terminator.
        em.write_indicator("...", true, false, false);
        em.write_indent();
    }
    em.out
}

/// Value → round-trip node adapter (numbers keep their int/float kind;
/// keys become string scalars; huge ints beyond i64 stay strings).

/// Scalar style chosen by the emitter (`''` plain, `'` single, `"` double).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScalarStyle {
    Plain,
    Single,
    Double,
}

/// `ScalarAnalysis` — the flags the style chooser and writers consume.
struct ScalarAnalysis {
    empty: bool,
    multiline: bool,
    allow_flow_plain: bool,
    allow_block_plain: bool,
    allow_single_quoted: bool,
}

/// Emitter state (pyyaml fields that matter for flow-only emission).
struct Emitter {
    out: String,
    /// pyyaml `column` — count of characters written since the last break.
    column: usize,
    /// pyyaml `whitespace` — whether the last written char was whitespace.
    whitespace: bool,
    /// pyyaml `indention` — whether the line so far is pure indentation.
    indention: bool,
    indent: Option<usize>,
    indents: Vec<Option<usize>>,
    flow_level: usize,
    best_width: usize,
    best_indent: usize,
    /// pyyaml `open_ended` as produced by `write_plain` at the document
    /// root; the stream end then writes the explicit `...` terminator.
    root_plain: bool,
}

impl Default for Emitter {
    fn default() -> Self {
        Self {
            out: String::new(),
            column: 0,
            whitespace: true,
            indention: true,
            indent: None,
            indents: Vec::new(),
            flow_level: 0,
            best_width: 80,
            best_indent: 2,
            root_plain: false,
        }
    }
}

impl Emitter {
    fn write_indicator(&mut self, indicator: &str, need_whitespace: bool, whitespace: bool, indention: bool) {
        let data = if self.whitespace || !need_whitespace {
            indicator.to_string()
        } else {
            format!(" {}", indicator)
        };
        self.whitespace = whitespace;
        self.indention = self.indention && indention;
        self.column += data.chars().count();
        self.out.push_str(&data);
    }

    /// pyyaml `write_line_break(data)` — the break itself may be an emitted
    /// content character (the single-quoted writer re-emits non-break text
    /// through this path), and the whitespace/indention/column reset happens
    /// before the data is written for any `data`.
    fn write_line_break(&mut self, data: Option<char>) {
        self.whitespace = true;
        self.indention = true;
        self.column = 0;
        self.out.push(data.unwrap_or('\n'));
    }

    fn write_indent(&mut self) {
        let indent = self.indent.unwrap_or(0);
        if !self.indention || self.column > indent || (self.column == indent && !self.whitespace) {
            self.write_line_break(None);
        }
        if self.column < indent {
            self.whitespace = true;
            let pad = indent - self.column;
            for _ in 0..pad {
                self.out.push(' ');
            }
            self.column = indent;
        }
    }

    /// `increase_indent(flow=True)` (block style is unreachable here).
    fn increase_indent(&mut self) {
        self.indents.push(self.indent);
        self.indent = Some(self.indent.unwrap_or(0) + self.best_indent);
    }

    /// `expect_node` — dispatch a node; flow style only (block contexts are
    /// unreachable with `default_flow_style=True`). `root` marks the single
    /// root-node call (pyyaml `root_context`).
    fn expect_node(&mut self, node: &RtNode, root: bool, simple_key: bool) {
        match node {
            RtNode::Seq(items) => self.expect_flow_sequence(items),
            RtNode::Map(_) => self.expect_flow_mapping(node),
            RtNode::Scalar(scalar) => {
                self.increase_indent();
                self.process_scalar(scalar, root, simple_key);
                self.indent = self.indents.pop().flatten();
            }
        }
    }

    fn expect_flow_sequence(&mut self, items: &[RtNode]) {
        self.write_indicator("[", true, true, false);
        self.flow_level += 1;
        self.increase_indent();
        if items.is_empty() {
            self.indent = self.indents.pop().flatten();
            self.flow_level -= 1;
            self.write_indicator("]", false, false, false);
            return;
        }
        for (idx, item) in items.iter().enumerate() {
            if idx == 0 {
                if self.column > self.best_width {
                    self.write_indent();
                }
            } else {
                self.write_indicator(",", false, false, false);
                if self.column > self.best_width {
                    self.write_indent();
                }
            }
            self.expect_node(item, false, false);
        }
        self.indent = self.indents.pop().flatten();
        self.flow_level -= 1;
        self.write_indicator("]", false, false, false);
    }

    fn expect_flow_mapping(&mut self, node: &RtNode) {
        let map = match node {
            RtNode::Map(map) => map,
            _ => return,
        };
        self.write_indicator("{", true, true, false);
        self.flow_level += 1;
        self.increase_indent();
        let entries = sorted_mapping_entries(map);
        if entries.is_empty() {
            self.indent = self.indents.pop().flatten();
            self.flow_level -= 1;
            self.write_indicator("}", false, false, false);
            return;
        }
        for (idx, (key, val)) in entries.iter().enumerate() {
            if idx == 0 {
                if self.column > self.best_width {
                    self.write_indent();
                }
            } else {
                self.write_indicator(",", false, false, false);
                if self.column > self.best_width {
                    self.write_indent();
                }
            }
            if self.check_simple_key(key) {
                self.expect_node(&RtNode::Scalar(key.clone()), false, true);
                self.write_indicator(":", false, false, false);
            } else {
                self.write_indicator("?", true, false, false);
                self.expect_node(&RtNode::Scalar(key.clone()), false, false);
                if self.column > self.best_width {
                    self.write_indent();
                }
                self.write_indicator(":", true, false, false);
            }
            self.expect_node(val, false, false);
        }
        self.indent = self.indents.pop().flatten();
        self.flow_level -= 1;
        self.write_indicator("}", false, false, false);
    }

    /// `check_simple_key`: short non-empty non-multiline scalar — the
    /// prepared `!!str` tag contributes 5 to the length.
    fn check_simple_key(&self, key: &RtScalar) -> bool {
        let (text, _tag) = represent_scalar(key);
        let analysis = analyze_scalar(&text);
        5 + text.chars().count() < 128 && !analysis.empty && !analysis.multiline
    }

    fn process_scalar(&mut self, scalar: &RtScalar, root: bool, simple_key_context: bool) {
        let (text, tag) = represent_scalar(scalar);
        let analysis = analyze_scalar(&text);
        let implicit0 = tag == detected_tag(&text);
        // serializer.py `implicit[1]`: tag == the default scalar tag (str).
        let implicit1 = tag == "str";
        let style = choose_scalar_style(&analysis, implicit0, self.flow_level, simple_key_context);
        if !((style == ScalarStyle::Plain && implicit0) || implicit1) {
            self.write_indicator(tag_shorthand(tag), true, false, false);
        }
        let split = !simple_key_context;
        match style {
            ScalarStyle::Double => self.write_double_quoted(&text, split),
            ScalarStyle::Single => self.write_single_quoted(&text, split),
            ScalarStyle::Plain => {
                // pyyaml `write_plain` sets `open_ended` when root_context —
                // the stream end then writes the `...` terminator.
                if root {
                    self.root_plain = true;
                }
                self.write_plain(&text, split);
            }
        }
    }

    // -- scalar writers ------------------------------------------------------

    /// `write_plain` — with the width-80 fold at a single interior space.
    /// Line breaks never occur here: a scalar containing any break is not
    /// allowed plain (`analyze_scalar` disallows multiline plain scalars).
    fn write_plain(&mut self, text: &str, split: bool) {
        if text.is_empty() {
            return;
        }
        if !self.whitespace {
            self.out.push(' ');
            self.column += 1;
        }
        self.whitespace = false;
        self.indention = false;
        let chars: Vec<char> = text.chars().collect();
        let len = chars.len();
        let mut spaces = false;
        let mut start = 0usize;
        let mut end = 0usize;
        while end <= len {
            let ch = if end < len { Some(chars[end]) } else { None };
            if spaces {
                if ch.map(|c| c != ' ').unwrap_or(true) {
                    if start + 1 == end && self.column > self.best_width && split {
                        self.write_indent();
                        self.whitespace = false;
                        self.indention = false;
                    } else {
                        let data: String = chars[start..end].iter().collect();
                        self.column += data.chars().count();
                        self.out.push_str(&data);
                    }
                    start = end;
                }
            } else if ch.map(|c| c == ' ').unwrap_or(true) {
                if start < end {
                    let data: String = chars[start..end].iter().collect();
                    self.column += data.chars().count();
                    self.out.push_str(&data);
                    start = end;
                }
            }
            spaces = ch == Some(' ');
            end += 1;
        }
    }

    /// `write_single_quoted` — folds at single interior spaces, keeps line
    /// breaks (with the upstream double-break quirk for a lone `\n`).
    fn write_single_quoted(&mut self, text: &str, split: bool) {
        self.write_indicator("'", true, false, false);
        let chars: Vec<char> = text.chars().collect();
        let len = chars.len();
        let mut spaces = false;
        let mut breaks = false;
        let mut start = 0usize;
        let mut end = 0usize;
        while end <= len {
            let ch = if end < len { Some(chars[end]) } else { None };
            if spaces {
                if ch.map(|c| c != ' ').unwrap_or(true) {
                    if start + 1 == end
                        && self.column > self.best_width
                        && split
                        && start != 0
                        && end != len
                    {
                        self.write_indent();
                    } else {
                        let data: String = chars[start..end].iter().collect();
                        self.column += data.chars().count();
                        self.out.push_str(&data);
                    }
                    start = end;
                }
            } else if breaks {
                if ch.map(|c| !is_line_break(c)).unwrap_or(true) {
                    if chars[start] == '\n' {
                        self.write_line_break(None);
                    }
                    // pyyaml re-emits the span `text[start:end]` through
                    // write_line_break per character: breaks become line
                    // breaks, non-break characters are written verbatim
                    // (each still resetting the column/state).
                    for br in &chars[start..end] {
                        if *br == '\n' {
                            self.write_line_break(None);
                        } else {
                            self.write_line_break(Some(*br));
                        }
                    }
                    self.write_indent();
                    start = end;
                }
            } else if ch
                .map(|c| c == ' ' || is_line_break(c) || c == '\'')
                .unwrap_or(true)
            {
                if start < end {
                    let data: String = chars[start..end].iter().collect();
                    self.column += data.chars().count();
                    self.out.push_str(&data);
                    start = end;
                }
            }
            if ch == Some('\'') {
                self.out.push_str("''");
                self.column += 2;
                start = end + 1;
            }
            spaces = ch == Some(' ');
            breaks = ch.map(is_line_break).unwrap_or(false);
            end += 1;
        }
        self.write_indicator("'", false, false, false);
    }

    /// `write_double_quoted` — the exact escape table plus the backslash
    /// line-splitting for long strings.
    fn write_double_quoted(&mut self, text: &str, split: bool) {
        self.write_indicator("\"", true, false, false);
        let chars: Vec<char> = text.chars().collect();
        let len = chars.len();
        let mut start = 0usize;
        let mut end = 0usize;
        while end <= len {
            let ch = if end < len { Some(chars[end]) } else { None };
            let needs_escape = ch
                .map(|c| {
                    c == '"'
                        || c == '\\'
                        || is_line_break(c)
                        || c == '\u{FEFF}'
                        || !('\u{20}'..='\u{7E}').contains(&c)
                })
                // `ch is None` (end of text) still triggers the flush branch
                // that writes the remaining text[start:end] (pyyaml).
                .unwrap_or(true);
            if needs_escape {
                if start < end {
                    let data: String = chars[start..end].iter().collect();
                    self.column += data.chars().count();
                    self.out.push_str(&data);
                    start = end;
                }
                if let Some(c) = ch {
                    let data = escape_replacement(c);
                    self.column += data.chars().count();
                    self.out.push_str(&data);
                    start = end + 1;
                }
            }
            if 0 < end
                && end < len - 1
                && (ch == Some(' ') || start >= end)
                && (self.column as isize + (end as isize - start as isize)) > self.best_width as isize
                && split
            {
                // pyyaml: `data = text[start:end]+'\\'` — Python slicing is
                // empty when `start > end` (post-escape `start == end+1`),
                // so only the backslash-continuation is written. A Rust
                // `chars[start..end]` slice would PANIC here.
                let mut data: String = if start < end {
                    chars[start..end].iter().collect()
                } else {
                    String::new()
                };
                data.push('\\');
                if start < end {
                    start = end;
                }
                self.column += data.chars().count();
                self.out.push_str(&data);
                self.write_indent();
                self.whitespace = false;
                self.indention = false;
                if chars.get(start) == Some(&' ') {
                    self.out.push('\\');
                    self.column += 1;
                }
            }
            end += 1;
        }
        self.write_indicator("\"", false, false, false);
    }
}

fn is_line_break(c: char) -> bool {
    c == '\n' || c == '\u{85}' || c == '\u{2028}' || c == '\u{2029}'
}

/// pyyaml `ESCAPE_REPLACEMENTS` + the `\x`/`\u`/`\U` fallbacks.
fn escape_replacement(c: char) -> String {
    let cp = c as u32;
    let named: Option<&str> = match c {
        '\0' => Some("0"),
        '\u{07}' => Some("a"),
        '\u{08}' => Some("b"),
        '\t' => Some("t"),
        '\n' => Some("n"),
        '\u{0B}' => Some("v"),
        '\u{0C}' => Some("f"),
        '\r' => Some("r"),
        '\u{1B}' => Some("e"),
        '"' => Some("\""),
        '\\' => Some("\\"),
        '\u{85}' => Some("N"),
        '\u{A0}' => Some("_"),
        '\u{2028}' => Some("L"),
        '\u{2029}' => Some("P"),
        _ => None,
    };
    if let Some(body) = named {
        format!("\\{}", body)
    } else if cp <= 0xFF {
        format!("\\x{:02X}", cp)
    } else if cp <= 0xFFFF {
        format!("\\u{:04X}", cp)
    } else {
        format!("\\U{:08X}", cp)
    }
}

/// `choose_scalar_style` for the flow-only emitter (no canonical, no block
/// styles, represented style is always None).
fn choose_scalar_style(
    analysis: &ScalarAnalysis,
    implicit0: bool,
    flow_level: usize,
    simple_key_context: bool,
) -> ScalarStyle {
    if implicit0
        && !(simple_key_context && (analysis.empty || analysis.multiline))
        && (if flow_level > 0 {
            analysis.allow_flow_plain
        } else {
            analysis.allow_block_plain
        })
    {
        return ScalarStyle::Plain;
    }
    if analysis.allow_single_quoted && !(simple_key_context && analysis.multiline) {
        return ScalarStyle::Single;
    }
    ScalarStyle::Double
}

/// `analyze_scalar` (allow_unicode=False): which styles the scalar allows.
fn analyze_scalar(scalar: &str) -> ScalarAnalysis {
    if scalar.is_empty() {
        return ScalarAnalysis {
            empty: true,
            multiline: false,
            allow_flow_plain: false,
            allow_block_plain: true,
            allow_single_quoted: true,
        };
    }

    let chars: Vec<char> = scalar.chars().collect();
    let len = chars.len();
    let mut block_indicators = false;
    let mut flow_indicators = false;
    let mut line_breaks = false;
    let mut special_characters = false;
    let mut leading_space = false;
    let mut leading_break = false;
    let mut trailing_space = false;
    let mut trailing_break = false;
    let mut break_space = false;
    let mut space_break = false;

    // Check document indicators.
    if scalar.starts_with("---") || scalar.starts_with("...") {
        block_indicators = true;
        flow_indicators = true;
    }

    // The whitespace classification set used for indicator contexts
    // ('\0 \t\r\n\x85\u2028\u2029' in pyyaml).
    let is_ws = |c: char| matches!(c, '\0' | ' ' | '\t' | '\r' | '\n' | '\u{85}' | '\u{2028}' | '\u{2029}');

    for index in 0..len {
        let ch = chars[index];
        // followed_by_whitespace: char after this one (or end-of-scalar).
        let followed_by_whitespace = index + 1 >= len || is_ws(chars[index + 1]);

        // Check for indicators.
        if index == 0 {
            // Leading indicators are special characters.
            if matches!(
                ch,
                '#' | ',' | '[' | ']' | '{' | '}' | '&' | '*' | '!' | '|' | '>' | '\'' | '"' | '%' | '@' | '`'
            ) {
                flow_indicators = true;
                block_indicators = true;
            }
            if ch == '?' || ch == ':' {
                flow_indicators = true;
                if followed_by_whitespace {
                    block_indicators = true;
                }
            }
            if ch == '-' && followed_by_whitespace {
                flow_indicators = true;
                block_indicators = true;
            }
        } else {
            // Some indicators cannot appear within a scalar as well.
            if matches!(ch, ',' | '?' | '[' | ']' | '{' | '}') {
                flow_indicators = true;
            }
            if ch == ':' {
                flow_indicators = true;
                if followed_by_whitespace {
                    block_indicators = true;
                }
            }
            if ch == '#' && (index == 0 || is_ws(chars[index - 1])) {
                flow_indicators = true;
                block_indicators = true;
            }
        }

        // Check for line breaks, special, and unicode characters.
        if is_line_break(ch) {
            line_breaks = true;
        }
        if ch != '\n' && !('\u{20}'..='\u{7E}').contains(&ch) {
            special_characters = true;
        }

        // Detect important whitespace combinations.
        if ch == ' ' {
            if index == 0 {
                leading_space = true;
            }
            if index == len - 1 {
                trailing_space = true;
            }
            if index > 0 && is_line_break(chars[index - 1]) {
                break_space = true;
            }
        } else if is_line_break(ch) {
            if index == 0 {
                leading_break = true;
            }
            if index == len - 1 {
                trailing_break = true;
            }
            if index > 0 && chars[index - 1] == ' ' {
                space_break = true;
            }
        }
    }

    // Let's decide what styles are allowed.
    let mut allow_flow_plain = true;
    let mut allow_block_plain = true;
    let mut allow_single_quoted = true;

    // Leading and trailing whitespaces are bad for plain scalars.
    if leading_space || leading_break || trailing_space || trailing_break {
        allow_flow_plain = false;
        allow_block_plain = false;
    }
    // Spaces at the beginning of a new line are only acceptable for block
    // scalars.
    if break_space {
        allow_flow_plain = false;
        allow_block_plain = false;
        allow_single_quoted = false;
    }
    // Spaces followed by breaks, as well as special characters are only
    // allowed for double quoted scalars.
    if space_break || special_characters {
        allow_flow_plain = false;
        allow_block_plain = false;
        allow_single_quoted = false;
    }
    // Although the plain scalar writer supports breaks, multiline plain
    // scalars are never emitted.
    if line_breaks {
        allow_flow_plain = false;
        allow_block_plain = false;
    }
    // Flow indicators are forbidden for flow plain scalars.
    if flow_indicators {
        allow_flow_plain = false;
    }
    // Block indicators are forbidden for block plain scalars.
    if block_indicators {
        allow_block_plain = false;
    }

    ScalarAnalysis {
        empty: false,
        multiline: line_breaks,
        allow_flow_plain,
        allow_block_plain,
        allow_single_quoted,
    }
}

// ---------------------------------------------------------------------------
// Representers + implicit-tag resolver (pyyaml representer/resolver).
// ---------------------------------------------------------------------------

/// Represent a scalar: `(text, tag_kind)` per the safe representer.
fn represent_scalar(scalar: &RtScalar) -> (String, &'static str) {
    match scalar {
        RtScalar::Null => ("null".to_string(), "null"),
        RtScalar::Bool(b) => (if *b { "true" } else { "false" }.to_string(), "bool"),
        RtScalar::Int(i) => (i.to_string(), "int"),
        RtScalar::Float(f) => (represent_float(*f), "float"),
        RtScalar::Str(s) => (s.clone(), "str"),
        RtScalar::Ts(t) => (t.clone(), "timestamp"),
    }
}

/// Float repr for the round-trip parse layer (pyyaml `represent_float`).
pub(crate) fn py_yaml_float_repr(f: f64) -> String {
    represent_float(f)
}

/// pyyaml `prepare_tag`: the default-prefix shorthand for the resolver tags
/// (`tag:yaml.org,2002:` → `!!`). Only the timestamp tag can need the
/// explicit form in this dump (the other scalar tags stay implicit or are
/// the str default).
fn tag_shorthand(tag: &str) -> &'static str {
    match tag {
        "null" => "!!null",
        "bool" => "!!bool",
        "int" => "!!int",
        "float" => "!!float",
        "str" => "!!str",
        "timestamp" => "!!timestamp",
        _ => "!!str",
    }
}

/// Value → round-trip node adapter for the plain-`Value` dump entry point
/// (numbers keep their int/float kind; keys become string scalars; JSON
/// ints beyond i64 keep their text — unreachable from the round-trip
/// loader fixtures).
fn rt_from_value(value: &Value) -> RtNode {
    match value {
        Value::Null => RtNode::Scalar(RtScalar::Null),
        Value::Bool(b) => RtNode::Scalar(RtScalar::Bool(*b)),
        Value::Number(n) => match py_json::number_kind(n) {
            py_json::NumKind::Int => {
                let text = py_json::py_repr_number(n);
                match text.parse::<i64>() {
                    Ok(i) => RtNode::Scalar(RtScalar::Int(i)),
                    Err(_) => RtNode::Scalar(RtScalar::Str(text)),
                }
            }
            _ => RtNode::Scalar(RtScalar::Float(
                n.as_str().parse::<f64>().unwrap_or(f64::NAN),
            )),
        },
        Value::String(s) => RtNode::Scalar(RtScalar::Str(s.clone())),
        Value::Array(items) => RtNode::Seq(items.iter().map(rt_from_value).collect()),
        Value::Object(map) => RtNode::Map(
            map.iter()
                .map(|(k, v)| (RtScalar::Str(k.clone()), rt_from_value(v)))
                .collect(),
        ),
    }
}

/// pyyaml `represent_float`: `.nan`/`.inf`/`-.inf`, else `repr(data).lower()`
/// with the `.0` fix before a bare `e` mantissa.
fn represent_float(data: f64) -> String {
    if data.is_nan() {
        return ".nan".to_string();
    }
    if data == f64::INFINITY {
        return ".inf".to_string();
    }
    if data == f64::NEG_INFINITY {
        return "-.inf".to_string();
    }
    let mut value = py_json::py_repr_f64(data).to_lowercase();
    if !value.contains('.') && value.contains('e') {
        value = value.replacen('e', ".0e", 1);
    }
    value
}

/// Sorted `(key, value)` pairs — `sort_keys=True` semantics: pyyaml runs
/// `sorted(mapping.items())` and a TypeError (any incomparable key mix —
/// str vs int, null, timestamp) falls back to insertion order
/// (representer.py catches TypeError and passes).
fn sorted_mapping_entries(map: &[(RtScalar, RtNode)]) -> Vec<(RtScalar, RtNode)> {
    let mut pairs: Vec<(RtScalar, RtNode)> = map.to_vec();
    if pairs.is_empty() {
        return pairs;
    }
    let all_numeric = pairs.iter().all(|(k, _)| {
        matches!(k, RtScalar::Int(_) | RtScalar::Float(_) | RtScalar::Bool(_))
    });
    if all_numeric {
        // Python bool/int/float keys compare numerically (False < True,
        // 1 == 1.0 == True); a NaN key leaves no total order — insertion
        // order stays then (deterministic subset edge).
        let has_nan = pairs.iter().any(|(k, _)| matches!(k, RtScalar::Float(f) if f.is_nan()));
        if !has_nan {
            pairs.sort_by(|a, b| {
                let (x, y) = (a.0.py_num().unwrap_or(f64::NAN), b.0.py_num().unwrap_or(f64::NAN));
                x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal)
            });
        }
        return pairs;
    }
    let all_str = pairs.iter().all(|(k, _)| matches!(k, RtScalar::Str(_)));
    if all_str {
        // Codepoint order == UTF-8 byte order == Python `sorted` order.
        pairs.sort_by(|a, b| match (&a.0, &b.0) {
            (RtScalar::Str(x), RtScalar::Str(y)) => x.cmp(y),
            _ => std::cmp::Ordering::Equal,
        });
    }
    // Any other key mix is not sortable: insertion order stays.
    pairs
}

/// pyyaml resolver: the tag a plain scalar resolves to (`str` default).
/// Implements the implicit-resolver regexes of yaml/resolver.py 6.0.3.
fn detected_tag(text: &str) -> &'static str {
    if is_null_text(text) {
        return "null";
    }
    if is_bool_text(text) {
        return "bool";
    }
    if is_float_text(text) {
        return "float";
    }
    if is_int_text(text) {
        return "int";
    }
    if text == "<<" {
        return "merge";
    }
    if is_timestamp_text(text) {
        return "timestamp";
    }
    if text == "=" {
        return "value";
    }
    if matches!(text, "!" | "&" | "*") {
        return "yaml";
    }
    "str"
}

/// `^(?:~|null|Null|NULL|)$`.
fn is_null_text(v: &str) -> bool {
    matches!(v, "" | "~" | "null" | "Null" | "NULL")
}

/// `^(?:yes|Yes|YES|no|No|NO|true|True|TRUE|false|False|FALSE|on|On|ON|off|Off|OFF)$`.
fn is_bool_text(v: &str) -> bool {
    matches!(
        v,
        "yes" | "Yes" | "YES" | "no" | "No" | "NO" | "true" | "True" | "TRUE" | "false" | "False"
            | "FALSE" | "on" | "On" | "ON" | "off" | "Off" | "OFF"
    )
}

/// Float resolver regex alternatives (fullmatch semantics).
fn is_float_text(v: &str) -> bool {
    let (_neg, body) = split_sign(v);
    // [-+]?\.(?:inf|Inf|INF)   and   \.(?:nan|NaN|NAN)
    if matches!(body, ".inf" | ".Inf" | ".INF" | ".nan" | ".NaN" | ".NAN") {
        return true;
    }
    // A trailing exponent must be a valid `[eE][-+][0-9]+` for ANY float
    // alternative to match (fullmatch, and 'e' can appear nowhere else).
    let (mantissa, _exponent) = match split_exponent(body) {
        Some(pair) => pair,
        None => return false,
    };
    // [-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*  (sexagesimal float)
    if let Some((base, frac)) = split_at_last_dot(mantissa) {
        if is_sexagesimal_int_digits(base) && is_underscore_digits(frac) {
            return true;
        }
    }
    // [-+]?(?:[0-9][0-9_]*)\.[0-9_]*(...)?
    if let Some((int_part, frac_part)) = split_at_last_dot(mantissa) {
        if !int_part.is_empty()
            && is_underscore_digits(int_part)
            && int_part.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false)
            && is_underscore_digits(frac_part)
        {
            return true;
        }
    }
    // \.[0-9][0-9_]*(...)?
    if mantissa.len() > 1 && mantissa.starts_with('.') {
        let frac = &mantissa[1..];
        if frac.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false) && is_underscore_digits(frac) {
            return true;
        }
    }
    false
}

/// Int resolver regex alternatives (fullmatch semantics).
fn is_int_text(v: &str) -> bool {
    let (_neg, body) = split_sign(v);
    // [-+]?0b[0-1_]+
    if let Some(rest) = body.strip_prefix("0b") {
        if !rest.is_empty() && rest.chars().all(|c| c == '0' || c == '1' || c == '_') {
            return true;
        }
    }
    // [-+]?0x[0-9a-fA-F_]+
    if let Some(rest) = body.strip_prefix("0x") {
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_hexdigit() || c == '_') {
            return true;
        }
    }
    // [-+]?0[0-7_]+
    if body.len() > 1
        && body.starts_with('0')
        && body.chars().all(|c| ('0'..='7').contains(&c) || c == '_')
    {
        return true;
    }
    // [-+]?[1-9][0-9_]*(?::[0-5]?[0-9])+  (sexagesimal int)
    if is_sexagesimal_int_digits(body) {
        return true;
    }
    // [-+]?(?:0|[1-9][0-9_]*)
    if body == "0" {
        return true;
    }
    !body.is_empty()
        && body.chars().next().map(|c| c.is_ascii_digit() && c != '0').unwrap_or(false)
        && body.chars().all(|c| c.is_ascii_digit() || c == '_')
}

/// `[-+]?` sign split.
fn split_sign(v: &str) -> (bool, &str) {
    match v.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, v.strip_prefix('+').unwrap_or(v)),
    }
}

/// Sexagesimal int body: `[1-9][0-9_]*(:[0-5]?[0-9])+`.
fn is_sexagesimal_int_digits(body: &str) -> bool {
    let mut parts = body.split(':');
    let first = match parts.next() {
        Some(p) => p,
        None => return false,
    };
    if first.is_empty()
        || !first.chars().next().map(|c| c.is_ascii_digit() && c != '0').unwrap_or(false)
        || !first.chars().all(|c| c.is_ascii_digit() || c == '_')
    {
        return false;
    }
    let mut count = 0;
    for part in parts {
        count += 1;
        if part.is_empty() || part.len() > 2 || !part.chars().all(|c| c.is_ascii_digit()) {
            return false;
        }
        if part.len() == 2 && part.chars().next().map(|c| c > '5').unwrap_or(false) {
            return false;
        }
    }
    count > 0
}

/// Split `body` at the LAST '.' (single-dot requirement enforced by callers).
fn split_at_last_dot(body: &str) -> Option<(&str, &str)> {
    body.rfind('.').map(|i| (&body[..i], &body[i + 1..]))
}

/// Split off a trailing `[eE][-+][0-9]+` exponent. `None` when an `e`/`E`
/// appears without a valid exponent (the fullmatch then always fails).
fn split_exponent(body: &str) -> Option<(&str, &str)> {
    if let Some(pos) = body.rfind(['e', 'E']) {
        let exp = &body[pos + 1..];
        let valid = matches!(exp.chars().next(), Some('+') | Some('-'))
            && exp.len() > 1
            && exp[1..].chars().all(|c| c.is_ascii_digit());
        if valid {
            return Some((&body[..pos], exp));
        }
        return None;
    }
    Some((body, ""))
}

/// `[0-9_]*` (possibly empty; callers require non-empty digit starts).
fn is_underscore_digits(part: &str) -> bool {
    part.chars().all(|c| c.is_ascii_digit() || c == '_')
}

/// Timestamp resolver regex (date-only and full date-time alternatives).
fn is_timestamp_text(v: &str) -> bool {
    // [0-9]{4}-[0-9]{2}-[0-9]{2}
    let bytes: Vec<char> = v.chars().collect();
    if bytes.len() == 10
        && (0..4).all(|i| bytes[i].is_ascii_digit())
        && bytes[4] == '-'
        && (5..7).all(|i| bytes[i].is_ascii_digit())
        && bytes[7] == '-'
        && (8..10).all(|i| bytes[i].is_ascii_digit())
    {
        return true;
    }
    // Full date-time: date(-loose) (T|t|ws+) hh:mm:ss(.frac)? (tz)?
    is_timestamp_datetime(v)
}

/// The loose date-time alternative of the timestamp regex.
fn is_timestamp_datetime(v: &str) -> bool {
    let chars: Vec<char> = v.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    // [0-9]{4}
    if i + 4 > n || !(0..4).all(|k| chars[i + k].is_ascii_digit()) {
        return false;
    }
    i += 4;
    if i >= n || chars[i] != '-' {
        return false;
    }
    i += 1;
    // -[0-9]{1,2}
    let mut month_len = 0;
    while i + month_len < n && month_len < 2 && chars[i + month_len].is_ascii_digit() {
        month_len += 1;
    }
    if month_len == 0 {
        return false;
    }
    i += month_len;
    if i >= n || chars[i] != '-' {
        return false;
    }
    i += 1;
    // -[0-9]{1,2}
    let mut day_len = 0;
    while i + day_len < n && day_len < 2 && chars[i + day_len].is_ascii_digit() {
        day_len += 1;
    }
    if day_len == 0 {
        return false;
    }
    i += day_len;
    // (?:[Tt]|[ \t]+)
    if i >= n {
        return false;
    }
    if chars[i] == 'T' || chars[i] == 't' {
        i += 1;
    } else if chars[i] == ' ' || chars[i] == '\t' {
        while i < n && (chars[i] == ' ' || chars[i] == '\t') {
            i += 1;
        }
    } else {
        return false;
    }
    // [0-9]{1,2}:[0-9]{2}:[0-9]{2}
    let mut hour_len = 0;
    while i + hour_len < n && hour_len < 2 && chars[i + hour_len].is_ascii_digit() {
        hour_len += 1;
    }
    if hour_len == 0 {
        return false;
    }
    i += hour_len;
    if i >= n || chars[i] != ':' {
        return false;
    }
    i += 1;
    if i + 2 > n || !chars[i].is_ascii_digit() || !chars[i + 1].is_ascii_digit() {
        return false;
    }
    i += 2;
    if i >= n || chars[i] != ':' {
        return false;
    }
    i += 1;
    if i + 2 > n || !chars[i].is_ascii_digit() || !chars[i + 1].is_ascii_digit() {
        return false;
    }
    i += 2;
    // (?:\.[0-9]*)?
    if i < n && chars[i] == '.' {
        i += 1;
        while i < n && chars[i].is_ascii_digit() {
            i += 1;
        }
    }
    // (?:[ \t]*(?:Z|[-+][0-9]{1,2}(?::[0-9]{2})?))?
    let mut j = i;
    while j < n && (chars[j] == ' ' || chars[j] == '\t') {
        j += 1;
    }
    if j < n && (chars[j] == 'Z' || chars[j] == 'z') {
        return j + 1 == n;
    }
    if j < n && (chars[j] == '+' || chars[j] == '-') {
        j += 1;
        let mut off_len = 0;
        while j + off_len < n && off_len < 2 && chars[j + off_len].is_ascii_digit() {
            off_len += 1;
        }
        if off_len == 0 {
            return false;
        }
        j += off_len;
        if j < n && chars[j] == ':' {
            j += 1;
            if j + 2 > n || !chars[j].is_ascii_digit() || !chars[j + 1].is_ascii_digit() {
                return false;
            }
            j += 2;
        }
        return j == n;
    }
    i == n
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn dump(v: Value) -> String {
        yaml_safe_dump_flow(&v)
    }

    #[test]
    fn dump_scalars_and_collections_flow() {
        assert_eq!(dump(json!({"name": "x", "port": 3})), "{name: x, port: 3}\n");
        assert_eq!(dump(json!({"b": 1, "a": 2})), "{a: 2, b: 1}\n");
        assert_eq!(dump(json!({"nested": {"z": 1, "y": [1, 2]}})), "{nested: {y: [1, 2], z: 1}}\n");
        assert_eq!(dump(json!({"empty_map": {}, "empty_seq": []})), "{empty_map: {}, empty_seq: []}\n");
        assert_eq!(dump(json!({"num": 42, "f": 2.5, "t": true, "n": null})), "{f: 2.5, n: null, num: 42, t: true}\n");
        assert_eq!(dump(json!({"seq": ["a", 1, null, true]})), "{seq: [a, 1, null, true]}\n");
        assert_eq!(dump(json!({"deep": {"l1": [{"a": 1}, "s"]}})), "{deep: {l1: [{a: 1}, s]}}\n");
        assert_eq!(dump(json!({"nested3": {"a": {"b": {"c": {"d": 1}}}}})), "{nested3: {a: {b: {c: {d: 1}}}}}\n");
        assert_eq!(dump(json!({"seqseq": [[1, 2], [3, 4]]})), "{seqseq: [[1, 2], [3, 4]]}\n");
    }

    #[test]
    fn dump_wraps_flow_collections_at_width_80() {
        assert_eq!(
            dump(json!({"k": {"a1": "x", "a2": "y", "a3": "z", "a4": "w", "a5": "v", "a6": "u", "a7": "t", "a8": "s", "a9": "r", "a10": "q", "a11": "p", "a12": "o"}})),
            "{k: {a1: x, a10: q, a11: p, a12: o, a2: y, a3: z, a4: w, a5: v, a6: u, a7: t, a8: s,\n    a9: r}}\n"
        );
    }

    #[test]
    fn dump_folds_long_plain_scalars_at_spaces() {
        assert_eq!(
            dump(json!({"key": "word word2 word3 word4 word5 word6 word7 word8 word9 word10 word11 word12 word13 word14 word15 word16"})),
            "{key: word word2 word3 word4 word5 word6 word7 word8 word9 word10 word11 word12 word13\n    word14 word15 word16}\n"
        );
    }

    #[test]
    fn dump_plain_without_spaces_never_folds() {
        assert_eq!(
            dump(json!({"long": "q".repeat(100)})),
            format!("{{long: {}}}\n", "q".repeat(100))
        );
    }

    #[test]
    fn dump_single_quoted_multiline_keeps_upstream_double_break_quirk() {
        assert_eq!(dump(json!({"a": "hello\nworld"})), "{a: 'hello\n\n    world'}\n");
    }

    #[test]
    fn dump_complex_empty_key_uses_question_mark() {
        assert_eq!(dump(json!({"emptykey": {"": "v"}})), "{emptykey: {? '' : v}}\n");
    }

    #[test]
    fn dump_quotes_strings_that_resolve_to_other_tags() {
        assert_eq!(dump(json!({"s": "2001-01-01"})), "{s: '2001-01-01'}\n");
        assert_eq!(dump(json!({"s": "0x1F"})), "{s: '0x1F'}\n");
        assert_eq!(dump(json!({"s": "1_000"})), "{s: '1_000'}\n");
        assert_eq!(dump(json!({"s": "+5"})), "{s: '+5'}\n");
        assert_eq!(dump(json!({"s": ".5"})), "{s: '.5'}\n");
        assert_eq!(dump(json!({"s": "1:30"})), "{s: '1:30'}\n");
        assert_eq!(dump(json!({"s": "yes"})), "{s: 'yes'}\n");
        assert_eq!(dump(json!({"s": "123"})), "{s: '123'}\n");
        assert_eq!(dump(json!({"s": "null"})), "{s: 'null'}\n");
        assert_eq!(dump(json!({"s": ""})), "{s: ''}\n");
    }

    #[test]
    fn dump_plain_allows_indicator_safe_strings() {
        assert_eq!(dump(json!({"v": "\\", "w": "he said \"hi\"", "x": "it's"})), "{v: \\, w: he said \"hi\", x: it's}\n");
        assert_eq!(dump(json!({"s1": "hello world"})), "{s1: hello world}\n");
        assert_eq!(dump(json!({"s11": "-x", "s12": "x-y", "s17": "a,b"})), "{s11: -x, s12: x-y, s17: 'a,b'}\n");
    }

    #[test]
    fn dump_quotes_edge_whitespace_strings() {
        assert_eq!(dump(json!({"s8": "a #b", "s9": "a ", "s10": " a"})), "{s10: ' a', s8: 'a #b', s9: 'a '}\n");
    }

    #[test]
    fn dump_escapes_double_quoted_only_characters() {
        assert_eq!(dump(json!({"s": "a\tb"})), "{s: \"a\\tb\"}\n");
        assert_eq!(dump(json!({"s": "del\u{7f}"})), "{s: \"del\\x7F\"}\n");
        assert_eq!(dump(json!({"s": "nul\u{0}"})), "{s: \"nul\\0\"}\n");
        assert_eq!(dump(json!({"s": "\u{85}"})), "{s: \"\\N\"}\n");
        assert_eq!(dump(json!({"s": "\u{a0}"})), "{s: \"\\_\"}\n");
        assert_eq!(dump(json!({"uni": "\u{4f60}"})), "{uni: \"\\u4F60\"}\n");
        assert_eq!(dump(json!({"emoji": "\u{1F600}"})), "{emoji: \"\\U0001F600\"}\n");
    }

    #[test]
    fn dump_float_representation() {
        assert_eq!(dump(json!({"f1": 1.0})), "{f1: 1.0}\n");
        assert_eq!(dump(json!({"f2": 1e-7})), "{f2: 1.0e-07}\n");
        assert_eq!(dump(json!({"n7": 1e20})), "{n7: 1.0e+20}\n");
        assert_eq!(dump(json!({"n8": 0.1})), "{n8: 0.1}\n");
    }

    #[test]
    fn resolver_classification() {
        assert_eq!(detected_tag("hello"), "str");
        assert_eq!(detected_tag(""), "null");
        assert_eq!(detected_tag("~"), "null");
        assert_eq!(detected_tag("NULL"), "null");
        assert_eq!(detected_tag("yes"), "bool");
        assert_eq!(detected_tag("OFF"), "bool");
        assert_eq!(detected_tag("42"), "int");
        assert_eq!(detected_tag("-5"), "int");
        assert_eq!(detected_tag("0x1f"), "int");
        assert_eq!(detected_tag("017"), "int");
        assert_eq!(detected_tag("1:30"), "int");
        assert_eq!(detected_tag("2.5"), "float");
        assert_eq!(detected_tag(".5"), "float");
        assert_eq!(detected_tag("1.5e+3"), "float");
        assert_eq!(detected_tag("1.5e3"), "str");
        assert_eq!(detected_tag("1.2.3"), "str");
        assert_eq!(detected_tag("1.5e3x"), "str");
        assert_eq!(detected_tag("2001-01-01"), "timestamp");
        assert_eq!(detected_tag("2001-1-1T10:00:00"), "timestamp");
        assert_eq!(detected_tag("2001-01-01 10:00:00"), "timestamp");
        assert_eq!(detected_tag("2001-01-01T10:00:00.5+02:00"), "timestamp");
        assert_eq!(detected_tag("<<"), "merge");
        assert_eq!(detected_tag("="), "value");
        assert_eq!(detected_tag("*"), "yaml");
    }

    #[test]
    fn json_minify_uses_ensure_ascii_true() {
        let v = crate::config::json_loads_py("{\"uni\": \"h\u{e9}llo\", \"n\": 1}").expect("json");
        assert_eq!(py_json_dumps_ascii(&v), "{\"uni\":\"h\\u00e9llo\",\"n\":1}");
    }

    #[test]
    fn process_file_general_text_cleanup() {
        let (dir, tag) = temp_test_dir("dl-general");
        let path = format!("{}/a.txt", dir);
        std::fs::write(&path, "  hello  \n\n  world  \n").expect("write");
        let out = read_and_process_file(&path, "a.txt").expect("read");
        assert_eq!(out, "\nfollowing is test_data from a.txt\nhello\nworld\n");
        cleanup_test_dir(&tag);
    }

    #[test]
    fn process_file_json_minify() {
        let (dir, tag) = temp_test_dir("dl-json");
        let path = format!("{}/a.json", dir);
        std::fs::write(&path, "{\"b\": 2, \"a\": [1, 2]}").expect("write");
        let out = read_and_process_file(&path, "a.json").expect("read");
        // json.dumps keeps dict insertion order (no sort_keys).
        assert_eq!(out, "\nfollowing is test_data from a.json\n{\"b\":2,\"a\":[1,2]}\n");
        cleanup_test_dir(&tag);
    }

    #[test]
    fn process_file_json_invalid_falls_back_to_raw() {
        let (dir, tag) = temp_test_dir("dl-json-bad");
        let path = format!("{}/bad.json", dir);
        std::fs::write(&path, "not json {").expect("write");
        let out = read_and_process_file(&path, "bad.json").expect("read");
        assert_eq!(out, "\nfollowing is test_data from bad.json\nnot json {\n");
        cleanup_test_dir(&tag);
    }

    #[test]
    fn process_file_yaml_roundtrip_sorted_flow() {
        let (dir, tag) = temp_test_dir("dl-yaml");
        let path = format!("{}/a.yaml", dir);
        std::fs::write(&path, "port: 8080\nname: herc\n").expect("write");
        let out = read_and_process_file(&path, "a.yaml").expect("read");
        assert_eq!(out, "\nfollowing is test_data from a.yaml\n{name: herc, port: 8080}\n");
        cleanup_test_dir(&tag);
    }

    #[test]
    fn process_file_yaml_tab_fails_on_both_sides_falls_back_to_raw() {
        let (dir, tag) = temp_test_dir("dl-yaml-tab");
        let path = format!("{}/bad.yaml", dir);
        std::fs::write(&path, "key:\n\t- x").expect("write");
        let out = read_and_process_file(&path, "bad.yaml").expect("read");
        assert_eq!(out, "\nfollowing is test_data from bad.yaml\nkey:\n\t- x\n");
        cleanup_test_dir(&tag);
    }

    #[test]
    fn process_file_empty_content_yields_empty_block() {
        let (dir, tag) = temp_test_dir("dl-empty");
        let path = format!("{}/empty.txt", dir);
        std::fs::write(&path, "").expect("write");
        let out = read_and_process_file(&path, "empty.txt").expect("read");
        assert_eq!(out, "");
        cleanup_test_dir(&tag);
    }

    #[test]
    fn load_data_skips_non_text_and_tracks_helpers() {
        // Directory order is readdir order (not sorted), so the block order
        // is only asserted piecewise; the helper line is always last.
        let (dir, tag) = temp_test_dir("dl-load");
        std::fs::write(format!("{}/a.txt", dir), "x\n\ny").expect("write");
        std::fs::write(format!("{}/notes.md", dir), "skipped").expect("write");
        std::fs::write(format!("{}/z.json", dir), "{\"k\": [1, 2]}").expect("write");
        let out = load_data(&dir).expect("load");
        assert!(out.contains("\nfollowing is test_data from A_TXT\nx\ny\n"));
        assert!(out.contains("\nfollowing is test_data from Z_JSON\n{\"k\":[1,2]}\n"));
        assert!(!out.contains("notes.md"));
        assert_eq!(
            out.rsplit_once("helper_spec_file_paths: ").map(|(_, tail)| tail.to_string()),
            Some(format!("{}/z.json", dir))
        );
        cleanup_test_dir(&tag);
    }

    #[test]
    fn list_load_data_walks_recursively_in_os_walk_order() {
        let (dir, tag) = temp_test_dir("dl-list");
        std::fs::create_dir_all(format!("{}/sub", dir)).expect("mkdir");
        std::fs::write(format!("{}/a.txt", dir), "hello").expect("write");
        std::fs::write(format!("{}/sub/b.json", dir), "{\"n\": 1}").expect("write");
        let out = list_load_data(&dir).expect("list");
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].0, "a.txt");
        assert_eq!(out[0].1, "\nfollowing is test_data from a.txt\nhello\n");
        assert_eq!(out[1].0, "sub/b.json");
        assert_eq!(out[1].1, "\nfollowing is test_data from sub/b.json\n{\"n\":1}\n");
        cleanup_test_dir(&tag);
    }

    #[test]
    fn file_paths_filter_by_extension() {
        let (dir, tag) = temp_test_dir("dl-paths");
        std::fs::create_dir_all(format!("{}/sub", dir)).expect("mkdir");
        std::fs::write(format!("{}/a.txt", dir), "x").expect("write");
        std::fs::write(format!("{}/c.md", dir), "skip").expect("write");
        std::fs::write(format!("{}/d.yaml", dir), "a: 1").expect("write");
        std::fs::write(format!("{}/f.rft", dir), "rft").expect("write");
        std::fs::write(format!("{}/sub/e.txt", dir), "x").expect("write");
        let mut out = get_test_data_file_paths(&dir).expect("paths");
        out.sort();
        assert_eq!(
            out,
            vec![
                format!("{}/a.txt", dir),
                format!("{}/d.yaml", dir),
                format!("{}/f.rft", dir),
            ]
        );
        cleanup_test_dir(&tag);
    }

    #[test]
    fn missing_dir_yields_file_not_found() {
        let (dir, tag) = temp_test_dir("dl-missing");
        std::fs::remove_dir_all(&dir).expect("remove"); // ensure it does NOT exist
        let err = load_data(&dir).expect_err("missing dir raises");
        assert_eq!(err.class(), "FileNotFoundError");
        assert!(err.message().starts_with("[Errno 2] No such file or directory: '"));
        cleanup_test_dir(&tag);
    }

    #[test]
    fn listdir_on_file_yields_not_a_directory() {
        let (dir, tag) = temp_test_dir("dl-notdir");
        let file_path = format!("{}/plain.txt", dir);
        std::fs::write(&file_path, "x").expect("write");
        let err = load_data(&file_path).expect_err("listdir on file raises");
        assert_eq!(err.class(), "NotADirectoryError");
        assert!(err.message().starts_with("[Errno 20] Not a directory: '"));
        cleanup_test_dir(&tag);
    }

    /// Unique per-process/per-test scratch dir: `(dir, cleanup_tag)`.
    fn temp_test_dir(tag: &str) -> (String, String) {
        let base = format!("herc_mem_test_{}_{}", std::process::id(), tag);
        let dir = format!("{}/{}/{}", std::env::temp_dir().display(), base, tag);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir test dir");
        (dir, base)
    }

    fn cleanup_test_dir(base: &str) {
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join(base));
    }


    #[test]
    fn dump_double_quoted_split_after_escape_is_pyyaml_slicing() {
        let cjk: String = "\u{4f60}".repeat(15);
        let expected = format!(
            "{{k: \"{}\\\n    {}\"}}\n",
            "\\u4F60".repeat(13),
            "\\u4F60".repeat(2)
        );
        assert_eq!(dump(json!({"k": cjk})), expected);
        // The other trigger classes must not panic either.
        let emoji: String = "\u{1f600}".repeat(10);
        assert!(dump(json!({"k": emoji})).starts_with("{k: \""));
        let tabs = format!("k: {}", "\t".repeat(42));
        assert!(dump(json!({"k": tabs})).contains("\\\n"));
        // NBSP escapes as the 2-char `\_` — 42 of them cross best_width.
        let nbsp: String = "\u{a0}".repeat(42);
        assert!(dump(json!({"k": nbsp})).contains("\\\n"));
    }

    #[test]
    fn dump_root_plain_scalar_gets_document_terminator() {
        // pyyaml write_plain at the root sets open_ended; the stream end
        // writes the explicit `...` document terminator.
        assert_eq!(yaml_safe_dump_rt(&RtNode::Scalar(RtScalar::Null)), "null\n...\n");
        assert_eq!(yaml_safe_dump_rt(&RtNode::Scalar(RtScalar::Int(7))), "7\n...\n");
        assert_eq!(
            yaml_safe_dump_rt(&RtNode::Scalar(RtScalar::Str("quoted".to_string()))),
            "quoted\n...\n"
        );
        // Quoted roots and collections get none.
        assert_eq!(
            yaml_safe_dump_rt(&RtNode::Scalar(RtScalar::Str("007".to_string()))),
            "'007'\n"
        );
        assert_eq!(yaml_safe_dump_rt(&RtNode::Seq(vec![])), "[]\n");
        assert_eq!(yaml_safe_dump_rt(&RtNode::Map(vec![])), "{}\n");
    }

    #[test]
    fn dump_timestamp_writes_tag_when_not_plain() {
        // Dates serialize plain while datetimes emit an explicit single-quoted `!!timestamp` tag.
        let date = RtNode::Map(vec![(
            RtScalar::Str("k".to_string()),
            RtNode::Scalar(RtScalar::Ts("2001-01-01".to_string())),
        )]);
        assert_eq!(yaml_safe_dump_rt(&date), "{k: 2001-01-01}\n");
        let datetime = RtNode::Map(vec![(
            RtScalar::Str("k".to_string()),
            RtNode::Scalar(RtScalar::Ts("2001-01-01 10:00:00".to_string())),
        )]);
        assert_eq!(yaml_safe_dump_rt(&datetime), "{k: !!timestamp '2001-01-01 10:00:00'}\n");
    }

    #[test]
    fn dump_key_sort_matches_python_sortable_fallback() {
        // Comparable keys sort while incomparable mixed key types fall back to insertion order.
        let ints = RtNode::Map(vec![
            (RtScalar::Int(10), RtNode::Scalar(RtScalar::Str("a".to_string()))),
            (RtScalar::Int(2), RtNode::Scalar(RtScalar::Str("b".to_string()))),
        ]);
        assert_eq!(yaml_safe_dump_rt(&ints), "{2: b, 10: a}\n");
        let bools = RtNode::Map(vec![
            (RtScalar::Bool(true), RtNode::Scalar(RtScalar::Str("a".to_string()))),
            (RtScalar::Bool(false), RtNode::Scalar(RtScalar::Str("b".to_string()))),
        ]);
        assert_eq!(yaml_safe_dump_rt(&bools), "{false: b, true: a}\n");
        let mixed = RtNode::Map(vec![
            (RtScalar::Str("a".to_string()), RtNode::Scalar(RtScalar::Str("x".to_string()))),
            (RtScalar::Int(1), RtNode::Scalar(RtScalar::Str("y".to_string()))),
        ]);
        assert_eq!(yaml_safe_dump_rt(&mixed), "{a: x, 1: y}\n");
        let ts_key = RtNode::Map(vec![
            (RtScalar::Ts("2001-01-01".to_string()), RtNode::Scalar(RtScalar::Str("x".to_string()))),
            (RtScalar::Str("b".to_string()), RtNode::Scalar(RtScalar::Int(1))),
        ]);
        assert_eq!(yaml_safe_dump_rt(&ts_key), "{2001-01-01: x, b: 1}\n");
    }
}
