#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fmt;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

// Filesystems cap a single name at NAME_MAX (255 bytes). The sanitized stem is
// clamped so that even a "_<n>" dedupe suffix plus ".feature" stays within it.
pub const MAX_SCENARIO_FILENAME_STEM_LEN: usize = 200;

/// Domain error carrying the upstream exception class name (`OSError`,
/// `FileNotFoundError`, `UnicodeDecodeError`, ...).
#[derive(Debug, Clone)]
pub struct GherkinError {
    class: &'static str,
    message: String,
}

impl GherkinError {
    pub fn new(class: &'static str, message: impl Into<String>) -> Self {
        Self { class, message: message.into() }
    }

    pub fn class(&self) -> &'static str {
        self.class
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for GherkinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

impl std::error::Error for GherkinError {}

fn io_error_class(err: &std::io::Error) -> &'static str {
    match err.kind() {
        std::io::ErrorKind::NotFound => "FileNotFoundError",
        std::io::ErrorKind::PermissionDenied => "PermissionError",
        _ => "OSError",
    }
}

/// Read a file like upstream `open(..., encoding="utf-8-sig")`: one leading
/// UTF-8 BOM is stripped, the rest must be valid UTF-8.
fn read_utf8_sig(path: &str) -> Result<String, GherkinError> {
    let bytes = std::fs::read(path).map_err(|err| GherkinError::new(io_error_class(&err), format!("{}", err)))?;
    let payload: &[u8] = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) { &bytes[3..] } else { &bytes[..] };
    String::from_utf8(payload.to_vec())
        .map_err(|err| GherkinError::new("UnicodeDecodeError", format!("{}", err)))
}

/// `os.path.join(base, name)` (POSIX).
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

/// Character-index view of a string (Python `str` semantics) with a
/// byte-offset map for translating regex match spans.
struct CharDoc {
    chars: Vec<char>,
    byte_starts: Vec<usize>,
}

impl CharDoc {
    fn new(source: &str) -> Self {
        let mut chars = Vec::with_capacity(source.len());
        let mut byte_starts = Vec::with_capacity(source.len());
        for (byte_off, c) in source.char_indices() {
            byte_starts.push(byte_off);
            chars.push(c);
        }
        Self { chars, byte_starts }
    }

    fn len(&self) -> usize {
        self.chars.len()
    }

    /// Byte offset of character index `idx` (or `source.len()` at the end).
    fn byte_start(&self, idx: usize) -> usize {
        if idx >= self.byte_starts.len() {
            // One past the last character: end of the source string.
            return match self.byte_starts.last() {
                Some(last) => last + self.chars[self.chars.len() - 1].len_utf8(),
                None => 0,
            };
        }
        self.byte_starts[idx]
    }

    /// Translate a byte offset into a character index (rounds down to the
    /// character containing that byte).
    fn byte_to_char(&self, byte: usize) -> usize {
        match self.byte_starts.binary_search(&byte) {
            Ok(idx) => idx,
            Err(0) => 0,
            Err(j) => j - 1,
        }
    }

    /// `content[start:end]` on character indices (clamped like Python slices).
    fn slice(&self, start: usize, end: usize) -> String {
        let s = start.min(self.len());
        let e = end.min(self.len());
        String::from_iter(&self.chars[s..e.max(s)])
    }
}

/// `content.rfind("\n", start, end)` on character indices (-1 when absent).
fn rfind_newline(doc: &CharDoc, start: usize, end: usize) -> i64 {
    let end = end.min(doc.len());
    let mut i = end as i64 - 1;
    while i >= start as i64 {
        if doc.chars[i as usize] == '\n' {
            return i;
        }
        i -= 1;
    }
    -1
}

/// Return `(line_start, line_text)` for the line sitting above `offset`
/// (which is expected to be at a line start), or None when `offset` is at
/// the beginning of the content.
fn _line_above(doc: &CharDoc, offset: usize) -> Option<(usize, String)> {
    if offset == 0 || offset > doc.len() {
        return None;
    }
    if doc.chars[offset - 1] != '\n' {
        let line_start = (rfind_newline(doc, 0, offset) + 1).max(0) as usize;
        return Some((line_start, doc.slice(line_start, offset)));
    }
    let line_start = (rfind_newline(doc, 0, offset - 1) + 1).max(0) as usize;
    Some((line_start, doc.slice(line_start, offset - 1)))
}

