
use super::{dom, need, parse_json, py_join, py_resolve, ScriptError, ScriptResult};
use serde_json::{Map, Value};

// ---------------------------------------------------------------------------
// script-convention helpers (hand-coded regex equivalents)
// ---------------------------------------------------------------------------

fn parse_version(text: &str) -> Result<Vec<u64>, String> {
    let mut cleaned = text.trim().to_lowercase();
    if let Some(rest) = cleaned.strip_prefix('v') {
        cleaned = rest.to_string();
    }
    let invalid = || format!("invalid version {}: expected dot-separated integers like '10.0'", crate::utils::model_utils::python_repr_str(text));
    if cleaned.is_empty() {
        return Err(invalid());
    }
    for part in cleaned.split('.') {
        if part.is_empty() || !part.chars().all(|c| c.is_ascii_digit()) {
            return Err(invalid());
        }
    }
    Ok(cleaned.split('.').map(|p| p.parse::<u64>().unwrap_or(0)).collect())
}

/// `^v?(\d+(\.\d+)*)\.feature$` -> version tuple.
fn version_file_version(name: &str) -> Option<Vec<u64>> {
    let stem = name.strip_prefix('v').unwrap_or(name);
    let stem = stem.strip_suffix(".feature")?;
    if stem.is_empty() {
        return None;
    }
    for part in stem.split('.') {
        if part.is_empty() || !part.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
    }
    Some(stem.split('.').map(|p| p.parse::<u64>().unwrap_or(0)).collect())
}

/// `^\s*(?:Scenario|Scenario Outline):\s*(.*?)\s*$` -> title.
fn scenario_title(line: &str) -> Option<String> {
    let t = line.trim_start();
    let rest = if let Some(r) = t.strip_prefix("Scenario Outline") { r }
        else if let Some(r) = t.strip_prefix("Scenario") { r }
        else { return None };
    let rest = rest.trim_start();
    let rest = rest.strip_prefix(':')?;
    Some(rest.trim().to_string())
}

/// `^@blocked:([A-Za-z0-9_.-]+)$` on the stripped line.
fn blocked_tag(stripped: &str) -> Option<String> {
    let rest = stripped.strip_prefix("@blocked:")?;
    if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')) {
        return None;
    }
    Some(rest.to_string())
}

/// `(?i)^#\s*blocked:\s*(\S.*?)\s*$` on the stripped line.
fn blocked_reason(stripped: &str) -> Option<String> {
    let rest = stripped.strip_prefix('#')?.trim_start();
    let rest = if rest.len() >= 8 && rest[..8].eq_ignore_ascii_case("blocked:") { &rest[8..] } else { return None };
    let body = rest.trim_start();
    if body.is_empty() { return None; }
    Some(body.trim_end().to_string())
}

/// `(?i)^#\s*blocked\b` on the stripped line.
fn blocked_comment(stripped: &str) -> bool {
    let Some(rest) = stripped.strip_prefix('#') else { return false };
    let rest = rest.trim_start();
    let Some(after) = rest.strip_prefix("blocked") else { return false };
    match after.chars().next() {
        None => true,
        Some(c) => !(c.is_ascii_alphanumeric() || c == '_'),
    }
}

