#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/intelligence/prd_parser.py` — the PURE parsing
//! layers only.
//!
//! Ported 1:1 (pure string/JSON logic, no network, no archives):
//! - `strip_code_fences`, `parse_json_array`, `parse_json_object` (defensive
//!   LLM-JSON extraction with the balanced-segment scanner, the char-budget /
//!   candidate caps and the trailing-comma + single-quote repair passes),
//! - `_decode_entities` / `strip_html_tags` (window-bounded script/style and
//!   comment block removal, tag stripping, entity decoding, whitespace
//!   normalization via Python `splitlines`),
//! - `chunk_text` (paragraph-aware chunking with the overlap tail),
//! - `_fallback_project_name`, `_token_set`, `_token_set_jaccard`,
//!   `_dedupe_requirements` (exact + fuzzy title dedupe used by the PRD build).
//!
//! Scope notes (network, archive, and live-LLM dependencies live in higher layers):
//! - Document binary extraction (URL fetch via `httpx`, PDF via `pypdf`,
//!   DOCX via `unstructured`/`zipfile`) and `check_prd_document` are out of module scope.
//! - Async LLM orchestration (`build_normalized_prd`, `_extract_requirements_from_chunk`,
//!   `_summarize_prd`) accepts an injected LLM client at higher layers.
//!
//! JSON-parser deviations (documented, both are strictly *more* strict than
//! Python): `serde_json` rejects bare `NaN`/`Infinity` literals and arbitrary
//! precision integers that `json.loads` accepts; both surface through the
//! same ValueError repair/failure path.

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::{Captures, Regex};
use serde_json::{Map, Value};

use crate::intelligence::normalized_prd::PRDRequirement;
use crate::intelligence::pycompat;
use crate::intelligence::HerculesError;

const _HTML_ENTITY_RE: &str = r"&(#\d+|#x[0-9a-fA-F]+|[a-zA-Z]+);";
const _LAZY_SCAN_WINDOW: usize = 100_000; // max chars searched for a block closer after an opener
const _SCRIPT_STYLE_OPEN_RE: &str = r"(?i)<(script|style)\b";
const _SCRIPT_CLOSE_RE: &str = r"(?i)</script>";
const _STYLE_CLOSE_RE: &str = r"(?i)</style>";
const _HTML_COMMENT_OPEN_RE: &str = r"<!--";
const _HTML_COMMENT_CLOSE_RE: &str = r"-->";
const _TAG_RE: &str = r"<[^>]+>";
const _MARKDOWN_HEADING_RE: &str = r"(?m)^\s*#{1,6}\s+(.+?)\s*$";
const _TRAILING_COMMA_RE: &str = r",\s*([}\]])";
const _SINGLE_QUOTED_STRING_RE: &str = r"'([^'\\]*(?:\\.[^'\\]*)*)'";
const _PARAGRAPH_SPLIT_RE: &str = r"\n\s*\n";
const _TITLE_TOKEN_RE: &str = r"[a-z0-9]+";
const _CODE_FENCE_LANG_RE: &str = r"```[a-zA-Z0-9_-]*";

const _BASIC_ENTITIES: [(&str, &str); 6] =
    [("amp", "&"), ("lt", "<"), ("gt", ">"), ("quot", "\""), ("apos", "'"), ("nbsp", " ")];

// Bounds for the balanced-segment scan in `_iter_balanced_segments`: without
// them a text full of unclosed openers (e.g. "[" * 11000) makes every
// candidate rescan forward to the end, which is quadratic. Tripping either
// bound simply stops yielding, sending the caller down the existing
// "could not parse" ValueError path.
const _JSON_SCAN_CHAR_BUDGET: i64 = 2_000_000;
const _JSON_SCAN_MAX_CANDIDATES: usize = 64;

/// Version stamped into every NormalizedPRD's `source_metadata["version"]`
/// (upstream `NORMALIZED_PRD_VERSION`).
pub const NORMALIZED_PRD_VERSION: &str = "1";

/// Near-identical title merge threshold for the fuzzy dedupe pass.
const _FUZZY_DEDUPE_THRESHOLD: f64 = 0.85;

