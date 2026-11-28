
use super::{dom, need, parse_json, py_join, ScriptError, ScriptResult};
use serde_json::{Map, Value};

// ---------------------------------------------------------------------------
// minimal ElementTree-compatible XML layer (fixture subset: no namespaces,
// no processing instructions beyond the declaration, no CDATA)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Element {
    pub tag: String,
    pub attrs: Vec<(String, String)>,
    pub text: String,
    pub tail: String,
    pub children: Vec<Element>,
}

impl Element {
    fn get(&self, key: &str) -> Option<&str> {
        self.attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }
    fn iter_tag<'a>(&'a self, tag: &'a str, out: &mut Vec<&'a Element>) {
        for child in &self.children {
            if child.tag == tag {
                out.push(child);
            }
            child.iter_tag(tag, out);
        }
    }
}

fn xml_err(msg: impl Into<String>) -> ScriptError {
    dom("GateCannotJudge", msg)
}

struct XmlParser<'a> {
    chars: Vec<char>,
    pos: usize,
    _src: &'a str,
}

impl<'a> XmlParser<'a> {
    fn new(src: &'a str) -> Self {
        Self { chars: src.chars().collect(), pos: 0, _src: src }
    }
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }
    fn starts_with(&self, s: &str) -> bool {
        let mut i = self.pos;
        for c in s.chars() {
            if self.chars.get(i).copied() != Some(c) {
                return false;
            }
            i += 1;
        }
        true
    }
    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(c) if c.is_whitespace()) {
            self.pos += 1;
        }
    }
    fn expect(&mut self, s: &str) -> Result<(), ()> {
        if self.starts_with(s) {
            self.pos += s.chars().count();
            Ok(())
        } else {
            Err(())
        }
    }
    fn read_name(&mut self) -> Result<String, ()> {
        let start = self.pos;
        while let Some(c) = self.peek() {
            if c.is_whitespace() || "=/<>".contains(c) {
                break;
            }
            self.pos += 1;
        }
        if self.pos == start {
            return Err(());
        }
        Ok(self.chars[start..self.pos].iter().collect())
    }
    fn parse(&mut self) -> Result<Element, ()> {
        let mut text_buf = String::new();
        loop {
            match self.peek() {
                None => return Err(()),
                Some('<') => {
                    if self.starts_with("<?") {
                        self.skip_to_pi_end()?;
                        continue;
                    }
                    if self.starts_with("<!--") {
                        self.skip_to_comment_end()?;
                        continue;
                    }
                    if self.starts_with("</") {
                        // closing tag: consume and return the element with its text
                        self.pos += 2;
                        let _name = self.read_name()?;
                        self.skip_ws();
                        self.expect(">")?;
                        let elem = Element {
                            tag: String::new(),
                            attrs: Vec::new(),
                            text: std::mem::take(&mut text_buf),
                            tail: String::new(),
                            children: Vec::new(),
                        };
                        return Ok(elem);
                    }
                    // open tag
                    self.pos += 1;
                    let tag = self.read_name()?;
                    let mut attrs = Vec::new();
                    loop {
                        self.skip_ws();
                        match self.peek() {
                            Some('/') => {
                                self.pos += 1;
                                self.expect(">")?;
                                let elem = Element {
                                    tag,
                                    attrs,
                                    text: std::mem::take(&mut text_buf),
                                    tail: String::new(),
                                    children: Vec::new(),
                                };
                                return Ok(elem);
                            }
                            Some('>') => {
                                self.pos += 1;
                                break;
                            }
                            Some(_) => {
                                let key = self.read_name()?;
                                self.skip_ws();
                                self.expect("=")?;
                                self.skip_ws();
                                let quote = self.peek().ok_or(())?;
                                if quote != '"' && quote != '\'' {
                                    return Err(());
                                }
                                self.pos += 1;
                                let mut value = String::new();
                                loop {
                                    match self.peek() {
                                        None => return Err(()),
                                        Some(c) if c == quote => {
                                            self.pos += 1;
                                            break;
                                        }
                                        Some('&') => value.push_str(&self.read_entity()?),
                                        Some(c) => {
                                            value.push(c);
                                            self.pos += 1;
                                        }
                                    }
                                }
                                attrs.push((key, value));
                            }
                            None => return Err(()),
                        }
                    }
                    // children
                    let mut children = Vec::new();
                    let mut child_text = String::new();
                    loop {
                        match self.peek() {
                            None => return Err(()),
                            Some('<') if self.starts_with("</") => {
                                self.pos += 2;
                                let close_name = self.read_name()?;
                                if close_name != tag {
                                    return Err(());
                                }
                                self.skip_ws();
                                self.expect(">")?;
                                let elem = Element {
                                    tag,
                                    attrs,
                                    text: std::mem::take(&mut child_text),
                                    tail: String::new(),
                                    children,
                                };
                                return Ok(elem);
                            }
                            Some('<') if self.starts_with("<?") => {
                                self.skip_to_pi_end()?;
                            }
                            Some('<') if self.starts_with("<!--") => {
                                self.skip_to_comment_end()?;
                            }
                            Some('<') => {
                                let mut child = self.parse_element()?;
                                // everything after the child up to the next '<' is its tail
                                let mut tail = String::new();
                                while let Some(c) = self.peek() {
                                    if c == '<' {
                                        break;
                                    }
                                    if c == '&' {
                                        tail.push_str(&self.read_entity()?);
                                    } else {
                                        tail.push(c);
                                        self.pos += 1;
                                    }
                                }
                                child.tail = tail;
                                children.push(child);
                            }
                            Some('&') => child_text.push_str(&self.read_entity()?),
                            Some(c) => {
                                child_text.push(c);
                                self.pos += 1;
                            }
                        }
                    }
                }
                Some('&') => text_buf.push_str(&self.read_entity()?),
                Some(c) => {
                    text_buf.push(c);
                    self.pos += 1;
                }
            }
        }
    }
    /// Parse one XML element recursively.
    fn parse_element(&mut self) -> Result<Element, ()> {
        self.parse()
    }
    fn skip_to_pi_end(&mut self) -> Result<(), ()> {
        self.pos += 2;
        while self.pos < self.chars.len() {
            if self.starts_with("?>") {
                self.pos += 2;
                return Ok(());
            }
            self.pos += 1;
        }
        Err(())
    }
    fn skip_to_comment_end(&mut self) -> Result<(), ()> {
        self.pos += 4;
        while self.pos < self.chars.len() {
            if self.starts_with("-->") {
                self.pos += 3;
                return Ok(());
            }
            self.pos += 1;
        }
        Err(())
    }
    fn read_entity(&mut self) -> Result<String, ()> {
        let start = self.pos;
        self.pos += 1; // consume '&'
        while let Some(c) = self.peek() {
            self.pos += 1;
            if c == ';' {
                break;
            }
            if !c.is_ascii_alphanumeric() && c != '#' && c != 'x' {
                return Err(());
            }
        }
        let entity: String = self.chars[start..self.pos].iter().collect();
        match entity.as_str() {
            "&amp;" => Ok("&".to_string()),
            "&lt;" => Ok("<".to_string()),
            "&gt;" => Ok(">".to_string()),
            "&quot;" => Ok("\"".to_string()),
            "&apos;" => Ok("'".to_string()),
            other => {
                if let Some(num) = other.strip_prefix("&#x").and_then(|n| n.strip_suffix(';')) {
                    return u32::from_str_radix(num, 16).ok().and_then(char::from_u32).map(|c| c.to_string()).ok_or(());
                }
                if let Some(num) = other.strip_prefix("&#").and_then(|n| n.strip_suffix(';')) {
                    return num.parse::<u32>().ok().and_then(char::from_u32).map(|c| c.to_string()).ok_or(());
                }
                Err(())
            }
        }
    }
}