fn type_name_ok(t: &str) -> bool {
    let mut chars = t.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn splitlines(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for c in text.chars() {
        match c {
            '\n' => out.push(std::mem::take(&mut current)),
            '\r' => {}
            other => current.push(other),
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

// ---------------------------------------------------------------------------
// scenario analysis
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub(super) struct BlockedMarker {
    pub(super) category: String,
    reason: String,
    pub(super) line: usize, // 1-based line number of the tag line
}

#[derive(Clone)]
pub(super) struct ScenarioBlock {
    title: String,
    lines: Vec<String>,
    start_line: usize,      // 1-based, first line of the tag/comment run
    scenario_line: usize,   // 1-based, the Scenario: line
    pub(super) blocked: Option<BlockedMarker>,
}

#[derive(Clone)]
struct VersionFile {
    version: Vec<u64>,
    path: String,
}

fn tag_run_start(lines: &[String], scenario_idx: usize) -> usize {
    let mut start = scenario_idx;
    while start > 0 {
        let previous = lines[start - 1].trim();
        if previous.starts_with('@') || previous.starts_with('#') {
            start -= 1;
        } else {
            break;
        }
    }
    start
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

fn assembly_error(message: impl Into<String>) -> ScriptError {
    dom("AssemblyError", message)
}

fn check_detached_blocked_markers(lines: &[String], source: &str) -> Result<(), ScriptError> {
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
        return Err(assembly_error(format!(
            "{source}:{}: {what} is detached from any Scenario line (a blank line between the marker pair and \
             'Scenario:' makes the case run anyway); move the pair directly above the 'Scenario:' line",
            idx + 1
        )));
    }
    Ok(())
}

fn check_legacy_marker(lines: &[String], source: &str) -> Result<(), ScriptError> {
    for (idx, line) in lines.iter().enumerate() {
        let stripped = line.trim();
        if stripped.starts_with('#') && stripped.to_lowercase().contains("not executable") {
            return Err(assembly_error(format!(
                "{source}:{}: legacy free-form marker {}; replace it with '@blocked:<category>' plus '# blocked: <reason>' directly above the scenario",
                idx + 1,
                crate::utils::model_utils::python_repr_str(stripped)
            )));
        }
    }
    Ok(())
}

fn analyze_markers(lines: &[String], run_start: usize, scenario_idx: usize, source: &str) -> Result<Option<BlockedMarker>, ScriptError> {
    let run: Vec<String> = (run_start..scenario_idx).map(|i| lines[i].trim().to_string()).collect();
    let mut tag_idx: Option<usize> = None;
    let mut reason_idx: Option<usize> = None;
    for (offset, entry) in run.iter().enumerate() {
        let lineno = run_start + offset + 1;
        if entry.starts_with('@') {
            let tokens: Vec<&str> = entry.split_whitespace().collect();
            if tokens.len() > 1 {
                if tokens.iter().any(|token| token.to_lowercase().starts_with("@block")) {
                    return Err(assembly_error(format!(
                        "{source}:{lineno}: multiple tags on one line ({}); put each tag on its own line",
                        crate::utils::model_utils::python_repr_str(entry)
                    )));
                }
                continue; // ordinary multi-tag line (e.g. '@ui @desktop'): kept verbatim
            }
            if let Some(token) = tokens.first() {
                if token.to_lowercase().starts_with("@block") && blocked_tag(token).is_none() {
                    return Err(assembly_error(format!(
                        "{source}:{lineno}: malformed blocked tag {}; expected '@blocked:<category>'",
                        crate::utils::model_utils::python_repr_str(token)
                    )));
                }
                if blocked_tag(token).is_some() {
                    if tag_idx.is_some() {
                        return Err(assembly_error(format!("{source}:{lineno}: more than one '@blocked:' tag on one scenario")));
                    }
                    tag_idx = Some(offset);
                }
            }
        } else if entry.starts_with('#') {
            if entry.to_lowercase().contains("not executable") {
                return Err(assembly_error(format!(
                    "{source}:{lineno}: legacy free-form marker {}; use '@blocked:<category>' plus '# blocked: <reason>' directly above the scenario",
                    crate::utils::model_utils::python_repr_str(entry)
                )));
            }
            if blocked_reason(entry).is_some() {
                if reason_idx.is_some() {
                    return Err(assembly_error(format!("{source}:{lineno}: more than one '# blocked:' reason on one scenario")));
                }
                reason_idx = Some(offset);
            } else if blocked_comment(entry) {
                return Err(assembly_error(format!(
                    "{source}:{lineno}: malformed blocked comment {}; expected '# blocked: <reason>'",
                    crate::utils::model_utils::python_repr_str(entry)
                )));
            }
        }
    }
        let Some(tag_offset) = tag_idx else {
            if let Some(reason_offset) = reason_idx {
                return Err(assembly_error(format!(
                    "{source}:{}: '# blocked:' reason without an '@blocked:<category>' tag directly above it",
                    run_start + reason_offset + 1
                )));
            }
            return Ok(None);
        };
    let Some(reason_offset) = reason_idx else {
        return Err(assembly_error(format!(
            "{source}:{}: '# blocked:' reason without an '@blocked:<category>' tag directly above it",
            run_start + tag_offset + 1
        )));
    };
    if reason_offset != tag_offset + 1 || tag_offset + 1 != run.len() - 1 {
        return Err(assembly_error(format!(
            "{source}:{}: '@blocked:<category>' must be immediately followed by a '# blocked: <reason>' line, and the pair must sit directly above the Scenario line",
            run_start + tag_offset + 1
        )));
    }
    let tag_line = &run[tag_offset];
    let reason_line = &run[reason_offset];
    Ok(Some(BlockedMarker {
        category: blocked_tag(tag_line).unwrap_or_default(),
        reason: blocked_reason(reason_line).unwrap_or_default(),
        line: run_start + tag_offset + 1,
    }))
}

/// Split one feature file into (header, blocks) with convention checks.
pub(super) fn find_scenarios(text: &str, source: &str) -> Result<(Vec<String>, Vec<ScenarioBlock>), ScriptError> {
    let lines = splitlines(text);
    check_legacy_marker(&lines, source)?;
    check_detached_blocked_markers(&lines, source)?;

    let mut starts: Vec<(usize, usize, String)> = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if let Some(title) = scenario_title(line) {
            starts.push((idx, tag_run_start(&lines, idx), title));
        }
    }

    let first_run = starts.first().map(|s| s.1).unwrap_or(lines.len());
    let mut header: Vec<String> = lines[..first_run].to_vec();
    while !header.is_empty() && header.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
        header.pop();
    }
    if !header.iter().any(|line| line.trim().starts_with("Feature:")) {
        return Err(assembly_error(format!("{source}: no 'Feature:' line found before the first scenario")));
    }

    let mut blocks: Vec<ScenarioBlock> = Vec::new();
    for (pos, (idx, run_start, title)) in starts.iter().enumerate() {
        let mut end = if pos + 1 < starts.len() { starts[pos + 1].1 } else { lines.len() };
        while end > idx + 1 && lines[end - 1].trim().is_empty() {
            end -= 1;
        }
        blocks.push(ScenarioBlock {
            title: title.clone(),
            lines: lines[*run_start..end].to_vec(),
            start_line: run_start + 1,
            scenario_line: idx + 1,
            blocked: analyze_markers(&lines, *run_start, *idx, source)?,
        });
    }
    Ok((header, blocks))
}

pub(super) fn emit_block_lines(block: &ScenarioBlock) -> Vec<String> {
    let mut out = block.lines.clone();
    if let Some(marker) = &block.blocked {
        let first = marker.line - block.start_line;
        if first < out.len() {
            out.drain(first..(first + 2).min(out.len()));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// discovery + modes
// ---------------------------------------------------------------------------

fn discover_modules(library: &str, types: &[String]) -> Result<Vec<(String, Vec<(String, Vec<VersionFile>)>)>, ScriptError> {
    // sorted types; per type sorted module dirs; version-sorted files (duplicates abort)
    let mut sorted_types: Vec<String> = types.to_vec();
    sorted_types.sort();
    let mut discovered: Vec<(String, Vec<(String, Vec<VersionFile>)>)> = Vec::new();
    for case_type in &sorted_types {
        let type_dir = py_join(library, case_type);
        if !std::fs::metadata(&type_dir).map(|m| m.is_dir()).unwrap_or(false) {
            eprintln!("WARNING __main__: case type directory {type_dir} does not exist; skipping");
            continue;
        }
        let mut module_names: Vec<String> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&type_dir) {
            for entry in rd.filter_map(|e| e.ok()) {
                let name = entry.file_name().to_string_lossy().to_string();
                if entry.metadata().map(|m| m.is_dir()).unwrap_or(false) {
                    module_names.push(name);
                }
            }
        }
        module_names.sort();
        let mut modules: Vec<(String, Vec<VersionFile>)> = Vec::new();
        for module in module_names {
            let module_dir = py_join(&type_dir, &module);
            let mut files: Vec<VersionFile> = Vec::new();
            let mut candidates: Vec<String> = Vec::new();
            if let Ok(rd) = std::fs::read_dir(&module_dir) {
                for entry in rd.filter_map(|e| e.ok()) {
                    candidates.push(entry.file_name().to_string_lossy().to_string());
                }
            }
            candidates.sort();
            for candidate in candidates {
                if let Some(version) = version_file_version(&candidate) {
                    let path = py_join(&module_dir, &candidate);
                    if std::fs::metadata(&path).map(|m| m.is_file()).unwrap_or(false) {
                        files.push(VersionFile { version, path });
                    }
                }
            }
            files.sort_by(|a, b| a.version.cmp(&b.version).then_with(|| a.path.cmp(&b.path)));
            let mut seen: Vec<(Vec<u64>, String)> = Vec::new();
            for item in &files {
                if let Some((_, prev_name)) = seen.iter().find(|(v, _)| *v == item.version) {
                    return Err(assembly_error(format!(
                        "{module_dir}: duplicate version {} vs {}; keep one file per version",
                        item.path.rsplit('/').next().unwrap_or(&item.path),
                        prev_name
                    )));
                }
                seen.push((item.version.clone(), item.path.rsplit('/').next().unwrap_or(&item.path).to_string()));
            }
            if !files.is_empty() {
                modules.push((module, files));
            }
        }
        discovered.push((case_type.clone(), modules));
    }
    Ok(discovered)
}

struct ManifestEntry {
    lineno: usize,
    raw: String,
    case_type: String,
    module: String,
    needle: String,
}

fn parse_manifest(manifest_path: &str) -> Result<Vec<ManifestEntry>, ScriptError> {
    let content = std::fs::read_to_string(manifest_path).map_err(|e| super::py_os_error_for(&e, manifest_path))?;
    let mut entries = Vec::new();
    for (idx, raw) in splitlines(&content).into_iter().enumerate() {
        let line = raw.trim().to_string();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let bad = || {
            assembly_error(format!(
                "{manifest_path}:{}: expected '<type>/<module> :: <scenario-title-substring>', got {}",
                idx + 1,
                crate::utils::model_utils::python_repr_str(&line)
            ))
        };
        let Some((ref_part, needle_part)) = line.split_once("::") else {
            return Err(bad());
        };
        let parts: Vec<&str> = ref_part.trim().split('/').collect();
        let needle = needle_part.trim().to_string();
        if parts.len() != 2 || parts[0].is_empty() || parts[1].is_empty() || needle.is_empty() {
            return Err(bad());
        }
        let case_type = parts[0].to_string();
        let module = parts[1].to_string();
        entries.push(ManifestEntry {
            lineno: idx + 1,
            raw: line,
            case_type,
            module,
            needle,
        });
    }
    Ok(entries)
}

fn read_module_scenarios(files: &[VersionFile]) -> Result<(Option<Vec<String>>, Vec<(usize, ScenarioBlock)>), ScriptError> {
    let mut header: Option<Vec<String>> = None;
    let mut scenarios: Vec<(usize, ScenarioBlock)> = Vec::new();
    for (file_idx, item) in files.iter().enumerate() {
        let text = std::fs::read_to_string(&item.path).map_err(|e| super::py_os_error_for(&e, &item.path))?;
        let (file_header, blocks) = find_scenarios(&text, &item.path)?;
        if header.is_none() && !file_header.is_empty() {
            header = Some(file_header);
        }
        for block in blocks {
            scenarios.push((file_idx, block));
        }
    }
    Ok((header, scenarios))
}

type SuiteTuple = (String, String, Option<Vec<String>>, Vec<ScenarioBlock>);

fn assemble_version_mode(
    library: &str,
    discovered: &[(String, Vec<(String, Vec<VersionFile>)>)],
    version: &[u64],
    include_blocked: bool,
) -> Result<(Vec<SuiteTuple>, Vec<Value>), ScriptError> {
    let wanted_name: Vec<String> = version.iter().map(|v| v.to_string()).collect();
    let wanted = wanted_name.join(".");
    let mut selected: Vec<(String, String, Vec<VersionFile>)> = Vec::new();
    for (case_type, modules) in discovered {
        for (module, files) in modules {
            let exact: Vec<VersionFile> = files
                .iter()
                .filter(|item| item.version == version)
                .map(|item| VersionFile { version: item.version.clone(), path: item.path.clone() })
                .collect();
            if !exact.is_empty() {
                selected.push((case_type.clone(), module.clone(), exact));
            }
        }
    }
    if selected.is_empty() {
        return Err(assembly_error(format!(
            "no case file for version {wanted} under {library} (expected e.g. {library}/<type>/<module>/{wanted}.feature)"
        )));
    }

    let mut suites: Vec<SuiteTuple> = Vec::new();
    let mut excluded: Vec<Value> = Vec::new();
    for (case_type, module, files) in &selected {
        let (header, scenarios) = read_module_scenarios(files)?;
        let mut included: Vec<ScenarioBlock> = Vec::new();
        for (file_idx, block) in scenarios {
            if let Some(marker) = &block.blocked {
                if !include_blocked {
                    let mut record = Map::new();
                    record.insert("type".into(), Value::String(case_type.clone()));
                    record.insert("module".into(), Value::String(module.clone()));
                    record.insert("scenario".into(), Value::String(block.title.clone()));
                    record.insert("category".into(), Value::String(marker.category.clone()));
                    record.insert("reason".into(), Value::String(marker.reason.clone()));
                    record.insert("source_file".into(), Value::String(files[file_idx].path.clone()));
                    record.insert("source_line".into(), Value::Number(serde_json::Number::from(marker.line as i64)));
                    excluded.push(Value::Object(record));
                    continue;
                }
            }
            included.push(block);
        }
        if !included.is_empty() {
            suites.push((case_type.clone(), module.clone(), header, included));
        }
    }
    Ok((suites, excluded))
}

fn assemble_regression_mode(
    manifest_path: &str,
    discovered: &[(String, Vec<(String, Vec<VersionFile>)>)],
    include_blocked: bool,
) -> Result<(Vec<SuiteTuple>, Vec<Value>, usize, usize), ScriptError> {
    let entries = parse_manifest(manifest_path)?;
    let mut available: Vec<String> = Vec::new();
    for (case_type, modules) in discovered {
        for (module, _) in modules {
            available.push(format!("{case_type}/{module}"));
        }
    }
    available.sort();
    for entry in &entries {
        let full = format!("{}/{}", entry.case_type, entry.module);
        if !available.contains(&full) {
            let list = if available.is_empty() { "(none)".to_string() } else { available.join(", ") };
            return Err(assembly_error(format!(
                "{manifest_path}:{}: unknown module '{}'. Existing modules: {list}",
                entry.lineno, full
            )));
        }
    }

    let mut scenarios_by_ref: Vec<(String, String, Vec<VersionFile>, Vec<(usize, ScenarioBlock)>)> = Vec::new();
    let entry_refs: Vec<String> = entries.iter().map(|e| format!("{}/{}", e.case_type, e.module)).collect();
    for (case_type, modules) in discovered {
        for (module, files) in modules {
            let full = format!("{case_type}/{module}");
            if entry_refs.contains(&full) {
                let (_header, scenarios) = read_module_scenarios(files)?;
                scenarios_by_ref.push((case_type.clone(), module.clone(), files.clone(), scenarios));
            }
        }
    }
    let empty_files: Vec<VersionFile> = Vec::new();
    let empty_scenarios: Vec<(usize, ScenarioBlock)> = Vec::new();

    let mut suites: Vec<SuiteTuple> = Vec::new();
    let mut excluded: Vec<Value> = Vec::new();
    // selected: (type, module) -> picked blocks, insertion-ordered
    let mut selected: Vec<(String, String, Vec<(usize, ScenarioBlock)>)> = Vec::new();
    let mut seen_ids: Vec<(String, usize)> = Vec::new();
    for entry in &entries {
        let found = scenarios_by_ref
            .iter()
            .find(|(ct, m, _, _)| ct == &entry.case_type && m == &entry.module);
        let (files, scenarios): (&Vec<VersionFile>, &Vec<(usize, ScenarioBlock)>) = match found {
            Some((_, _, f, s)) => (f, s),
            None => (&empty_files, &empty_scenarios),
        };
        let matched: Vec<(usize, &ScenarioBlock)> = scenarios
            .iter()
            .filter(|(_, block)| block.title.contains(&entry.needle))
            .map(|(file_idx, block)| (*file_idx, block))
            .collect();
        if matched.is_empty() {
            let titles: Vec<String> = scenarios
                .iter()
                .filter(|(_, block)| !block.title.is_empty())
                .map(|(_, block)| crate::utils::model_utils::python_repr_str(&block.title))
                .take(10)
                .collect();
            let hint = if titles.is_empty() { "(no scenarios found)".to_string() } else { titles.join("; ") };
            return Err(assembly_error(format!(
                "{manifest_path}:{}: entry {} matched no scenario in {}/{}. Scenario titles available: {hint}",
                entry.lineno,
                crate::utils::model_utils::python_repr_str(&entry.raw),
                entry.case_type,
                entry.module
            )));
        }
        if matched.iter().all(|(_, block)| block.blocked.is_some()) {
            return Err(assembly_error(format!(
                "{manifest_path}:{}: entry {} only matches blocked case(s); remove the entry or unblock the case -- regression coverage must not point at excluded cases",
                entry.lineno,
                crate::utils::model_utils::python_repr_str(&entry.raw)
            )));
        }
        for (file_idx, block) in matched {
            if block.blocked.is_some() && !include_blocked {
                let mut record = Map::new();
                record.insert("type".into(), Value::String(entry.case_type.clone()));
                record.insert("module".into(), Value::String(entry.module.clone()));
                record.insert("scenario".into(), Value::String(block.title.clone()));
                if let Some(marker) = &block.blocked {
                    record.insert("category".into(), Value::String(marker.category.clone()));
                    record.insert("reason".into(), Value::String(marker.reason.clone()));
                    record.insert("source_line".into(), Value::Number(serde_json::Number::from(marker.line as i64)));
                }
                record.insert("source_file".into(), Value::String(files[file_idx].path.clone()));
                excluded.push(Value::Object(record));
                continue;
            }
            let identity = (files[file_idx].path.clone(), block.start_line);
            if seen_ids.contains(&identity) {
                continue;
            }
            seen_ids.push(identity);
            match selected.iter_mut().find(|(ct, m, _)| ct == &entry.case_type && m == &entry.module) {
                Some((_, _, picked)) => picked.push((file_idx, ScenarioBlock {
                    title: block.title.clone(),
                    lines: block.lines.clone(),
                    start_line: block.start_line,
                    scenario_line: block.scenario_line,
                    blocked: block.blocked.as_ref().map(|mk| BlockedMarker { category: mk.category.clone(), reason: mk.reason.clone(), line: mk.line }),
                })),
                None => selected.push((
                    entry.case_type.clone(),
                    entry.module.clone(),
                    vec![(file_idx, ScenarioBlock {
                        title: block.title.clone(),
                        lines: block.lines.clone(),
                        start_line: block.start_line,
                        scenario_line: block.scenario_line,
                        blocked: block.blocked.as_ref().map(|mk| BlockedMarker { category: mk.category.clone(), reason: mk.reason.clone(), line: mk.line }),
                    })],
                )),
            }
        }
    }

    let mut dropped_duplicates = 0usize;
    let mut sorted_selected: Vec<(String, String, Vec<(usize, ScenarioBlock)>)> = selected;
    sorted_selected.sort_by(|a, b| format!("{}/{}", a.0, a.1).cmp(&format!("{}/{}", b.0, b.1)));
    for (case_type, module, picked) in sorted_selected {
        let mut header: Option<Vec<String>> = None;
        for (file_idx, _) in &picked {
            let path = discovered
                .iter()
                .find_map(|(_, modules)| modules.iter().find(|(m, _)| m == &module).map(|(_, files)| files[*file_idx].path.clone()));
            if let Some(path) = path {
                let text = std::fs::read_to_string(&path).map_err(|e| super::py_os_error_for(&e, &path))?;
                let (file_header, _) = find_scenarios(&text, &path)?;
                if !file_header.is_empty() {
                    header = Some(file_header);
                    break;
                }
            }
        }
        let mut deduped: Vec<ScenarioBlock> = Vec::new();
        let mut seen_titles: Vec<String> = Vec::new();
        for (_, block) in picked {
            if seen_titles.contains(&block.title) {
                dropped_duplicates += 1;
                continue;
            }
            seen_titles.push(block.title.clone());
            deduped.push(block);
        }
        suites.push((case_type, module, header, deduped));
    }
    Ok((suites, excluded, entries.len(), dropped_duplicates))
}

// ---------------------------------------------------------------------------
// materialize + assemble
// ---------------------------------------------------------------------------

struct SuitePlan {
    case_type: String,
    module: String,
    text: String,
    scenario_count: usize,
    test_data_src: Option<String>,
    feature_path: String,
    test_data_path: String,
}

fn copytree(src: &str, dst: &str) -> Result<(), ScriptError> {
    std::fs::create_dir_all(dst).map_err(|e| super::py_os_error_for(&e, dst))?;
    let mut entries: Vec<String> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(src) {
        for e in rd.filter_map(|e| e.ok()) {
            entries.push(e.file_name().to_string_lossy().to_string());
        }
    }
    entries.sort();
    for name in entries {
        let s = py_join(src, &name);
        let d = py_join(dst, &name);
        let meta = std::fs::symlink_metadata(&s).map_err(|e| super::py_os_error_for(&e, &s))?;
        if meta.is_dir() {
            copytree(&s, &d)?;
        } else if meta.is_file() {
            std::fs::copy(&s, &d).map_err(|e| super::py_os_error_for(&e, &s))?;
        }
    }
    Ok(())
}

fn reject_symlinks(directory: &str) -> Result<(), ScriptError> {
    let meta = std::fs::symlink_metadata(directory).map_err(|e| super::py_os_error_for(&e, directory))?;
    if meta.file_type().is_symlink() {
        return Err(assembly_error(format!("symlink not allowed in test_data: {directory}")));
    }
    let mut stack = vec![directory.to_string()];
    while let Some(dir) = stack.pop() {
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for entry in rd.filter_map(|e| e.ok()) {
                let path = py_join(&dir, &entry.file_name().to_string_lossy());
                let m = match std::fs::symlink_metadata(&path) {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                if m.file_type().is_symlink() {
                    return Err(assembly_error(format!("symlink not allowed in test_data: {path}")));
                }
                if m.is_dir() {
                    stack.push(path);
                }
            }
        }
    }
    Ok(())
}

fn materialize(suites: &[SuiteTuple], library: &str, run_dir: &str, dry_run: bool) -> Result<Vec<SuitePlan>, ScriptError> {
    let mut plans: Vec<SuitePlan> = Vec::new();
    for (case_type, module, header, blocks) in suites {
        let header: &[String] = header.as_deref().filter(|h| !h.is_empty()).unwrap_or(&[]);
        let suite_name = format!("{case_type}-{module}");
        let suite_dir = py_join(&py_join(run_dir, "tests"), &suite_name);
        let feature_path = py_join(&py_join(&suite_dir, "input"), &format!("{suite_name}.feature"));
        let mut parts: Vec<String> = vec![header.join("\n")];
        for block in blocks {
            parts.push(emit_block_lines(block).join("\n"));
        }
        let text = format!("{}\n", parts.join("\n\n"));
        let test_data_src_rel = py_join(&py_join(&py_join(library, case_type), module), "test_data");
        let test_data_src = if std::fs::metadata(&test_data_src_rel).map(|m| m.is_dir()).unwrap_or(false) {
            Some(test_data_src_rel)
        } else {
            None
        };
        plans.push(SuitePlan {
            case_type: case_type.clone(),
            module: module.clone(),
            text,
            scenario_count: blocks.len(),
            test_data_src,
            feature_path: feature_path.clone(),
            test_data_path: py_join(&suite_dir, "test_data"),
        });
    }
    if dry_run {
        return Ok(plans);
    }
    // containment guard + symlink guard + stale tests/ removal
    let tests_root = py_resolve(&py_join(run_dir, "tests"));
    for plan in &plans {
        for path in [&plan.feature_path, &plan.test_data_path] {
            let resolved = py_resolve(path);
            if !resolved.starts_with(&tests_root) {
                return Err(assembly_error(format!("materialized path {path} escapes {tests_root}; aborting assembly")));
            }
        }
    }
    for plan in &plans {
        if let Some(src) = &plan.test_data_src {
            reject_symlinks(src)?;
        }
    }
    let stale_tests = py_join(run_dir, "tests");
    let stale_meta = std::fs::symlink_metadata(&stale_tests);
    if stale_meta.as_ref().map(|m| m.file_type().is_symlink()).unwrap_or(false) {
        return Err(assembly_error(format!("{stale_tests} is a symlink; refusing to assemble into it")));
    }
    if stale_meta.as_ref().map(|m| m.is_dir()).unwrap_or(false) {
        std::fs::remove_dir_all(&stale_tests).map_err(|e| super::py_os_error_for(&e, &stale_tests))?;
    }
    for plan in plans.iter() {
        let parent = super::py_dirname(&plan.feature_path).unwrap_or_else(|| ".".to_string());
        std::fs::create_dir_all(&parent).map_err(|e| super::py_os_error_for(&e, &parent))?;
        std::fs::write(&plan.feature_path, &plan.text).map_err(|e| super::py_os_error_for(&e, &plan.feature_path))?;
        if let Some(src) = &plan.test_data_src {
            copytree(src, &plan.test_data_path)?;
        }
    }
    Ok(plans)
}

fn assemble(
    library_arg: &str,
    run_root_arg: &str,
    version: Option<&str>,
    manifest: Option<&str>,
    types: &[String],
    include_blocked: bool,
    dry_run: bool,
) -> Result<(Vec<SuitePlan>, Vec<Value>, Option<usize>, usize, String, String), ScriptError> {
    let library = py_resolve(library_arg);
    if !std::fs::metadata(&library).map(|m| m.is_dir()).unwrap_or(false) {
        return Err(assembly_error(format!("case library not found at {library}")));
    }
    let normalized_types: Vec<String> = types.iter().map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect();
    if normalized_types.is_empty() {
        return Err(assembly_error("--types resolved to an empty set"));
    }
    for case_type in &normalized_types {
        if !type_name_ok(case_type) {
            return Err(assembly_error(format!(
                "invalid case type {}; expected a simple name matching ^[A-Za-z0-9][A-Za-z0-9._-]*$ (no path separators, no leading dot)",
                crate::utils::model_utils::python_repr_str(case_type)
            )));
        }
    }
    let discovered = discover_modules(&library, &normalized_types)?;

    let target;
    let suites;
    let excluded;
    let manifest_entries;
    let dropped_duplicates;
    if let Some(v) = version {
        let parsed = parse_version(v).map_err(assembly_error)?;
        target = parsed.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(".");
        let (s, e) = assemble_version_mode(&library, &discovered, &parsed, include_blocked)?;
        suites = s;
        excluded = e;
        manifest_entries = None;
        dropped_duplicates = 0;
    } else {
        let manifest_path = match manifest {
            Some(m) => py_resolve(m),
            None => return Err(assembly_error("manifest path required for regression mode")),
        };
        target = "regression".to_string();
        let (s, e, entries, dropped) = assemble_regression_mode(&manifest_path, &discovered, include_blocked)?;
        suites = s;
        excluded = e;
        manifest_entries = Some(entries);
        dropped_duplicates = dropped;
    }
    if suites.is_empty() {
        return Err(assembly_error(format!(
            "assembly produced zero suites for target {}; nothing to run",
            crate::utils::model_utils::python_repr_str(&target)
        )));
    }

    let run_dir = py_join(&py_resolve(run_root_arg), &target);
    let plans = materialize(&suites, &library, &run_dir, dry_run)?;

    if !dry_run {
        std::fs::create_dir_all(&run_dir).map_err(|e| super::py_os_error_for(&e, &run_dir))?;
        let mut payload = Map::new();
        payload.insert("schema".into(), Value::String("case-library-blocked/v1".to_string()));
        payload.insert("target".into(), Value::String(target.clone()));
        payload.insert("include_blocked".into(), Value::Bool(include_blocked));
        payload.insert("count".into(), Value::Number(serde_json::Number::from(excluded.len() as i64)));
        payload.insert("excluded".into(), Value::Array(excluded.clone()));
        let blocked_text = format!("{}\n", super::jsonfmt::dump_indent(&Value::Object(payload), true, true));
        let blocked_path = py_join(&run_dir, "blocked.json");
        std::fs::write(&blocked_path, &blocked_text).map_err(|e| super::py_os_error_for(&e, &blocked_path))?;
    }

    let mut out: Vec<String> = Vec::new();
    let prefix = if dry_run { "(dry-run) " } else { "" };
    out.push(format!("{prefix}assembled target '{}' -> {run_dir}", target));
    for plan in &plans {
        let data_note = if plan.test_data_src.is_some() { " + test_data" } else { "" };
        out.push(format!(
            "{prefix}  suite {}-{}: {} scenario(s) -> {}{data_note}",
            plan.case_type, plan.module, plan.scenario_count, plan.feature_path
        ));
    }
    if !excluded.is_empty() {
        out.push(format!("{prefix}excluded (blocked) cases:"));
        for record in &excluded {
            let get = |k: &str| record.get(k).map(py_text).unwrap_or_default();
            out.push(format!(
                "{prefix}  {}/{t} :: {s} [{c}] {r} ({f}:{l})",
                get("type"),
                t = get("module"),
                s = get("scenario"),
                c = get("category"),
                r = get("reason"),
                f = get("source_file"),
                l = get("source_line"),
            ));
        }
    } else if include_blocked {
        out.push(format!("{prefix}blocked cases included by --include-blocked; nothing excluded"));
    }
    if dropped_duplicates > 0 {
        out.push(format!(
            "{prefix}dropped {dropped_duplicates} duplicate scenario(s) with the same title during the regression merge (kept the first occurrence of each)"
        ));
    }
    if let Some(entries) = manifest_entries {
        let unit = if entries == 1 { "manifest entry" } else { "manifest entries" };
        out.push(format!("{prefix}summary: {} suite(s), {} scenario(s), {} excluded, {entries} {unit}",
            plans.len(),
            plans.iter().map(|p| p.scenario_count).sum::<usize>(),
            excluded.len()));
    } else {
        out.push(format!("{prefix}summary: {} suite(s), {} scenario(s), {} excluded",
            plans.len(),
            plans.iter().map(|p| p.scenario_count).sum::<usize>(),
            excluded.len()));
    }
    if dry_run {
        out.push(format!("{prefix}dry-run: no files written"));
    }
    Ok((plans, excluded, manifest_entries, dropped_duplicates, run_dir, out.join("\n") + "\n"))
}

fn py_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => "None".to_string(),
        other => crate::utils::py_json::dump(other),
    }
}


pub fn run(args: &[String]) -> Result<ScriptResult, ScriptError> {
    need(args, 2, "sv-assemble <seed-json> <opts-json>")?;
    let root = super::script_root("sv")?;
    let seed = parse_json(&args[0], "seed json")?;
    super::seed_workspace(&root, &seed)?;
    let opts = parse_json(&args[1], "opts json")?;
    std::env::set_current_dir(&root).map_err(|e| super::py_os_error_for(&e, &root))?;

    let mut cli: Vec<String> = vec!["--library".into(), "cases".into(), "--run-root".into(), "run".into()];
    if let Some(t) = opts.get("types") {
        let t = py_text(t);
        if !t.is_empty() {
            cli.push("--types".into());
            cli.push(t);
        }
    }
    if matches!(opts.get("include_blocked"), Some(Value::Bool(true))) {
        cli.push("--include-blocked".into());
    }
    if matches!(opts.get("dry_run"), Some(Value::Bool(true))) {
        cli.push("--dry-run".into());
    }
    let version_arg: Option<String>;
    let manifest_arg: Option<String>;
    if py_text_opt(opts.get("mode")).as_deref() == Some("regression") {
        version_arg = None;
        manifest_arg = match opts.get("manifest") {
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            _ => None, // `--regression` without a value -> const default path
        };
        cli.push("--regression".into());
        if let Some(m) = &manifest_arg {
            cli.push(m.clone());
        }
    } else {
        manifest_arg = None;
        version_arg = match opts.get("version") {
            Some(Value::String(s)) => Some(s.clone()),
            Some(other) => Some(py_text(other)),
            None => None,
        };
        if let Some(v) = &version_arg {
            cli.push("--version".into());
            cli.push(v.clone());
        }
    }

    // argparse: mutually exclusive group required
    if version_arg.is_none() && manifest_arg.is_none() {
        return Err(dom("SystemExit", "one of the arguments --version --regression is required"));
    }
    let types_list: Vec<String> = match opts.get("types") {
        Some(Value::String(s)) => s.split(',').map(|t| t.to_string()).collect(),
        _ => vec!["api".to_string(), "web".to_string(), "ui".to_string()],
    };

    let (_plans, _excluded, _entries, _dropped, _run_dir, stdout_text) = assemble(
        "cases",
        "run",
        version_arg.as_deref(),
        manifest_arg.as_deref(),
        &types_list,
        matches!(opts.get("include_blocked"), Some(Value::Bool(true))),
        matches!(opts.get("dry_run"), Some(Value::Bool(true))),
    )?;
    let rc = 0;
    let mut items = super::split_output_lines(&stdout_text);
    let rels = super::walk_rel_files(&root, "run");
    items.extend(super::read_rel_files(&root, &rels)?);
    Ok(ScriptResult { items, rc })
}

fn py_text_opt(v: Option<&Value>) -> Option<String> {
    v.map(py_text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_parsing_matches_parse_version() {
        assert_eq!(parse_version("10.0").unwrap(), vec![10, 0]);
        assert_eq!(parse_version(" v10.0 ").unwrap(), vec![10, 0]);
        assert!(parse_version("10.x").is_err());
        assert!(parse_version("").is_err());
        assert_eq!(version_file_version("v1.0.feature").unwrap(), vec![1, 0]);
        assert!(version_file_version("notes.md").is_none());
    }

    #[test]
    fn marker_grammar_matches_analyze() {
        let lines: Vec<String> = ["Feature: A", "", "  @blocked:data", "  # blocked: backend down", "  Scenario: S", "    Given a"]
            .iter().map(|s| s.to_string()).collect();
        let marker = analyze_markers(&lines, 2, 4, "f.feature").unwrap().unwrap();
        assert_eq!(marker.category, "data");
        assert_eq!(marker.reason, "backend down");
        assert_eq!(marker.line, 3);
        // reason without tag aborts
        let bad: Vec<String> = ["Feature: A", "", "  # blocked: r", "  Scenario: S", "    Given a"]
            .iter().map(|s| s.to_string()).collect();
        assert!(analyze_markers(&bad, 2, 3, "f.feature").is_err());
    }

    #[test]
    fn block_emission_strips_marker_pair() {
        let text = "Feature: A\n\n  @blocked:data\n  # blocked: r\n  Scenario: S\n    Given a\n";
        let (_header, blocks) = find_scenarios(text, "f.feature").unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(emit_block_lines(&blocks[0]), vec!["  Scenario: S", "    Given a"]);
    }

    #[test]
    fn suite_text_matches_upstream_join() {
        let text = "Feature: Pets API\n\n  Scenario: Create pet happy\n    Given the api\n    When I post a pet\n    Then status is 200\n";
        let (header, blocks) = find_scenarios(text, "f.feature").unwrap();
        let mut parts: Vec<String> = vec![header.join("\n")];
        for block in &blocks {
            parts.push(emit_block_lines(block).join("\n"));
        }
        assert_eq!(format!("{}\n", parts.join("\n\n")), text);
    }
}