struct ParserRegexes {
    html_entity: Option<Regex>,
    script_style_open: Option<Regex>,
    script_close: Option<Regex>,
    style_close: Option<Regex>,
    comment_open: Option<Regex>,
    comment_close: Option<Regex>,
    tag: Option<Regex>,
    markdown_heading: Option<Regex>,
    trailing_comma: Option<Regex>,
    single_quoted_string: Option<Regex>,
    paragraph_split: Option<Regex>,
    title_token: Option<Regex>,
    code_fence_lang: Option<Regex>,
}

fn compile(pat: &str) -> Option<Regex> {
    match Regex::new(pat) {
        Ok(re) => Some(re),
        Err(err) => {
            crate::log_debug!("regex compile failed for {}: {}", pat, err);
            None
        }
    }
}

fn regexes() -> &'static ParserRegexes {
    static RE: OnceLock<ParserRegexes> = OnceLock::new();
    RE.get_or_init(|| ParserRegexes {
        html_entity: compile(_HTML_ENTITY_RE),
        script_style_open: compile(_SCRIPT_STYLE_OPEN_RE),
        script_close: compile(_SCRIPT_CLOSE_RE),
        style_close: compile(_STYLE_CLOSE_RE),
        comment_open: compile(_HTML_COMMENT_OPEN_RE),
        comment_close: compile(_HTML_COMMENT_CLOSE_RE),
        tag: compile(_TAG_RE),
        markdown_heading: compile(_MARKDOWN_HEADING_RE),
        trailing_comma: compile(_TRAILING_COMMA_RE),
        single_quoted_string: compile(_SINGLE_QUOTED_STRING_RE),
        paragraph_split: compile(_PARAGRAPH_SPLIT_RE),
        title_token: compile(_TITLE_TOKEN_RE),
        code_fence_lang: compile(_CODE_FENCE_LANG_RE),
    })
}

/// Port of `strip_code_fences`: strip markdown code fences (```json ... ```)
/// from an LLM response.
pub fn strip_code_fences(text: &str) -> String {
    let mut cleaned = pycompat::py_trim(text).to_string();
    if cleaned.contains("```") {
        if let Some(re) = &regexes().code_fence_lang {
            cleaned = re.replace_all(&cleaned, "").to_string();
        }
        cleaned = cleaned.replace("```", "");
        cleaned = pycompat::py_trim(&cleaned).to_string();
    }
    cleaned
}

/// Port of `_iter_balanced_segments`: yield every balanced
/// `open_char ... close_char` segment (string-aware), bounded by the char
/// budget and candidate cap so pathological inputs fail fast.
fn _iter_balanced_segments(text: &str, open_char: char, close_char: char) -> Vec<String> {
    let text_length = pycompat::py_char_len(text);
    let chars: Vec<char> = text.chars().collect();
    let mut budget = _JSON_SCAN_CHAR_BUDGET;
    let mut candidates: usize = 0;
    let mut out: Vec<String> = Vec::new();

    for start in 0..text_length {
        if chars[start] != open_char {
            continue;
        }
        if candidates >= _JSON_SCAN_MAX_CANDIDATES || budget <= 0 {
            return out;
        }
        let mut depth: i64 = 0;
        let mut in_string = false;
        let mut escaped = false;
        let mut closed = false;
        for index in start..text_length {
            let c = chars[index];
            if in_string {
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    in_string = false;
                }
                continue;
            }
            if c == '"' {
                in_string = true;
            } else if c == open_char {
                depth += 1;
            } else if c == close_char {
                depth -= 1;
                if depth == 0 {
                    budget -= (index - start + 1) as i64;
                    candidates += 1;
                    out.push(chars[start..=index].iter().collect());
                    closed = true;
                    break;
                }
            }
        }
        if !closed {
            // Opener never closed: the inner loop ran to the end of the text.
            budget -= (text_length - start) as i64;
            candidates += 1;
        }
    }
    out
}

/// Port of `_repair_json_segments`: best-effort repairs of common LLM JSON
/// mistakes, least invasive first (trailing commas before single-quote
/// rewrite, which also hits apostrophes inside valid double-quoted strings).
fn _repair_json_segments(segment: &str) -> Vec<String> {
    let without_trailing_commas = match &regexes().trailing_comma {
        Some(re) => re.replace_all(segment, "$1").to_string(),
        None => segment.to_string(),
    };
    let quotes_rewritten = match &regexes().single_quoted_string {
        Some(re) => re
            .replace_all(&without_trailing_commas, |caps: &Captures| {
                pycompat::py_json_dumps_str(&caps[1])
            })
            .to_string(),
        None => without_trailing_commas.clone(),
    };
    let mut repairs: Vec<String> = Vec::new();
    for candidate in [without_trailing_commas, quotes_rewritten] {
        if candidate != segment && !repairs.contains(&candidate) {
            repairs.push(candidate);
        }
    }
    repairs
}