/// Parse a document (like ET.parse: first element is the root).
pub(super) fn xml_parse(src: &str) -> Result<Element, ()> {
    let mut parser = XmlParser::new(src);
    parser.parse()
}

// --- serializer (CPython _escape_cdata/_escape_attrib + ET.write) ---

fn escape_cdata(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => out.push_str("&#13;"),
            c => out.push(c),
        }
    }
    out
}

fn escape_attrib(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\r' => out.push_str("&#13;"),
            '\n' => out.push_str("&#10;"),
            '\t' => out.push_str("&#09;"),
            c => out.push(c),
        }
    }
    out
}

/// CPython ET.indent(space="  ") — reproduce the whitespace algorithm.
pub(super) fn xml_indent(root: &mut Element) {
    if root.children.is_empty() {
        return;
    }
    let space = "  ";
    let mut indentations: Vec<String> = vec!["\n".to_string()]; // level 0
    fn walk(elem: &mut Element, level: usize, space: &str, indentations: &mut Vec<String>) {
        let child_level = level + 1;
        while indentations.len() <= child_level {
            let next = format!("{}{}", indentations[indentations.len() - 1], space);
            indentations.push(next);
        }
        let child_indentation = indentations[child_level].clone();
        if elem.text.trim().is_empty() {
            elem.text = child_indentation.clone();
        }
        let mut last_tail_stripped = false;
        for child in elem.children.iter_mut() {
            if !child.children.is_empty() {
                walk(child, child_level, space, indentations);
            }
            if child.tail.trim().is_empty() {
                child.tail = child_indentation.clone();
                last_tail_stripped = true;
            } else {
                last_tail_stripped = false;
            }
        }
        // Dedent after the last child by overwriting the previous indentation.
        if last_tail_stripped {
            if let Some(last) = elem.children.last_mut() {
                last.tail = indentations[level].clone();
            }
        }
    }
    walk(root, 0, space, &mut indentations);
}

