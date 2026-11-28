
use super::{need, parse_json, ScriptError, ScriptResult};

#[derive(Debug)]
pub(super) struct Finding {
    pub(super) path: String,
    pub(super) line: Option<usize>,
    pub(super) severity: &'static str, // "error" | "warning"
    pub(super) message: String,
}

struct LintResult {
    files_checked: usize,
    findings: Vec<Finding>,
    manifest_entries: usize,
}

// ---------------------------------------------------------------------------
// hand-coded equivalents of the module regexes (per-line, no multiline mode)
// ---------------------------------------------------------------------------

/// `^\s*Feature:\s*(.*?)\s*$` presence check.
fn feature_line(line: &str) -> bool {
    let t = line.trim_start();
    let Some(rest) = t.strip_prefix("Feature") else { return false };
    let rest = rest.trim_start();
    rest.starts_with(':')
}

/// `^\s*(?:Scenario|Scenario Outline):\s*(.*?)\s*$` -> title.
fn scenario_title(line: &str) -> Option<String> {
    let t = line.trim_start();
    let rest = if let Some(r) = t.strip_prefix("Scenario Outline") {
        r
    } else if let Some(r) = t.strip_prefix("Scenario") {
        r
    } else {
        return None;
    };
    let rest = rest.trim_start();
    let rest = rest.strip_prefix(':')?;
    Some(rest.trim().to_string())
}

/// `^\s*(?:Given|When|Then|And|But|\*)\s+(.*)$` -> step text.
fn step_text(line: &str) -> Option<String> {
    let t = line.trim_start();
    for kw in ["Given", "When", "Then", "And", "But", "*"] {
        if let Some(rest) = t.strip_prefix(kw) {
            if rest.starts_with(|c: char| c.is_whitespace()) {
                return Some(rest.trim_start().to_string());
            }
        }
    }
    None
}

/// `^\s*(?:Given|When|Then|And|But|\*)\s*$` — keyword-only line.
fn step_keyword_only(line: &str) -> bool {
    let t = line.trim_start();
    for kw in ["Given", "When", "Then", "And", "But", "*"] {
        if t.strip_prefix(kw).map(|rest| rest.trim().is_empty()).unwrap_or(false) {
            return true;
        }
    }
    false
}

fn gwt_keyword(line: &str) -> bool {
    let t = line.trim_start();
    for kw in ["Given", "When", "Then"] {
        if let Some(rest) = t.strip_prefix(kw) {
            if rest.starts_with(|c: char| c.is_whitespace()) {
                return true;
            }
        }
    }
    false
}

/// `^@blocked:([A-Za-z0-9_.-]+)$` over the stripped line.
fn blocked_tag(stripped: &str) -> Option<String> {
    let rest = stripped.strip_prefix("@blocked:")?;
    if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')) {
        return None;
    }
    Some(rest.to_string())
}

/// `(?i)^#\s*blocked:\s*(\S.*?)\s*$` over the stripped line.
fn blocked_reason(stripped: &str) -> Option<String> {
    let rest = stripped.strip_prefix('#')?;
    let rest = rest.trim_start();
    let rest = if rest.len() >= 8 && rest[..8].eq_ignore_ascii_case("blocked:") {
        &rest[8..]
    } else {
        return None;
    };
    let body = rest.trim_start();
    if body.is_empty() {
        return None;
    }
    Some(body.trim_end().to_string())
}

/// `(?i)^#\s*blocked\b` over the stripped line.
fn blocked_comment(stripped: &str) -> bool {
    let Some(rest) = stripped.strip_prefix('#') else { return false };
    let rest = rest.trim_start();
    let Some(after) = rest.strip_prefix("blocked") else { return false };
    match after.chars().next() {
        None => true,
        Some(c) => !(c.is_ascii_alphanumeric() || c == '_'),
    }
}

/// CPython repr for the message interpolations (shared implementation).
fn py_repr(s: &str) -> String {
    crate::utils::model_utils::python_repr_str(s)
}

// ---------------------------------------------------------------------------
// lint passes
// ---------------------------------------------------------------------------