#[derive(Clone, Copy, PartialEq)]
enum ExpectedType {
    Array,
    Object,
}

impl ExpectedType {
    fn name(self) -> &'static str {
        match self {
            ExpectedType::Array => "array",
            ExpectedType::Object => "object",
        }
    }
    fn matches(self, v: &Value) -> bool {
        match self {
            ExpectedType::Array => v.is_array(),
            ExpectedType::Object => v.is_object(),
        }
    }
}

/// Port of `_parse_typed_segment`: parse the first candidate balanced segment
/// that yields `expected`. Tries every candidate strictly first, then a
/// tolerant repair pass, before giving up.
fn _parse_typed_segment(
    cleaned: &str,
    open_char: char,
    close_char: char,
    expected: ExpectedType,
    context: &str,
) -> Result<Value, HerculesError> {
    let expected_name = expected.name();
    let segments = _iter_balanced_segments(cleaned, open_char, close_char);
    if segments.is_empty() {
        return Err(HerculesError::value_error(format!(
            "{}: no JSON {} found in response: {}",
            context,
            expected_name,
            pycompat::py_repr_str(&pycompat::py_slice_chars(cleaned, 0, 200))
        )));
    }

    let mut last_error: Option<String> = None;
    for segment in &segments {
        match crate::utils::py_json::parse(segment) {
            Ok(parsed) => {
                if expected.matches(&parsed) {
                    return Ok(parsed);
                }
            }
            // RecursionError analog: a balanced but absurdly deep segment.
            Err(exc) => {
                last_error = Some(exc.to_string());
                continue;
            }
        }
    }

    for segment in &segments {
        for repaired in _repair_json_segments(segment) {
            if let Ok(parsed) = crate::utils::py_json::parse(&repaired) {
                if expected.matches(&parsed) {
                    return Ok(parsed);
                }
            }
        }
    }

    if let Some(err) = last_error {
        return Err(HerculesError::value_error(format!(
            "{}: response contains an invalid JSON {}: {}",
            context, expected_name, err
        )));
    }
    Err(HerculesError::value_error(format!(
        "{}: expected a JSON {}, but no candidate segment had the expected type",
        context, expected_name
    )))
}

/// Port of `parse_json_array`: defensively parse a JSON array out of an LLM
/// response. Strips code fences, then tries every balanced `[...]` segment
/// (skipping bracketed prose before the real array) until one parses as a
/// list; falls back to a tolerant repair for trailing commas and single
/// quotes. Raises `ValueError` when no valid array is found.
pub fn parse_json_array(content: &str, context: &str) -> Result<Vec<Value>, HerculesError> {
    let cleaned = strip_code_fences(content);
    let parsed = _parse_typed_segment(&cleaned, '[', ']', ExpectedType::Array, context)?;
    Ok(parsed.as_array().cloned().unwrap_or_default())
}

/// Port of `parse_json_object`: defensively parse a JSON object out of an LLM
/// response (see `parse_json_array`).
pub fn parse_json_object(content: &str, context: &str) -> Result<Map<String, Value>, HerculesError> {
    let cleaned = strip_code_fences(content);
    let parsed = _parse_typed_segment(&cleaned, '{', '}', ExpectedType::Object, context)?;
    Ok(parsed.as_object().cloned().unwrap_or_default())
}

/// Port of `_decode_entities`: replace the common HTML entities; leave
/// unknown entities untouched.
fn _decode_entities(text: &str) -> String {
    let re = match &regexes().html_entity {
        Some(re) => re,
        None => return text.to_string(),
    };
    re.replace_all(text, |caps: &Captures| {
        let entity = &caps[1];
        for (name, replacement) in _BASIC_ENTITIES {
            if entity == name {
                return replacement.to_string();
            }
        }
        if let Some(rest) = entity.strip_prefix('#') {
            // Upstream checks entity[1] in ("x", "X"); the regex only ever
            // yields a lowercase 'x' here, but the check is ported as-is.
            let code = if rest.starts_with('x') || rest.starts_with('X') {
                u32::from_str_radix(&rest[1..], 16).ok()
            } else {
                rest.parse::<u32>().ok()
            };
            if let Some(code) = code {
                if code > 0x10FFFF {
                    // chr() would raise ValueError: keep the original text.
                    return caps[0].to_string();
                }
                if let Some(ch) = char::from_u32(code) {
                    return ch.to_string();
                }
                // Lone surrogates cannot live in a Rust string (Python keeps
                // them internally); map to the replacement character.
                return "\u{FFFD}".to_string();
            }
            return caps[0].to_string();
        }
        caps[0].to_string()
    })
    .to_string()
}