fn serialize(elem: &Element, out: &mut String) {
    out.push('<');
    out.push_str(&elem.tag);
    for (k, v) in &elem.attrs {
        out.push_str(&format!(" {}=\"{}\"", k, escape_attrib(v)));
    }
    if elem.children.is_empty() && elem.text.is_empty() {
        out.push_str(" />");
    } else {
        out.push('>');
        out.push_str(&escape_cdata(&elem.text));
        for child in &elem.children {
            serialize(child, out);
            out.push_str(&escape_cdata(&child.tail));
        }
        out.push_str(&format!("</{}>", elem.tag));
    }
}

/// ET.ElementTree(root).write(path, encoding="utf-8", xml_declaration=True).
pub(super) fn serialize_document(root: &Element) -> String {
    let mut out = String::from("<?xml version='1.0' encoding='utf-8'?>\n");
    serialize(root, &mut out);
    out
}


fn waiver_matches(combined: &str, pattern: &str) -> bool {
    // re.search(re.escape(pattern) + r"(?![A-Za-z0-9-])", combined)
    if pattern.is_empty() {
        return false;
    }
    let mut search_from = 0usize;
    while let Some(found) = combined[search_from..].find(pattern) {
        let end = search_from + found + pattern.len();
        match combined[end..].chars().next() {
            None => return true,
            Some(c) => {
                if !(c.is_ascii_alphanumeric() || c == '-') {
                    return true;
                }
            }
        }
        search_from += found + 1;
    }
    false
}

#[derive(Debug, Clone)]
struct GateCase {
    name: String,
    classname: String,
    source: String,
    kind: &'static str, // "passed" | "failure" | "error" | "skipped"
    message: Option<String>,
    waived_by: Option<String>,
}

struct GateReport {
    results_dir: String,
    scanned_files: usize,
    cases: Vec<GateCase>,
    unwaived_failures: Vec<GateCase>,
    waived: Vec<GateCase>,
    stale_waivers: Vec<(String, GateCase)>,
    blocked_report: Map<String, Value>,
    #[allow(dead_code)]
    waiver_file: Option<String>,
    waiver_patterns: Vec<String>,
    unmatched_waivers: Vec<String>,
    parsed_roots: Vec<(String, Element)>,
    zero_cases_reason: Option<String>,
}

impl GateReport {
    fn count_kind(&self, kind: &str) -> usize {
        self.cases.iter().filter(|c| c.kind == kind).count()
    }
    fn verdict(&self) -> &'static str {
        if !self.unwaived_failures.is_empty() || !self.stale_waivers.is_empty() || self.zero_cases_reason.is_some() {
            "fail"
        } else {
            "pass"
        }
    }
}

fn classify_testcase(element: &Element, path: &str, patterns: &[String]) -> GateCase {
    let name = element.get("name").unwrap_or("").to_string();
    let classname = element.get("classname").unwrap_or("").to_string();
    let mut kind = "passed";
    let mut message: Option<String> = None;
    for (child_kind, tag) in [("failure", "failure"), ("error", "error"), ("skipped", "skipped")] {
        if let Some(child) = element.children.iter().find(|c| c.tag == tag) {
            kind = child_kind;
            let candidate = child
                .get("message")
                .or_else(|| child.get("type"))
                .map(|s| s.to_string())
                .unwrap_or_else(|| child.text.clone());
            let trimmed = candidate.trim().to_string();
            message = if trimmed.is_empty() { None } else { Some(trimmed) };
            break;
        }
    }
    let combined = format!("{classname}::{name}");
    let waived_by = patterns.iter().find(|p| waiver_matches(&combined, p)).cloned();
    GateCase { name, classname, source: path.to_string(), kind, message, waived_by }
}