struct Span {
    title: String,
    run_start: usize,     // 0-based, first line of the tag/comment run
    scenario_idx: usize,  // 0-based, the Scenario: line
    end: usize,           // 0-based exclusive
}

fn scenario_spans(lines: &[String]) -> Vec<Span> {
    let mut starts: Vec<(usize, String)> = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if let Some(title) = scenario_title(line) {
            starts.push((idx, title));
        }
    }
    let mut spans = Vec::new();
    for (pos, (idx, title)) in starts.iter().enumerate() {
        let mut run_start = *idx;
        while run_start > 0 {
            let previous = lines[run_start - 1].trim();
            if previous.starts_with('@') || previous.starts_with('#') {
                run_start -= 1;
            } else {
                break;
            }
        }
        let end = if pos + 1 < starts.len() { starts[pos + 1].0 } else { lines.len() };
        spans.push(Span { title: title.clone(), run_start, scenario_idx: *idx, end });
    }
    spans
}

fn attached_to_scenario(lines: &[String], idx: usize) -> bool {
    let mut walk = idx;
    while walk < lines.len() {
        let stripped = lines[walk].trim();
        if stripped.starts_with('@') || stripped.starts_with('#') {
            walk += 1;
        } else {
            break;
        }
    }
    walk < lines.len() && scenario_title(&lines[walk]).is_some()
}

fn detached_marker_problems(lines: &[String]) -> Vec<(usize, String)> {
    let mut problems = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        let stripped = line.trim();
        let is_tag = blocked_tag(stripped).is_some();
        let is_reason = blocked_reason(stripped).is_some();
        if !is_tag && !is_reason {
            continue;
        }
        if attached_to_scenario(lines, idx) {
            continue;
        }
        let what = if is_tag { "'@blocked:<category>' tag" } else { "'# blocked:' reason" };
        problems.push((
            idx + 1,
            format!("{what} is detached from any Scenario line; move the '@blocked:'/'# blocked:' pair directly above the 'Scenario:' line"),
        ));
    }
    problems
}

fn marker_problems(lines: &[String], span: &Span) -> Vec<(usize, String)> {
    let mut problems: Vec<(usize, String)> = Vec::new();
    let run: Vec<(usize, String)> = (span.run_start..span.scenario_idx)
        .map(|run_idx| (run_idx, lines[run_idx].trim().to_string()))
        .collect();
    let mut tag_positions: Vec<usize> = Vec::new();
    let mut reason_positions: Vec<usize> = Vec::new();
    for (offset, (_run_idx, entry)) in run.iter().enumerate() {
        let lineno = span.run_start + offset + 1;
        if entry.starts_with('@') {
            let tokens: Vec<&str> = entry.split_whitespace().collect();
            if tokens.len() > 1 {
                if tokens.iter().any(|token| token.to_lowercase().starts_with("@block")) {
                    problems.push((lineno, format!("multiple tags on one line ({}); put each tag on its own line", py_repr(entry))));
                }
                continue; // ordinary multi-tag line (e.g. '@ui @desktop')
            }
            if let Some(token) = tokens.first() {
                if token.to_lowercase().starts_with("@block") && blocked_tag(token).is_none() {
                    problems.push((lineno, format!("malformed blocked tag {}; expected '@blocked:<category>'", py_repr(token))));
                } else if blocked_tag(token).is_some() {
                    tag_positions.push(offset);
                }
            }
        } else if entry.starts_with('#') {
            if blocked_reason(entry).is_some() {
                reason_positions.push(offset);
            } else if blocked_comment(entry) {
                problems.push((lineno, format!("malformed blocked comment {}; expected '# blocked: <reason>'", py_repr(entry))));
            }
        }
    }
    if tag_positions.len() > 1 {
        problems.push((span.run_start + tag_positions[0] + 1, "more than one '@blocked:' tag on one scenario".to_string()));
    }
    if reason_positions.len() > 1 {
        problems.push((span.run_start + reason_positions[0] + 1, "more than one '# blocked:' reason on one scenario".to_string()));
    }
    if !tag_positions.is_empty() && reason_positions.is_empty() {
        problems.push((
            span.run_start + tag_positions[0] + 1,
            "'@blocked:<category>' tag without a '# blocked: <reason>' line below it".to_string(),
        ));
    }
    if !reason_positions.is_empty() && tag_positions.is_empty() {
        problems.push((
            span.run_start + reason_positions[0] + 1,
            "'# blocked:' reason without an '@blocked:<category>' tag above it".to_string(),
        ));
    }
    if !tag_positions.is_empty() && !reason_positions.is_empty() {
        if reason_positions[0] != tag_positions[0] + 1 || tag_positions[0] + 1 != run.len() - 1 {
            problems.push((
                span.run_start + tag_positions[0] + 1,
                "'@blocked:<category>' and '# blocked: <reason>' must sit as a pair directly above the Scenario line".to_string(),
            ));
        }
    }
    problems
}