/// Character-index bookkeeping for the window-bounded regex searches (Python
/// `re.search(text, pos, endpos)` counts characters; Rust regex counts bytes).
struct CharMap {
    offsets: Vec<usize>, // offsets[i] = byte offset of char i; len = chars + 1
}

impl CharMap {
    fn build(text: &str) -> CharMap {
        let mut offsets = Vec::with_capacity(text.len() + 1);
        for (byte_idx, _) in text.char_indices() {
            offsets.push(byte_idx);
        }
        offsets.push(text.len());
        CharMap { offsets }
    }
    fn char_to_byte(&self, i: usize) -> usize {
        self.offsets[i.min(self.offsets.len() - 1)]
    }
    fn byte_to_char(&self, b: usize) -> usize {
        match self.offsets.binary_search(&b) {
            Ok(i) => i,
            Err(ins) => ins.saturating_sub(1),
        }
    }
}

fn find_from(re: &Regex, text: &str, map: &CharMap, from_char: usize) -> Option<(usize, usize)> {
    if from_char >= map.offsets.len() - 1 {
        return None;
    }
    let from_byte = map.char_to_byte(from_char);
    re.find(&text[from_byte..]).map(|m| {
        (
            map.byte_to_char(from_byte + m.start()),
            map.byte_to_char(from_byte + m.end()),
        )
    })
}

fn find_bounded(
    re: &Regex,
    text: &str,
    map: &CharMap,
    from_char: usize,
    to_char: usize,
) -> Option<(usize, usize)> {
    if from_char >= to_char || from_char >= map.offsets.len() - 1 {
        return None;
    }
    let from_byte = map.char_to_byte(from_char);
    let to_byte = map.char_to_byte(to_char);
    if from_byte >= to_byte {
        return None;
    }
    re.find(&text[from_byte..to_byte]).map(|m| {
        (
            map.byte_to_char(from_byte + m.start()),
            map.byte_to_char(from_byte + m.end()),
        )
    })
}

/// Port of `_remove_matched_blocks`: remove `opener ... closer` blocks using a
/// window-bounded closer search (a lazy `opener.*?closer` removal capped at
/// `_LAZY_SCAN_WINDOW` chars, so runs of unclosed openers cannot trigger
/// quadratic regex backtracking). An opener whose closer is not found within
/// the window is left in place (stripped later as a plain tag).
fn _remove_matched_blocks(text: &str, opener: &Option<Regex>, closer: &Option<Regex>) -> String {
    let (Some(opener_re), Some(closer_re)) = (opener, closer) else {
        return text.to_string();
    };
    let map = CharMap::build(text);
    let text_length = map.offsets.len() - 1;
    let mut parts: Vec<String> = Vec::new();
    let mut write_position = 0usize;
    let mut scan_position = 0usize;
    // Positions below this index were already searched and hold no closer, so
    // later openers can start their closer search here instead of rescanning.
    let mut closer_floor = 0usize;
    loop {
        let Some((o_start, o_end)) = find_from(opener_re, text, &map, scan_position) else {
            break;
        };
        let search_from = o_end.max(closer_floor);
        let search_to = (o_end + _LAZY_SCAN_WINDOW).min(text_length);
        match find_bounded(closer_re, text, &map, search_from, search_to) {
            None => {
                scan_position = o_end;
                closer_floor = o_end + _LAZY_SCAN_WINDOW;
                continue;
            }
            Some((_c_start, c_end)) => {
                // Replace the whole block with a single space, exactly like
                // the previous lazy-regex `re.sub(" ", ...)` did.
                parts.push(format!("{} ", pycompat::py_slice_chars(text, write_position, o_start)));
                write_position = c_end;
                scan_position = c_end;
                closer_floor = c_end;
            }
        }
    }
    parts.push(pycompat::py_slice_chars(text, write_position, text_length));
    parts.join("")
}