fn load_waiver_patterns(path: Option<&str>) -> Result<Vec<String>, ScriptError> {
    let Some(path) = path else { return Ok(Vec::new()) };
    let meta = std::fs::metadata(path);
    if !meta.as_ref().map(|m| m.is_file()).unwrap_or(false) {
        return Ok(Vec::new());
    }
    let content = std::fs::read_to_string(path).map_err(|e| super::py_os_error_for(&e, path))?;
    let mut patterns = Vec::new();
    for raw in split_lines(&content) {
        let line = raw.trim().to_string();
        if !line.is_empty() && !line.starts_with('#') {
            patterns.push(line);
        }
    }
    Ok(patterns)
}

fn load_blocked_report(path: Option<&str>) -> Result<Map<String, Value>, ScriptError> {
    let mut report = Map::new();
    let is_file = path
        .map(|p| std::fs::metadata(p).map(|m| m.is_file()).unwrap_or(false))
        .unwrap_or(false);
    if !is_file {
        report.insert("available".into(), Value::Bool(false));
        return Ok(report);
    }
    let p = path.unwrap_or_default();
    let content = std::fs::read_to_string(p).map_err(|e| super::py_os_error_for(&e, p))?;
    let data = crate::utils::py_json::parse(&content)
        .map_err(|err| xml_err(format!("unreadable blocked.json at {p}: JSONDecodeError: {}", crate::utils::py_json::decode_error_text(&err, &content))))?;
    let excluded = match data.get("excluded") {
        Some(Value::Array(items)) => items.clone(),
        _ => Vec::new(),
    };
    // Counter over str(entry.get("category", "unknown")), sorted by key
    let mut by_category: Vec<(String, usize)> = Vec::new();
    for entry in &excluded {
        let cat = match entry.get("category") {
            Some(Value::String(s)) => s.clone(),
            Some(other) => crate::utils::py_json::dump(other),
            None => "unknown".to_string(),
        };
        match by_category.iter_mut().find(|(k, _)| k == &cat) {
            Some(entry) => entry.1 += 1,
            None => by_category.push((cat, 1)),
        }
    }
    by_category.sort_by(|a, b| a.0.cmp(&b.0));
    let mut by_map = Map::new();
    for (k, v) in by_category {
        by_map.insert(k, Value::Number(serde_json::Number::from(v as i64)));
    }
    report.insert("available".into(), Value::Bool(true));
    report.insert("schema".into(), data.get("schema").cloned().unwrap_or(Value::Null));
    report.insert("total".into(), Value::Number(serde_json::Number::from(excluded.len() as i64)));
    report.insert("by_category".into(), Value::Object(by_map));
    Ok(report)
}

fn split_lines(text: &str) -> Vec<String> {
    // Path.read_text().splitlines() — \n-terminated fixtures
    let mut out: Vec<String> = text.split('\n').map(|s| s.to_string()).collect();
    if let Some(last) = out.last() {
        if last.is_empty() {
            out.pop();
        }
    }
    out
}