fn step_findings(path: &str, body: &[&String], first_body_line: usize) -> Vec<Finding> {
    let mut findings = Vec::new();
    for (offset, line) in body.iter().enumerate() {
        let keyword_only = step_keyword_only(line);
        let empty_text = step_text(line).map(|t| t.trim().is_empty()).unwrap_or(false);
        if keyword_only || empty_text {
            findings.push(Finding {
                path: path.to_string(),
                line: Some(first_body_line + offset),
                severity: "error",
                message: format!("empty step ({} carries no text)", py_repr(line.trim())),
            });
        }
    }
    findings
}

pub(super) fn lint_feature_file(path: &str, text: &str) -> (Vec<Finding>, Vec<String>) {
    let mut findings: Vec<Finding> = Vec::new();
    let lines: Vec<String> = splitlines(text);

    if !lines.iter().any(|line| feature_line(line)) {
        findings.push(Finding {
            path: path.to_string(),
            line: None,
            severity: "error",
            message: "no 'Feature:' line found".to_string(),
        });
    }

    for (lineno, message) in detached_marker_problems(&lines) {
        findings.push(Finding { path: path.to_string(), line: Some(lineno), severity: "error", message });
    }

    let mut titles: Vec<String> = Vec::new();
    let mut title_seen: Vec<(String, usize)> = Vec::new();
    for span in scenario_spans(&lines) {
        let lineno = span.scenario_idx + 1;
        if span.title.is_empty() {
            findings.push(Finding {
                path: path.to_string(),
                line: Some(lineno),
                severity: "error",
                message: "scenario has no title".to_string(),
            });
        } else {
            titles.push(span.title.clone());
            match title_seen.iter_mut().find(|(t, _)| t == &span.title) {
                Some(entry) => entry.1 += 1,
                None => title_seen.push((span.title.clone(), 1)),
            }
        }

        let body: Vec<&String> = lines[span.scenario_idx + 1..span.end].iter().collect();
        let steps: Vec<&String> = body
            .iter()
            .copied()
            .filter(|line| step_text(line).is_some() || step_keyword_only(line))
            .collect();
        if steps.is_empty() {
            findings.push(Finding {
                path: path.to_string(),
                line: Some(lineno),
                severity: "error",
                message: "scenario has no steps".to_string(),
            });
        } else {
            findings.extend(step_findings(path, &steps, span.scenario_idx + 2));
            if !steps.iter().any(|line| gwt_keyword(line)) {
                findings.push(Finding {
                    path: path.to_string(),
                    line: Some(lineno),
                    severity: "warning",
                    message: "no Given/When/Then step found (heuristic warning only)".to_string(),
                });
            }
        }
        for (pline, problem) in marker_problems(&lines, &span) {
            findings.push(Finding { path: path.to_string(), line: Some(pline), severity: "error", message: problem });
        }
    }

    title_seen.sort_by(|a, b| a.0.cmp(&b.0));
    for (title, count) in title_seen {
        if count > 1 {
            findings.push(Finding {
                path: path.to_string(),
                line: None,
                severity: "error",
                message: format!("duplicate scenario title ({count} occurrences): {}", py_repr(&title)),
            });
        }
    }
    (findings, titles)
}