/// Walk backwards from `offset` over consecutive lines that start with one of
/// `prefixes` (tag "@..."/comment "#..." lines), crossing blank lines only to
/// reach further prefixed lines. Returns the start offset of the topmost line
/// in the block, never crossing `limit`.
fn _leading_tag_block_start(doc: &CharDoc, offset: usize, limit: usize, prefixes: &[&str]) -> usize {
    let mut start = offset;
    while start > limit {
        let above = match _line_above(doc, start) {
            Some(above) => above,
            None => break,
        };
        if above.0 < limit {
            break;
        }
        if !prefixes.iter().any(|prefix| above.1.trim().starts_with(prefix)) {
            break;
        }
        start = above.0;
        // Absorb blank lines directly above the block so the block stays whole.
        while start > limit {
            let blank = match _line_above(doc, start) {
                Some(blank) => blank,
                None => break,
            };
            if blank.0 < limit || !blank.1.trim().is_empty() {
                break;
            }
            start = blank.0;
        }
    }
    start
}

/// Process-wide compiled regexes. The splitter executes per scenario, so
/// hoisted into a `OnceLock` with the previous graceful compile-failure
/// behavior preserved (`None` => caller degrades exactly as before).
struct HelperRegexes {
    /// `(?im)^[\t ]*rule[\t ]*:.*$` — Rule block detection.
    rule_block: Option<Regex>,
    /// `[^A-Za-z0-9._-]+` — scenario filename sanitizer.
    unsafe_chars: Option<Regex>,
    /// `\.{2,}` — dot-run collapse in sanitized filenames.
    dot_runs: Option<Regex>,
}

fn compile_helper_regex(pat: &str) -> Option<Regex> {
    match Regex::new(pat) {
        Ok(re) => Some(re),
        Err(err) => {
            crate::log_debug!("regex compile failed for {}: {}", pat, err);
            None
        }
    }
}

fn helper_regexes() -> &'static HelperRegexes {
    static RE: OnceLock<HelperRegexes> = OnceLock::new();
    RE.get_or_init(|| HelperRegexes {
        rule_block: compile_helper_regex(r"(?im)^[\t ]*rule[\t ]*:.*$"),
        unsafe_chars: compile_helper_regex(r"[^A-Za-z0-9._-]+"),
        dot_runs: compile_helper_regex(r"\.{2,}"),
    })
}

/// Return the start offset of the first `Rule:` block located inside
/// `content[gap_start:gap_end]` (including its own leading tag lines), or
/// None when the gap contains no Rule.
fn _rule_block_start(content: &str, doc: &CharDoc, gap_start: usize, gap_end: usize) -> Option<usize> {
    let rule_re = match helper_regexes().rule_block.as_ref() {
        Some(re) => re,
        None => return None,
    };
    let slice_start_byte = doc.byte_start(gap_start);
    let slice_end_byte = doc.byte_start(gap_end);
    let slice = &content[slice_start_byte..slice_end_byte];
    let matched = rule_re.find(slice)?;
    // Translate the byte offset inside the slice to a character offset.
    let rel_char = slice[..matched.start()].chars().count();
    Some(_leading_tag_block_start(doc, gap_start + rel_char, gap_start, &["@"]))
}