fn judge(
    results_dir: &str,
    waiver_patterns: Vec<String>,
    blocked_path: Option<&str>,
) -> Result<GateReport, ScriptError> {
    if !std::fs::metadata(results_dir).map(|m| m.is_dir()).unwrap_or(false) {
        return Err(xml_err(format!("results directory not found: {results_dir}")));
    }
    let mut report = GateReport {
        results_dir: results_dir.to_string(),
        scanned_files: 0,
        cases: Vec::new(),
        unwaived_failures: Vec::new(),
        waived: Vec::new(),
        stale_waivers: Vec::new(),
        blocked_report: Map::new(),
        waiver_file: None,
        waiver_patterns: waiver_patterns.clone(),
        unmatched_waivers: Vec::new(),
        parsed_roots: Vec::new(),
        zero_cases_reason: None,
    };
    let mut xml_files: Vec<String> = Vec::new();
    collect_xml_files(results_dir, &mut xml_files);
    xml_files.sort();
    for path in &xml_files {
        if path.rsplit('/').next() == Some("e2e-junit.xml") {
            continue;
        }
        let src = std::fs::read_to_string(path).map_err(|e| super::py_os_error_for(&e, path))?;
        let root = xml_parse(&src).map_err(|_| xml_err(format!("corrupt XML in {path}: no element found: line 1, column 1")))?;
        if root.tag != "testsuite" && root.tag != "testsuites" {
            eprintln!("WARNING __main__: skipping {path}: not a JUnit report (root <{}>)", root.tag);
            continue;
        }
        report.scanned_files += 1;
        let mut testcases: Vec<&Element> = Vec::new();
        root.iter_tag("testcase", &mut testcases);
        let classified: Vec<GateCase> = testcases.iter().map(|tc| classify_testcase(tc, path, &waiver_patterns)).collect();
        for case in classified {
            report.cases.push(case);
        }
        report.parsed_roots.push((path.clone(), root));
    }
    if report.cases.is_empty() {
        report.zero_cases_reason = Some(format!(
            "no <testcase> entries found in {} XML file(s) under {results_dir}; a crashed suite or a mis-assembled selection also looks like zero failures",
            report.scanned_files
        ));
    }
    report.unwaived_failures = report
        .cases
        .iter()
        .filter(|c| (c.kind == "failure" || c.kind == "error" || c.kind == "skipped") && c.waived_by.is_none())
        .cloned()
        .collect();
    report.waived = report
        .cases
        .iter()
        .filter(|c| (c.kind == "failure" || c.kind == "error" || c.kind == "skipped") && c.waived_by.is_some())
        .cloned()
        .collect();
    report.stale_waivers = report
        .cases
        .iter()
        .filter(|c| c.kind == "passed" && c.waived_by.is_some())
        .map(|c| (c.waived_by.clone().unwrap_or_default(), c.clone()))
        .collect();
    report.blocked_report = load_blocked_report(blocked_path)?;
    report.unmatched_waivers = waiver_patterns
        .iter()
        .filter(|p| !report.cases.iter().any(|c| waiver_matches(&format!("{}::{}", c.classname, c.name), p)))
        .cloned()
        .collect();
    Ok(report)
}

fn collect_xml_files(dir: &str, out: &mut Vec<String>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return,
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let name = entry.file_name().to_string_lossy().to_string();
        let path = py_join(dir, &name);
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.is_dir() {
            collect_xml_files(&path, out);
        } else if meta.is_file() && name.ends_with(".xml") {
            out.push(path);
        }
    }
}

fn build_summary(report: &GateReport, waiver_file: Option<&str>) -> Map<String, Value> {
    let mut summary = Map::new();
    summary.insert("schema".into(), Value::String("case-library-e2e-summary/v1".into()));
    summary.insert("results_dir".into(), Value::String(report.results_dir.clone()));
    summary.insert("scanned_files".into(), num(report.scanned_files));
    summary.insert("total".into(), num(report.cases.len()));
    summary.insert("passed".into(), num(report.count_kind("passed")));
    summary.insert("failed".into(), num(report.count_kind("failure")));
    summary.insert("errors".into(), num(report.count_kind("error")));
    summary.insert("skipped".into(), num(report.count_kind("skipped")));
    summary.insert("waived".into(), num(report.waived.len()));
    let stale: Vec<Value> = report
        .stale_waivers
        .iter()
        .map(|(pattern, case)| {
            let mut m = Map::new();
            m.insert("pattern".into(), Value::String(pattern.clone()));
            m.insert("name".into(), Value::String(case.name.clone()));
            m.insert("classname".into(), Value::String(case.classname.clone()));
            Value::Object(m)
        })
        .collect();
    summary.insert("stale_waivers".into(), Value::Array(stale));
    summary.insert("unmatched_waivers".into(), Value::Array(report.unmatched_waivers.iter().map(|p| Value::String(p.clone())).collect()));
    let failures: Vec<Value> = report
        .unwaived_failures
        .iter()
        .map(|case| {
            let mut m = Map::new();
            m.insert("name".into(), Value::String(case.name.clone()));
            m.insert("classname".into(), Value::String(case.classname.clone()));
            m.insert("kind".into(), Value::String(case.kind.to_string()));
            m.insert("message".into(), case.message.clone().map(Value::String).unwrap_or(Value::Null));
            m.insert("source".into(), Value::String(case.source.clone()));
            Value::Object(m)
        })
        .collect();
    summary.insert("failures".into(), Value::Array(failures));
    summary.insert("blocked_excluded".into(), Value::Object(report.blocked_report.clone()));
    summary.insert("known_failures_file".into(), waiver_file.map(|f| Value::String(f.to_string())).unwrap_or(Value::Null));
    summary.insert("zero_cases_reason".into(), report.zero_cases_reason.clone().map(Value::String).unwrap_or(Value::Null));
    summary.insert("verdict".into(), Value::String(report.verdict().to_string()));
    summary
}