/// CPython str.splitlines(): splits on \n, \r\n, \r (and unicode line breaks
/// the fixtures never carry).
fn splitlines(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' => {
                out.push(std::mem::take(&mut current));
            }
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(std::mem::take(&mut current));
            }
            other => current.push(other),
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

fn lint_paths(paths: &[String], manifest: Option<&str>) -> Result<LintResult, ScriptError> {
    let mut feature_files: Vec<String> = Vec::new();
    for entry in paths {
        let meta = std::fs::metadata(entry);
        if meta.as_ref().map(|m| m.is_dir()).unwrap_or(false) {
            let mut found: Vec<String> = Vec::new();
            collect_feature_files(entry, &mut found);
            found.sort();
            feature_files.extend(found);
        } else if meta.as_ref().map(|m| m.is_file()).unwrap_or(false) && entry.ends_with(".feature") {
            feature_files.push(entry.clone());
        } else {
            eprintln!("lint input {entry} is not a feature file or directory; skipping");
        }
    }
    feature_files.sort();
    feature_files.dedup();

    let mut result = LintResult { files_checked: feature_files.len(), findings: Vec::new(), manifest_entries: 0 };
    let mut all_titles: Vec<String> = Vec::new();
    for path in &feature_files {
        let text = std::fs::read_to_string(path).map_err(|e| super::py_os_error_for(&e, path))?;
        let (file_findings, titles) = lint_feature_file(path, &text);
        result.findings.extend(file_findings);
        all_titles.extend(titles);
    }

    if let Some(manifest_path) = manifest {
        let meta = std::fs::metadata(manifest_path);
        if meta.as_ref().map(|m| m.is_file()).unwrap_or(false) {
            let content = std::fs::read_to_string(manifest_path).map_err(|e| super::py_os_error_for(&e, manifest_path))?;
            let mut entries: Vec<(usize, String)> = Vec::new();
            for (idx, raw) in splitlines(&content).into_iter().enumerate() {
                let line = raw.trim().to_string();
                if !line.is_empty() && !line.starts_with('#') {
                    entries.push((idx + 1, line));
                }
            }
            result.manifest_entries = entries.len();
            for (lineno, raw) in entries {
                if !raw.contains("::") {
                    result.findings.push(Finding {
                        path: manifest_path.to_string(),
                        line: Some(lineno),
                        severity: "warning",
                        message: format!("expected '<type>/<module> :: <needle>', got {}", py_repr(&raw)),
                    });
                    continue;
                }
                let needle = raw.split("::").nth(1).unwrap_or("").trim().to_string();
                if !all_titles.iter().any(|title| title.contains(&needle)) {
                    result.findings.push(Finding {
                        path: manifest_path.to_string(),
                        line: Some(lineno),
                        severity: "warning",
                        message: format!("regression entry {} matched no scanned scenario title", py_repr(&raw)),
                    });
                }
            }
        } else {
            eprintln!("regression manifest {manifest_path} not found; cross-check skipped");
        }
    }
    Ok(result)
}

fn collect_feature_files(dir: &str, out: &mut Vec<String>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return,
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let name = entry.file_name().to_string_lossy().to_string();
        let path = super::py_join(dir, &name);
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.is_dir() {
            collect_feature_files(&path, out);
        } else if meta.is_file() && name.ends_with(".feature") {
            out.push(path);
        }
    }
}