/// Port of `strip_html_tags`: naively strip tags from an HTML document and
/// normalize whitespace.
pub fn strip_html_tags(html: &str) -> String {
    let re = regexes();
    // The script/style closer depends on the opener match ("script" vs
    // "style"), so a dedicated pass with the same window-bounded algorithm
    // resolves the closer per opener (upstream's `close_re_for` callback).
    let without_scripts = remove_script_style_blocks(html);
    let without_comments = _remove_matched_blocks(&without_scripts, &re.comment_open, &re.comment_close);
    let block_breaks = without_comments
        .replace("</p>", "\n\n")
        .replace("<br>", "\n")
        .replace("<br/>", "\n")
        .replace("<br />", "\n");
    let text = match &re.tag {
        Some(tag_re) => tag_re.replace_all(&block_breaks, " ").to_string(),
        None => block_breaks,
    };
    let text = _decode_entities(&text);
    let lines: Vec<String> = pycompat::py_splitlines(&text)
        .into_iter()
        .map(|line| pycompat::py_join_ws(&line))
        .filter(|line| !line.is_empty())
        .collect();
    pycompat::py_trim(&lines.join("\n\n")).to_string()
}

/// Script/style block removal (upstream passes a closer lookup keyed by the
/// opener's captured tag name).
fn remove_script_style_blocks(html: &str) -> String {
    let re = regexes();
    let (Some(opener_re), Some(script_close), Some(style_close)) =
        (re.script_style_open.clone(), re.script_close.clone(), re.style_close.clone())
    else {
        return html.to_string();
    };
    let map = CharMap::build(html);
    let text_length = map.offsets.len() - 1;
    let mut parts: Vec<String> = Vec::new();
    let mut write_position = 0usize;
    let mut scan_position = 0usize;
    let mut closer_floor = 0usize;
    loop {
        let Some((o_start, o_end)) = find_from(&opener_re, html, &map, scan_position) else {
            break;
        };
        let tag_name = {
            let start = map.char_to_byte(o_start);
            let end = map.char_to_byte(o_end);
            opener_re
                .captures(&html[start..end])
                .and_then(|c| c.get(1))
                .map(|g| g.as_str().to_lowercase())
                .unwrap_or_default()
        };
        let closer_re = if tag_name == "style" { &style_close } else { &script_close };
        let search_from = o_end.max(closer_floor);
        let search_to = (o_end + _LAZY_SCAN_WINDOW).min(text_length);
        match find_bounded(closer_re, html, &map, search_from, search_to) {
            None => {
                scan_position = o_end;
                closer_floor = o_end + _LAZY_SCAN_WINDOW;
                continue;
            }
            Some((_c_start, c_end)) => {
                parts.push(format!("{} ", pycompat::py_slice_chars(html, write_position, o_start)));
                write_position = c_end;
                scan_position = c_end;
                closer_floor = c_end;
            }
        }
    }
    parts.push(pycompat::py_slice_chars(html, write_position, text_length));
    parts.join("")
}