/// Reduces a scenario title to a safe single path-component filename stem.
///
/// Anything outside [A-Za-z0-9._-] (including "/" and "\\" path separators)
/// becomes "_", dot runs collapse so ".."/"." cannot survive as a traversal
/// reference, and leading/trailing dots are stripped. Returns "scenario" when
/// nothing safe remains.
/// Replace invalid filename characters consistently across surrogate markers and NULs.
fn py_json_marker_to_fffd(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == crate::utils::py_json::MARK {
            if chars.get(i + 1) == Some(&crate::utils::py_json::MARK) {
                out.push('\u{FFFD}');
                i += 2;
                continue;
            }
            if crate::utils::py_json::is_marker_at(&chars, i).is_some() {
                out.push('\u{FFFD}');
                i += 6;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

pub fn _sanitize_scenario_filename(scenario_title: &str) -> String {
    let compiled = helper_regexes();
    // Map lone-surrogate markers to U+FFFD before matching invalid filename characters.
    let title_owned;
    let scenario_title = if crate::utils::py_json::has_surrogate_mark(scenario_title) {
        title_owned = py_json_marker_to_fffd(scenario_title);
        title_owned.as_str()
    } else {
        scenario_title
    };
    let mut sanitized = match compiled.unsafe_chars.as_ref() {
        Some(re) => re.replace_all(scenario_title, "_").to_string(),
        None => scenario_title.to_string(),
    };
    if let Some(re) = compiled.dot_runs.as_ref() {
        sanitized = re.replace_all(&sanitized, "_").to_string();
    }
    let stripped = sanitized.trim_matches('.');
    if stripped.is_empty() {
        "scenario".to_string()
    } else {
        stripped.to_string()
    }
}

pub fn sanitize_scenario_filename(title: &str) -> String {
    _sanitize_scenario_filename(title)
}

struct ScenarioMatch {
    /// Character span of the whole match (group 0).
    start: usize,
    end: usize,
    /// Group 1 (the title text after the colon).
    group1: String,
    /// Whole match text (group 0).
    group0: String,
}

/// Splits a single BDD feature file into multiple feature files.
/// The script preserves the feature-level content that should be shared
/// across all scenario files.
///
/// * `input_file` — path to the input BDD feature file.
/// * `output_dir` — directory where the split feature files are saved.
/// * `dont_append_header` — when true, the Feature header is only added to
///   the first extracted scenario file.
///
/// Returns a JSON list of dicts `{feature, scenario, output_file}` (one per
/// scenario, in document order).
pub fn split_feature_file(input_file: &str, output_dir: &str, dont_append_header: bool) -> Result<Value, GherkinError> {
    std::fs::create_dir_all(output_dir)
        .map_err(|err| GherkinError::new(io_error_class(&err), format!("{}", err)))?;

    let res_opt_list = split_feature_file_inner(input_file, output_dir, dont_append_header)?;
    Ok(res_opt_list)
}

fn split_feature_file_inner(input_file: &str, output_dir: &str, dont_append_header: bool) -> Result<Value, GherkinError> {
    let content = read_utf8_sig(input_file)?;
    let doc = CharDoc::new(&content);

    let scenario_re = Regex::new(r"(?im)^\s*scenario(?:\s+outline)?\s*:\s*([^\n]*)")
        .map_err(|err| GherkinError::new("ValueError", format!("{}", err)))?;
    let mut matches: Vec<ScenarioMatch> = Vec::new();
    for caps in scenario_re.captures_iter(&content) {
        let whole = match caps.get(0) {
            Some(whole) => whole,
            None => continue,
        };
        let group1 = caps.get(1).map(|g| g.as_str().to_string()).unwrap_or_default();
        matches.push(ScenarioMatch {
            start: doc.byte_to_char(whole.start()),
            end: doc.byte_to_char(whole.end()),
            group1,
            group0: whole.as_str().to_string(),
        });
    }

    if matches.is_empty() {
        return Ok(Value::Array(Vec::new()));
    }

    // The header ends above the first scenario's own leading tag/comment block,
    // so those lines stay with the first scenario instead of being stamped onto
    // every generated file.
    let first_own_start = _leading_tag_block_start(&doc, matches[0].start, 0, &["@", "#"]);
    let feature_header = doc.slice(0, first_own_start).trim().to_string();

    let mut feature_name = "Feature".to_string();
    for line in feature_header.split('\n') {
        if let Some(pos) = line.find("Feature:") {
            let rest = &line[pos + "Feature:".len()..];
            let end = rest.find("Feature:").unwrap_or(rest.len());
            feature_name = rest[..end].trim().to_string();
            break;
        }
    }

    // Precompute each scenario's slice start: pulled back over the scenario's
    // own leading tag lines, and over an intervening Rule block (Rule line,
    // its tags and its Background) so rule-scoped setup travels with the
    // scenarios that follow it instead of lingering in the previous slice.
    let mut slice_starts: Vec<usize> = vec![first_own_start];
    let mut rule_prefix = String::new();
    let mut rule_headers: Vec<String> = vec![String::new()];
    for i in 1..matches.len() {
        let mut own_start = _leading_tag_block_start(&doc, matches[i].start, matches[i - 1].end, &["@"]);
        let mut rule_header = rule_prefix.clone();
        let rule_start = _rule_block_start(&content, &doc, matches[i - 1].end, matches[i].start);
        if let Some(rule_start) = rule_start {
            rule_prefix = doc.slice(rule_start, own_start).trim().to_string();
            own_start = own_start.min(rule_start);
            // This scenario's slice physically contains the Rule block already.
            rule_header = String::new();
        }
        slice_starts.push(own_start);
        rule_headers.push(rule_header);
    }

    let mut prev_comment_lines = String::new();

    // Deduplicate on the SAFE title: distinct raw titles can collapse to the
    // same file name (e.g. "logs in!" and "logs in?"), and without a suffix the
    // second file would silently overwrite the first.
    let mut already_visited_scenarios: HashMap<String, i64> = HashMap::new();
    let mut res_opt_list: Vec<Value> = Vec::new();

    for i in 0..matches.len() {
        let slice_end = if i + 1 < matches.len() { slice_starts[i + 1] } else { doc.len() };
        let mut scenario = doc.slice(slice_starts[i], slice_end).trim().to_string();
        let mut comment_lines = String::new();
        let mut comment_lines_li: Vec<String> = Vec::new();
        let mut skip_line = 1i32;
        let reversed_lines: Vec<&str> = scenario.split('\n').collect::<Vec<_>>().into_iter().rev().collect();
        for a_line in reversed_lines {
            let line = a_line.trim();
            if line.starts_with('#') {
                comment_lines = format!("{}\n{}", line, comment_lines);
                comment_lines_li.push(line.to_string());
            } else if skip_line == 0 {
                break;
            } else {
                skip_line -= 1;
            }
        }

        // Python: match.group(1).strip() or match.group(0).strip()
        let mut scenario_title = {
            let g1 = matches[i].group1.trim();
            if !g1.is_empty() {
                g1.to_string()
            } else {
                matches[i].group0.trim().to_string()
            }
        };
        // Clamp the stem: an over-long title would exceed NAME_MAX once the
        // ".feature" suffix is appended and abort the ENTIRE split. The dedupe
        // below keys on the clamped stem, so distinct over-long titles sharing
        // the prefix still get distinct "_<n>"-suffixed files.
        let safe_title_full = _sanitize_scenario_filename(&scenario_title);
        let safe_title: String = safe_title_full.chars().take(MAX_SCENARIO_FILENAME_STEM_LEN).collect();
        let mut scenario_filename = format!("{}.feature", safe_title);
        let mut output_file = path_join(output_dir, &scenario_filename);

        for comment_line in &comment_lines_li {
            scenario = scenario.replace(comment_line.as_str(), "");
        }

        let visited_count = *already_visited_scenarios.get(&safe_title).unwrap_or(&0);
        if visited_count > 0 {
            scenario_filename = format!("{}_{}.feature", safe_title, visited_count);
            scenario_title = format!("{} - {}", scenario_title, visited_count);
            output_file = path_join(output_dir, &scenario_filename);
        }
        let counter = already_visited_scenarios.entry(safe_title).or_insert(0);
        *counter += 1;

        let parts: Vec<&str> = if dont_append_header && i > 0 {
            vec![prev_comment_lines.as_str(), rule_headers[i].as_str(), scenario.as_str()]
        } else {
            vec![feature_header.as_str(), prev_comment_lines.as_str(), rule_headers[i].as_str(), scenario.as_str()]
        };
        let file_content = parts
            .iter()
            .filter(|part| !part.is_empty())
            .map(|part| part.to_string())
            .collect::<Vec<_>>()
            .join("\n\n");

        // Written as UTF-8 explicitly: scenario content may hold any Unicode.
        std::fs::write(&output_file, file_content)
            .map_err(|err| GherkinError::new(io_error_class(&err), format!("{}", err)))?;
        prev_comment_lines = comment_lines;

        res_opt_list.push(json!({
            "feature": feature_name.clone(),
            "scenario": scenario_title,
            "output_file": output_file,
        }));
    }

    Ok(Value::Array(res_opt_list))
}

/// Converts a feature file to a single line string where new lines are
/// replaced with ";next;". Any text starting from ";skip;" until the end of
/// that line is excluded from the output.
pub fn serialize_feature_file(file_path: &str) -> Result<String, GherkinError> {
    let feature_content = read_utf8_sig(file_path)?;

    // Process each line to remove text from ";skip;" to the end of the line.
    let mut processed_lines: Vec<&str> = Vec::new();
    for line in feature_content.split('\n') {
        match line.find(";skip;") {
            Some(skip_index) => processed_lines.push(&line[..skip_index]),
            None => processed_lines.push(line),
        }
    }

    // Join the processed lines back together and collapse repeated
    // whitespace/blank lines, then join with " ;next; ".
    let mut feature_content = processed_lines.join("\n");
    while feature_content.contains("  ") || feature_content.contains("\n\n") {
        feature_content = feature_content.replace("  ", " ");
        feature_content = feature_content.replace("\n\n", "\n");
    }
    Ok(feature_content.replace('\n', " ;next; "))
}

/// Processes a Gherkin feature file by splitting it into smaller parts,
/// reading the input/output paths from the global configuration singleton.
///
/// When `dont_append_header` is true, the Feature header is only added to the
/// first extracted scenario file.
pub fn process_feature_file(dont_append_header: bool) -> Result<Value, GherkinError> {
    let global = match crate::config::get_global_conf().lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let tmp_gherkin_path = global
        .get_tmp_gherkin_path()
        .map_err(|err| GherkinError::new(err.class(), err.message().to_string()))?;
    let input_gherkin_file_path = global
        .get_input_gherkin_file_path()
        .map_err(|err| GherkinError::new(err.class(), err.message().to_string()))?;
    drop(global);

    split_feature_file(&input_gherkin_file_path, &tmp_gherkin_path, dont_append_header)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_reduces_titles_to_safe_stems() {
        assert_eq!(_sanitize_scenario_filename("logs in!"), "logs_in_");
        assert_eq!(_sanitize_scenario_filename("a/b\\c"), "a_b_c");
        assert_eq!(_sanitize_scenario_filename("..evil.."), "_evil_");
        assert_eq!(_sanitize_scenario_filename("..."), "_");
        assert_eq!(_sanitize_scenario_filename("."), "scenario");
        assert_eq!(_sanitize_scenario_filename(""), "scenario");
        assert_eq!(_sanitize_scenario_filename("plain-name_1.2"), "plain-name_1.2");
    }

    #[test]
    fn line_above_walks_lines() {
        let doc = CharDoc::new("alpha\nbeta\ngamma");
        // offset 12 is mid-"gamma" (previous char not a newline)
        let above = _line_above(&doc, 12).unwrap();
        assert_eq!(above.0, 11);
        assert_eq!(above.1, "g");
        // offset 11 (start of "gamma"): above is "beta"
        let above = _line_above(&doc, 11).unwrap();
        assert_eq!(above.0, 6);
        assert_eq!(above.1, "beta");
        // offset 6 (start of "beta"): above is "alpha"
        let above = _line_above(&doc, 6).unwrap();
        assert_eq!(above.0, 0);
        assert_eq!(above.1, "alpha");
        // offset 0 -> None
        assert!(_line_above(&doc, 0).is_none());
        // offset at end of content: previous char not a newline
        let above = _line_above(&doc, 16).unwrap();
        assert_eq!(above.0, 11);
        assert_eq!(above.1, "gamma");
    }

    #[test]
    fn split_feature_file_dedupes_colliding_safe_names() {
        let dir = std::env::temp_dir().join(format!("herc_gh1_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("auth.feature");
        std::fs::write(
            &input,
            "Feature: Auth\n\n  Scenario: User logs in!\n    Given the login page is open\n\n  Scenario: User logs in?\n    Given the login page is open again\n",
        )
        .unwrap();
        let out_dir = dir.join("gherkin_files");

        let res = split_feature_file(input.to_str().unwrap(), out_dir.to_str().unwrap(), false).unwrap();
        let list = res.as_array().unwrap();
        assert_eq!(list.len(), 2);
        let names: Vec<String> = list
            .iter()
            .map(|item| {
                std::path::Path::new(item.get("output_file").and_then(|v| v.as_str()).unwrap_or(""))
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default()
            })
            .collect();
        assert!(names.contains(&"User_logs_in_.feature".to_string()));
        assert!(names.contains(&"User_logs_in__1.feature".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn split_feature_file_missing_input_is_os_error() {
        let err = split_feature_file("/nonexistent/herc/nope.feature", "/tmp/herc_gh_out", false)
            .expect_err("must fail");
        assert_eq!(err.class(), "FileNotFoundError");
    }

    #[test]
    fn serialize_feature_file_skips_and_collapses() {
        let dir = std::env::temp_dir().join(format!("herc_gh2_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("s.feature");
        std::fs::write(&input, "Feature: X\n  Given a step ;skip; internal\n  Then ok\n\n\n  And more").unwrap();
        let out = serialize_feature_file(input.to_str().unwrap()).unwrap();
        assert_eq!(out, "Feature: X ;next;  Given a step  ;next;  Then ok ;next;  And more");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_lone_surrogate_marker_is_one_exotic_char() {
        let title = crate::utils::py_json::surrogateescape_decode(b"\xff invalid utf8 byte");
        assert_eq!(sanitize_scenario_filename(&title), "_invalid_utf8_byte");
        // Marker runs and adjacency: consecutive non-allowed chars form ONE
        // run → one `_`, exactly like re.sub over the real Python str.
        let run = crate::utils::py_json::surrogateescape_decode(b"\xff\xfe a");
        assert_eq!(sanitize_scenario_filename(&run), "_a");
        // Marker-free titles are untouched.
        assert_eq!(sanitize_scenario_filename("Scenario A-1.test"), "Scenario_A-1.test");
    }
}