pub fn run(args: &[String]) -> Result<ScriptResult, ScriptError> {
    need(args, 2, "lg-lint <seed-json> <opts-json>")?;
    let root = super::script_root("lg")?;
    let seed = parse_json(&args[0], "seed json")?;
    super::seed_workspace(&root, &seed)?;
    let opts = parse_json(&args[1], "opts json")?;
    std::env::set_current_dir(&root).map_err(|e| super::py_os_error_for(&e, &root))?;

    // argparse nargs="*" default: no positional -> [opt/cases]
    let paths: Vec<String> = match opts.get("paths") {
        Some(serde_json::Value::Array(items)) if !items.is_empty() => {
            items.iter().map(|v| match v {
                serde_json::Value::String(s) => s.clone(),
                other => crate::utils::py_json::dump(other),
            }).collect()
        }
        _ => vec!["opt/cases".to_string()],
    };
    let manifest = match opts.get("manifest") {
        Some(serde_json::Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => Some("opt/cases/regression.txt".to_string()), // argparse default
    };
    let strict = matches!(opts.get("strict"), Some(serde_json::Value::Bool(true)));

    let result = lint_paths(&paths, manifest.as_deref())?;
    let mut items: Vec<String> = Vec::new();
    for finding in &result.findings {
        let location = match finding.line {
            Some(line) => format!("{}:{}", finding.path, line),
            None => finding.path.clone(),
        };
        items.push(format!("{}: {}: {}", location, finding.severity, finding.message));
    }
    let errors = result.findings.iter().filter(|f| f.severity == "error").count();
    let warnings = result.findings.iter().filter(|f| f.severity == "warning").count();
    let manifest_note = if result.manifest_entries > 0 {
        format!("; manifest entries cross-checked: {}", result.manifest_entries)
    } else {
        "; manifest: not checked".to_string()
    };
    items.push(format!(
        "lint-gherkin: {} file(s) checked, {} error(s), {} warning(s); syntax checker: regex-fallback{}",
        result.files_checked, errors, warnings, manifest_note
    ));
    let mut rc = 0;
    if strict && !result.findings.is_empty() {
        eprintln!("lint-gherkin: --strict: findings above are fatal");
        rc = 1;
    }
    Ok(ScriptResult { items, rc })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_findings_order() {
        let text = "Feature: Bad\n\n  Scenario: Dup title\n    * do stuff\n  Scenario: Dup title\n    * more stuff\n\n  Scenario Outline:\n    When x\n\n  @blocked:data\n  Scenario: Tagged\n    Given y\n";
        let (findings, _titles) = lint_feature_file("feats/bad.feature", text);
        let rendered: Vec<String> = findings.iter().map(|f| {
            let loc = match f.line { Some(l) => format!("{}:{}", f.path, l), None => f.path.clone() };
            format!("{}: {}: {}", loc, f.severity, f.message)
        }).collect();
        assert_eq!(rendered, vec![
            "feats/bad.feature:3: warning: no Given/When/Then step found (heuristic warning only)",
            "feats/bad.feature:5: warning: no Given/When/Then step found (heuristic warning only)",
            "feats/bad.feature:8: error: scenario has no title",
            "feats/bad.feature:11: error: '@blocked:<category>' tag without a '# blocked: <reason>' line below it",
            "feats/bad.feature: error: duplicate scenario title (2 occurrences): 'Dup title'",
        ]);
    }

    #[test]
    fn detached_pair_two_errors() {
        let text = "Feature: Detached\n\n  @blocked:data\n\n  # blocked: reason text\n  Scenario: After blank\n    Given z\n";
        let (findings, _) = lint_feature_file("feats/detached.feature", text);
        let msgs: Vec<String> = findings.iter().map(|f| format!("{}:{}: {}", f.path, f.line.unwrap_or(0), f.message)).collect();
        assert_eq!(msgs, vec![
            "feats/detached.feature:3: '@blocked:<category>' tag is detached from any Scenario line; move the '@blocked:'/'# blocked:' pair directly above the 'Scenario:' line",
            "feats/detached.feature:5: '# blocked:' reason without an '@blocked:<category>' tag above it",
        ]);
    }

    #[test]
    fn empty_step_and_missing_feature() {
        let (findings, _) = lint_feature_file("x.feature", "Scenario: X\nGiven\nWhen ok\n");
        let msgs: Vec<&str> = findings.iter().map(|f| f.message.as_str()).collect();
        assert_eq!(msgs, vec!["no 'Feature:' line found", "empty step ('Given' carries no text)"]);
    }

    #[test]
    fn lookalike_tag_flagged() {
        let text = "Feature: Look\n\n  @block:x\n  Scenario: Look happy\n    Given a\n";
        let (findings, _) = lint_feature_file("f.feature", text);
        assert!(findings.iter().any(|f| f.message.contains("malformed blocked tag '@block:x'")));
    }
}