/// Port of `chunk_text`: split `text` into paragraph-aware chunks of at most
/// `max_chars` characters, each new chunk starting with an `overlap`-char
/// tail of the previous one. (`max_chars`/`overlap` are typed integers here,
/// so the upstream non-integer ValueError is unreachable by construction.)
pub fn chunk_text(text: &str, max_chars: i64, overlap: i64) -> Result<Vec<String>, HerculesError> {
    if max_chars <= 0 {
        return Err(HerculesError::value_error("max_chars must be a positive integer"));
    }
    let overlap = overlap.clamp(0, max_chars / 2);

    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let paragraphs: Vec<String> = match &regexes().paragraph_split {
        Some(re) => re
            .split(&normalized)
            .map(pycompat::py_trim)
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect(),
        None => vec![pycompat::py_trim(&normalized).to_string()]
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect(),
    };

    let mut pieces: Vec<String> = Vec::new();
    for paragraph in &paragraphs {
        if pycompat::py_char_len(paragraph) as i64 <= max_chars {
            pieces.push(paragraph.clone());
            continue;
        }
        let lines: Vec<&str> = paragraph
            .split('\n')
            .map(pycompat::py_trim)
            .filter(|l| !l.is_empty())
            .collect();
        for line in lines {
            let line_len = pycompat::py_char_len(line) as i64;
            if line_len <= max_chars {
                pieces.push(line.to_string());
            } else {
                // Hard-split with built-in overlap (step < max_chars) so
                // boundary text appears in both pieces.
                let step = (max_chars - overlap).max(1);
                let mut i: i64 = 0;
                while i < line_len {
                    pieces.push(pycompat::py_slice_chars(line, i as usize, (i + max_chars) as usize));
                    i += step;
                }
            }
        }
    }

    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();
    for piece in &pieces {
        let mut candidate = if current.is_empty() {
            piece.clone()
        } else {
            format!("{}\n\n{}", current, piece)
        };
        if pycompat::py_char_len(&candidate) as i64 <= max_chars {
            current = candidate;
            continue;
        }
        if !current.is_empty() {
            chunks.push(current.clone());
            let allowed = max_chars - pycompat::py_char_len(piece) as i64 - 2;
            let mut tail = if overlap > 0 && allowed > 0 {
                last_chars(&current, overlap as usize)
            } else {
                String::new()
            };
            if !tail.is_empty() && pycompat::py_char_len(&tail) as i64 > allowed {
                tail = last_chars(&tail, allowed.max(0) as usize);
            }
            current = tail;
            candidate = if current.is_empty() {
                piece.clone()
            } else {
                format!("{}\n\n{}", current, piece)
            };
        }
        current = candidate;
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    Ok(chunks)
}

fn last_chars(s: &str, n: usize) -> String {
    let len = pycompat::py_char_len(s);
    if n == 0 || len == 0 {
        return String::new();
    }
    let start = len.saturating_sub(n);
    pycompat::py_slice_chars(s, start, len)
}

/// Port of `_fallback_project_name`: derive a project name from the first
/// markdown heading, else the file name. (Upstream-private helper exposed
/// here so the pure extraction layer stays fully reachable.)
pub fn _fallback_project_name(text: &str, source: &str) -> String {
    if let Some(re) = &regexes().markdown_heading {
        if let Some(caps) = re.captures(text) {
            if let Some(group) = caps.get(1) {
                return pycompat::py_slice_chars(pycompat::py_trim(group.as_str()), 0, 120);
            }
        }
    }
    let trimmed_source = source.trim_end_matches('/');
    let stem = pycompat::py_splitext_stem(pycompat::py_basename(trimmed_source));
    let stem = pycompat::py_trim(stem);
    if stem.is_empty() {
        "Unnamed Project".to_string()
    } else {
        stem.to_string()
    }
}

/// Port of `_token_set`: casefolded alphanumeric token set of `text`; `&` is
/// folded to "and" first (titles use both interchangeably). (Upstream-private
/// helper exposed for API completeness.)
pub fn _token_set(text: &str) -> HashSet<String> {
    let folded = pycompat::py_casefold(text).replace("&", " and ");
    match &regexes().title_token {
        Some(re) => re.find_iter(&folded).map(|m| m.as_str().to_string()).collect(),
        None => HashSet::new(),
    }
}

/// Port of `_token_set_jaccard`: Jaccard similarity of two token sets; 0.0
/// when either side is empty. (Upstream-private helper exposed for API
/// completeness.)
pub fn _token_set_jaccard(left: &HashSet<String>, right: &HashSet<String>) -> f64 {
    if left.is_empty() || right.is_empty() {
        return 0.0;
    }
    let intersection = left.intersection(right).count();
    let union = left.union(right).count();
    intersection as f64 / union as f64
}

/// Port of `_dedupe_requirements`: drop duplicate requirements, merging unique
/// acceptance criteria into the kept one. Two greedy, order-preserving
/// passes: exact (casefolded, whitespace-normalized title equality) and fuzzy
/// (token-set Jaccard >= 0.85 between casefolded titles). (Upstream-private
/// helper exposed for API completeness.)
pub fn _dedupe_requirements(requirements: Vec<PRDRequirement>) -> Vec<PRDRequirement> {
    let mut deduped: Vec<PRDRequirement> = Vec::new();
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for requirement in requirements {
        let key = pycompat::py_casefold(&pycompat::py_join_ws(&requirement.title));
        match seen.get(&key) {
            None => {
                seen.insert(key, deduped.len());
                deduped.push(requirement);
            }
            Some(&index) => {
                let existing = &mut deduped[index];
                for criterion in requirement.acceptance_criteria {
                    if !existing.acceptance_criteria.contains(&criterion) {
                        existing.acceptance_criteria.push(criterion);
                    }
                }
            }
        }
    }

    let mut kept: Vec<(HashSet<String>, PRDRequirement)> = Vec::new();
    for requirement in deduped {
        let tokens = _token_set(&requirement.title);
        let match_index = kept
            .iter()
            .position(|(candidate_tokens, _)| _token_set_jaccard(&tokens, candidate_tokens) >= _FUZZY_DEDUPE_THRESHOLD);
        match match_index {
            None => kept.push((tokens, requirement)),
            Some(index) => {
                let existing = &mut kept[index].1;
                for criterion in requirement.acceptance_criteria {
                    if !existing.acceptance_criteria.contains(&criterion) {
                        existing.acceptance_criteria.push(criterion);
                    }
                }
            }
        }
    }
    kept.into_iter().map(|(_, requirement)| requirement).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_parse_json_array_fences_prose_and_repairs() {
        // Fenced array with prose.
        let a = parse_json_array("Here: ```json\n[{\"a\": 1}]\n```", "LLM response").unwrap();
        assert_eq!(a, vec![json!({"a": 1})]);

        // Bracketed prose before the real array is skipped.
        let b = parse_json_array("As noted [see 1], requirements: [{\"b\": 2}]", "ctx").unwrap();
        assert_eq!(b, vec![json!({"b": 2})]);

        // Trailing commas repaired.
        let c = parse_json_array("[{\"x\": 1}, ]", "ctx").unwrap();
        assert_eq!(c.len(), 1);

        // Single-quoted strings repaired (ensure_ascii escaping applies).
        let d = parse_json_array("[{'k': 'v'}]", "ctx").unwrap();
        assert_eq!(d, vec![json!({"k": "v"})]);

        // No array at all -> ValueError with the truncated repr.
        let err = parse_json_array("plain text only", "ctx").unwrap_err();
        assert_eq!(err.class(), "ValueError");
        assert!(err.message().contains("no JSON array found"));

        // An object-only response: no balanced [] segment -> no JSON array.
        let err2 = parse_json_array("{\"not\": \"an array\"}", "ctx").unwrap_err();
        assert!(err2.message().contains("no JSON array found"));

        // Invalid JSON inside a balanced segment -> repair path -> error.
        let err3 = parse_json_array("[{broken}]", "ctx").unwrap_err();
        assert!(err3.message().contains("invalid JSON array"));
    }

    #[test]
    fn test_parse_json_object() {
        let o = parse_json_object("Sure: {\"a\": {\"b\": 1}} done", "ctx").unwrap();
        assert_eq!(o.get("a").and_then(|v| v.get("b")), Some(&json!(1)));
        // No balanced {} segment -> no JSON object found.
        let err = parse_json_object("[1, 2]", "ctx").unwrap_err();
        assert!(err.message().contains("no JSON object found"));
    }

    #[test]
    fn test_decode_entities() {
        assert_eq!(_decode_entities("a &amp; b &lt;x&gt; &quot;q&quot; &apos;p&apos; &nbsp;"), "a & b <x> \"q\" 'p'  ");
        // "#X42" is not matched by the entity regex (only lowercase x) and stays.
        assert_eq!(_decode_entities("&#65;&#x41;&#X42-no;"), "AA&#X42-no;");
        // Out-of-range codepoint keeps the original text (chr() ValueError).
        assert_eq!(_decode_entities("&#1114112;"), "&#1114112;");
        // Named entity outside the basic set is untouched.
        assert_eq!(_decode_entities("&copy; &bogus;"), "&copy; &bogus;");
    }

    #[test]
    fn test_strip_html_tags() {
        let text = strip_html_tags("<p>Hello&nbsp;<b>World</b></p><br/><p>Second</p>");
        assert_eq!(text, "Hello World\n\nSecond");
        // The whole script block (including tag-like text inside it) is removed.
        let text2 = strip_html_tags("<div><script>var a = '</div>';</script><p>A</p></div>");
        assert_eq!(text2, "A");
        // Unclosed script opener is left in place, then stripped as a plain
        // tag; its CONTENT stays as text (upstream behavior).
        let text3 = strip_html_tags("<p>ok</p><script>never ends");
        assert_eq!(text3, "ok\n\nnever ends");
        // Huge run of unclosed openers must not stall (bounded closer scan).
        let pathological = format!("{}<p>tail</p>", "<script>".repeat(10000));
        let text4 = strip_html_tags(&pathological);
        assert!(text4.contains("tail"));
    }

    #[test]
    fn test_chunk_text_paragraphs_overlap_and_errors() {
        let chunks = chunk_text("para one\n\npara two", 10, 4).unwrap();
        assert_eq!(chunks, vec!["para one", "para two"]);

        // Oversized paragraph hard-splits with overlap steps (step = 10-5 = 5):
        // windows 0..10, 5..15, 10..20, 15..25 and the 20..25 tail; each piece
        // becomes its own chunk, the last with a truncated 3-char overlap tail.
        let long = "x".repeat(25);
        let chunks2 = chunk_text(&long, 10, 5).unwrap();
        assert_eq!(chunks2.len(), 5);
        assert!(chunks2.iter().all(|c| c.chars().count() == 10));
        assert_eq!(chunks2[4], "xxx\n\nxxxxx");

        // Chunk assembly with overlap tail across paragraphs:
        // allowed = 15 - 9 - 2 = 4 -> a 4-char "aaaa" tail opens the next chunk.
        let text = format!("{}\n\n{}", "a".repeat(9), "b".repeat(9));
        let chunks3 = chunk_text(&text, 15, 4).unwrap();
        assert_eq!(chunks3.len(), 2);
        assert_eq!(chunks3[0], "a".repeat(9));
        assert_eq!(chunks3[1], format!("aaaa\n\n{}", "b".repeat(9)));

        assert_eq!(chunk_text("x", 0, 0).unwrap_err().class(), "ValueError");
        assert!(chunk_text("x", -3, 0).unwrap_err().message().contains("positive integer"));
        let c = chunk_text("12345678", 6, 99).unwrap();
        assert_eq!(c, vec!["123456", "45678", "78\n\n78"]);
    }

    #[test]
    fn test_fallback_project_name_and_dedupe() {
        assert_eq!(_fallback_project_name("# My PRD\n\ntext", "/tmp/file.md"), "My PRD");
        assert_eq!(_fallback_project_name("no headings", "/tmp/file.md"), "file");
        assert_eq!(_fallback_project_name("", "/tmp/.hidden.md"), ".hidden");
        assert_eq!(_fallback_project_name("", "/"), "Unnamed Project");
        // Heading is truncated to 120 chars.
        let long_title = format!("# {}\n", "t".repeat(200));
        assert_eq!(_fallback_project_name(&long_title, "x").chars().count(), 120);

        let mk = |title: &str, criteria: &[&str]| PRDRequirement {
            id: "TEMP".into(),
            title: title.into(),
            description: "".into(),
            acceptance_criteria: criteria.iter().map(|s| s.to_string()).collect(),
            source: "".into(),
        };
        let deduped = _dedupe_requirements(vec![
            mk("User login", &["c1"]),
            mk("user   login", &["c2"]), // exact pass (whitespace + casefold)
            mk("User login with email & password", &["c3"]),
            mk("User login with email and password", &["c4"]), // fuzzy pass
            mk("Logout", &["c5"]),
        ]);
        assert_eq!(deduped.len(), 3);
        assert_eq!(deduped[0].acceptance_criteria, vec!["c1", "c2"]);
        assert_eq!(deduped[1].acceptance_criteria, vec!["c3", "c4"]);
        assert_eq!(deduped[2].title, "Logout");

        // Empty either side -> 0.0 similarity.
        assert_eq!(_token_set_jaccard(&HashSet::new(), &_token_set("a")), 0.0);
    }

    #[test]
    fn test_iter_balanced_segments_bounds() {
        // Multiple leading brackets produce candidates; the first parses.
        let segs = _iter_balanced_segments("junk [x] then [1, 2] end", '[', ']');
        assert_eq!(segs, vec!["[x]", "[1, 2]"]);

        // Strings with brackets/escapes are string-aware (only `"` toggles
        // string mode, so the `]` inside single quotes still closes).
        let segs2 = _iter_balanced_segments("[ \"a]b\\\"c\" , ']' ]", '[', ']');
        // Segment ends at the `]` inside the single quotes (only `"` toggles
        // string mode): content is `[ "a]b\"c" , ']`.
        assert_eq!(segs2, vec!["[ \"a]b\\\"c\" , ']"]);

        // Budget bound: many unclosed openers stop yielding eventually.
        let pathological = "[".repeat(50000);
        let segs3 = _iter_balanced_segments(&pathological, '[', ']');
        assert!(segs3.is_empty());
    }
}