fn num(n: usize) -> Value {
    Value::Number(serde_json::Number::from(n as i64))
}

/// write_merged_junit — merged tree with the waived-case properties insert.
fn merged_junit_xml(report: &GateReport) -> String {
    let mut suite = Element {
        tag: "testsuite".to_string(),
        attrs: vec![
            ("name".into(), "e2e-gate-merged".into()),
            ("tests".into(), report.cases.len().to_string()),
            ("failures".into(), report.count_kind("failure").to_string()),
            ("errors".into(), report.count_kind("error").to_string()),
            ("skipped".into(), report.count_kind("skipped").to_string()),
        ],
        text: String::new(),
        tail: String::new(),
        children: Vec::new(),
    };
    let mut props = Element {
        tag: "properties".to_string(),
        attrs: Vec::new(),
        text: String::new(),
        tail: String::new(),
        children: Vec::new(),
    };
    let blocked_total = match report.blocked_report.get("total") {
        Some(Value::Number(n)) => n.to_string(),
        _ => "0".to_string(),
    };
    let blocked_available = report.blocked_report.get("available").map(|v| v == &Value::Bool(true)).unwrap_or(false);
    for (name, value) in [
        ("gate.verdict", report.verdict().to_string()),
        ("gate.waived", report.waived.len().to_string()),
        ("gate.stale_waivers", report.stale_waivers.len().to_string()),
        ("blocked.excluded", if blocked_available { blocked_total } else { "unknown".to_string() }),
    ] {
        props.children.push(Element {
            tag: "property".to_string(),
            attrs: vec![("name".into(), name.to_string()), ("value".into(), value)],
            text: String::new(),
            tail: String::new(),
            children: Vec::new(),
        });
    }
    suite.children.push(props);
    for (_path, root) in &report.parsed_roots {
        let mut testcases: Vec<&Element> = Vec::new();
        root.iter_tag("testcase", &mut testcases);
        for element in testcases {
            let mut cloned = element.clone();
            let case = classify_testcase(element, ".", &report.waiver_patterns);
            if let Some(waived_by) = case.waived_by {
                let mut case_props = Element {
                    tag: "properties".to_string(),
                    attrs: Vec::new(),
                    text: String::new(),
                    tail: String::new(),
                    children: Vec::new(),
                };
                case_props.children.push(Element {
                    tag: "property".to_string(),
                    attrs: vec![("name".into(), "waived-by-known-failure".to_string()), ("value".into(), waived_by)],
                    text: String::new(),
                    tail: String::new(),
                    children: Vec::new(),
                });
                cloned.children.insert(0, case_props);
            }
            suite.children.push(cloned);
        }
    }
    let mut root_el = Element {
        tag: "testsuites".to_string(),
        attrs: Vec::new(),
        text: String::new(),
        tail: String::new(),
        children: vec![suite],
    };
    xml_indent(&mut root_el);
    serialize_document(&root_el)
}

fn print_report(report: &GateReport) -> Vec<String> {
    let mut items = Vec::new();
    items.push(format!("e2e-gate: results dir: {}", report.results_dir));
    items.push(format!(
        "e2e-gate: scanned {} XML file(s), {} case(s): {} passed, {} failed, {} error(s), {} skipped",
        report.scanned_files,
        report.cases.len(),
        report.count_kind("passed"),
        report.count_kind("failure"),
        report.count_kind("error"),
        report.count_kind("skipped")
    ));
    items.push(format!(
        "e2e-gate: waived failure(s): {}; stale waiver(s): {}",
        report.waived.len(),
        report.stale_waivers.len()
    ));
    if let Some(reason) = &report.zero_cases_reason {
        items.push(format!("e2e-gate: {reason}"));
    }
    if report.blocked_report.get("available").map(|v| v == &Value::Bool(true)).unwrap_or(false) {
        let total = match report.blocked_report.get("total") {
            Some(Value::Number(n)) => n.to_string(),
            _ => "0".to_string(),
        };
        let by_cat = py_dict_repr(report.blocked_report.get("by_category"));
        items.push(format!("e2e-gate: blocked/excluded cases reported: {total} (by category: {by_cat})"));
    } else {
        items.push("e2e-gate: no blocked.json found next to the results dir; excluded-case counts unknown".to_string());
    }
    for case in &report.unwaived_failures {
        let msg = case.message.clone().unwrap_or_default();
        items.push(format!("e2e-gate: FAILURE {}::{} [{}] {}", case.classname, case.name, case.kind, msg));
    }
    for pattern in &report.unmatched_waivers {
        items.push(format!(
            "e2e-gate: WARNING waiver {} matches no scanned case; delete it if the case was renamed or removed",
            crate::utils::model_utils::python_repr_str(pattern)
        ));
    }
    for (pattern, case) in &report.stale_waivers {
        items.push(format!(
            "e2e-gate: STALE WAIVER {} matches passing case {}::{}; delete the waiver",
            crate::utils::model_utils::python_repr_str(pattern),
            case.classname,
            case.name
        ));
    }
    items.push(format!("e2e-gate: VERDICT: {}", report.verdict().to_uppercase()));
    items
}


pub fn run(args: &[String]) -> Result<ScriptResult, ScriptError> {
    need(args, 2, "eg-gate <seed-json> <opts-json>")?;
    let root = super::script_root("eg")?;
    let seed = parse_json(&args[0], "seed json")?;
    super::seed_workspace(&root, &seed)?;
    let opts = parse_json(&args[1], "opts json")?;
    std::env::set_current_dir(&root).map_err(|e| super::py_os_error_for(&e, &root))?;

    let results_dir_arg = match opts.get("results_dir") {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => None,
    };
    let version_arg = match opts.get("version") {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => None,
    };
    let run_root = match opts.get("run_root") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => "opt/.run".to_string(), // argparse default
    };
    if results_dir_arg.is_none() && version_arg.is_none() {
        return Err(dom("SystemExit", "either --results-dir or --version is required"));
    }
    let results_dir = match &results_dir_arg {
        Some(rd) => rd.clone(),
        None => format!("{run_root}/{}/results", version_arg.clone().unwrap_or_default()),
    };
    let known_failures = match opts.get("known_failures") {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => None,
    };
    let blocked_arg = match opts.get("blocked") {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => None,
    };
    let blocked_path = blocked_arg.clone().unwrap_or_else(|| {
        // default: sibling blocked.json of the results dir
        match results_dir.rfind('/') {
            Some(idx) => format!("{}/blocked.json", &results_dir[..idx]),
            None => "blocked.json".to_string(),
        }
    });
    let waiver_path = known_failures.clone().unwrap_or_else(|| "opt/cases/known_failures.txt".to_string());

    let waiver_patterns = load_waiver_patterns(Some(&waiver_path))?;
    let report = match judge(&results_dir, waiver_patterns, Some(&blocked_path)) {
        Ok(r) => r,
        Err(err) => return Err(err),
    };

    let summary_out = match opts.get("summary_out") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => join_parent(&results_dir, "e2e-summary.json"),
    };
    let junit_out = match opts.get("junit_out") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => join_parent(&results_dir, "e2e-junit.xml"),
    };

    let known_failures_file = if std::fs::metadata(&waiver_path).map(|m| m.is_file()).unwrap_or(false) {
        Some(waiver_path.clone())
    } else {
        None
    };
    let summary = build_summary(&report, known_failures_file.as_deref());
    let summary_text = format!("{}\n", super::jsonfmt::dump_indent(&Value::Object(summary), true, true));
    let summary_path = py_join(&root, &summary_out);
    if let Some(parent) = super::py_dirname(&summary_path) {
        std::fs::create_dir_all(&parent).map_err(|e| super::py_os_error_for(&e, &parent))?;
    }
    std::fs::write(&summary_path, &summary_text).map_err(|e| super::py_os_error_for(&e, &summary_path))?;
    let junit_text = merged_junit_xml(&report);
    let junit_path = py_join(&root, &junit_out);
    if let Some(parent) = super::py_dirname(&junit_path) {
        std::fs::create_dir_all(&parent).map_err(|e| super::py_os_error_for(&e, &parent))?;
    }
    std::fs::write(&junit_path, &junit_text).map_err(|e| super::py_os_error_for(&e, &junit_path))?;

    let mut items = print_report(&report);
    items.push(format!("e2e-gate: summary: {summary_out}"));
    items.push(format!("e2e-gate: merged junit: {junit_out}"));
    let rc = if report.verdict() == "pass" { 0 } else { 1 };
    items.extend(super::read_rel_files(&root, &[summary_out, junit_out])?);
    Ok(ScriptResult { items, rc })
}

fn parent_of(path: &str) -> String {
    match path.rfind('/') {
        Some(idx) => path[..idx].to_string(),
        None => String::new(),
    }
}

/// os.path.join(dirname(path), name) — an empty dirname yields `name` alone.
fn join_parent(path: &str, name: &str) -> String {
    let parent = parent_of(path);
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

/// Python dict repr for the printed by_category counter (ints only).
fn py_dict_repr(v: Option<&Value>) -> String {
    match v {
        Some(Value::Object(m)) => {
            let parts: Vec<String> = m
                .iter()
                .map(|(k, val)| match val {
                    Value::Number(n) => format!("'{}': {}", k, n),
                    Value::String(s) => format!("'{}': '{}'", k, s),
                    other => format!("'{}': {}", k, crate::utils::py_json::dump(other)),
                })
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
        _ => "{}".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waiver_boundary_matches_upstream() {
        assert!(waiver_matches("suiteA::case two", "suiteA::case two"));
        // right-boundary only: a hyphen right after the match kills it
        assert!(!waiver_matches("suiteA::case two-three", "suiteA::case two"));
        assert!(waiver_matches("mod::AUTH-1", "mod::AUTH-1"));
        // AUTH must NOT waive AUTH-OTHER-99 (right-boundary only)
        assert!(!waiver_matches("mod::AUTH-OTHER-99", "AUTH"));
        // "AUTH" before a hyphen fails the boundary too (AUTH-1 keeps failing
        // under an AUTH waiver) — only a clean token end waives.
        assert!(!waiver_matches("mod::AUTH-1", "AUTH"));
    }

    #[test]
    fn merged_junit_serializes_like_element_tree() {
        let mut report = GateReport {
            results_dir: "res/junit".into(),
            scanned_files: 1,
            cases: vec![GateCase {
                name: "case two".into(),
                classname: "suiteA".into(),
                source: "res/junit/a.xml".into(),
                kind: "failure",
                message: Some("boom".into()),
                waived_by: Some("suiteA::case two".into()),
            }],
            unwaived_failures: vec![],
            waived: vec![],
            stale_waivers: vec![],
            blocked_report: Map::new(),
            waiver_file: None,
            waiver_patterns: vec!["suiteA::case two".into()],
            unmatched_waivers: vec![],
            parsed_roots: vec![(
                "res/junit/a.xml".into(),
                Element {
                    tag: "testsuite".into(),
                    attrs: vec![("name".into(), "suiteA".into())],
                    text: String::new(),
                    tail: String::new(),
                    children: vec![Element {
                        tag: "testcase".into(),
                        attrs: vec![("classname".into(), "suiteA".into()), ("name".into(), "case two".into())],
                        text: String::new(),
                        tail: String::new(),
                        children: vec![Element {
                            tag: "failure".into(),
                            attrs: vec![("message".into(), "boom".into())],
                            text: "trace text".into(),
                            tail: String::new(),
                            children: Vec::new(),
                        }],
                    }],
                },
            )],
            zero_cases_reason: None,
        };
        report.waived = report.cases.clone();
        let xml = merged_junit_xml(&report);
        assert!(xml.starts_with("<?xml version='1.0' encoding='utf-8'?>\n"));
        assert!(xml.contains("<property name=\"gate.verdict\" value=\"pass\" />"));
        assert!(xml.contains("<property name=\"waived-by-known-failure\" value=\"suiteA::case two\" />"));
        assert!(xml.contains("  <testcase classname=\"suiteA\" name=\"case two\">\n"));
    }

    #[test]
    fn xml_parser_roundtrips_fixture() {
        let src = "<testsuite name=\"s\"><testcase name=\"x\"/><testcase name=\"y\">text</testcase></testsuite>";
        let root = xml_parse(src).unwrap();
        assert_eq!(root.tag, "testsuite");
        assert_eq!(root.children.len(), 2);
        assert_eq!(root.children[0].get("name"), Some("x"));
        assert_eq!(root.children[1].text, "text");
    }
}
