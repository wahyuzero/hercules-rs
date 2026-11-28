
mod assemble_version;
mod cdp_urls;
mod e2e_gate;
mod json_clearner;
mod jsonfmt;
mod lint_gherkin;
mod llm_scripts;
mod trim_openapi_spec;
mod write_litellm_config;

#[derive(Debug)]
pub enum ScriptError {
    Usage(String),
    Exit(i32, String),
    Domain(String, String),
}

pub struct ScriptResult {
    pub items: Vec<String>,
    pub rc: i32,
}

type ScriptOut = Result<ScriptResult, ScriptError>;

/// Command membership (main.rs run() routes these before the legacy dispatch).
pub fn is_script_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "jc-report"
            | "wl-config"
            | "sv-assemble"
            | "eg-gate"
            | "lg-lint"
            | "tos-trim"
            | "bs-cdp"
            | "lt-cdp"
            | "cj-journey"
            | "gf-functional"
            | "gs-security"
            | "vm-migrate"
    )
}

pub fn run_command(cmd: &str, args: &[String]) -> ScriptOut {
    match cmd {
        "jc-report" => json_clearner::run(args),
        "wl-config" => write_litellm_config::run(args),
        "sv-assemble" => assemble_version::run(args),
        "eg-gate" => e2e_gate::run(args),
        "lg-lint" => lint_gherkin::run(args),
        "tos-trim" => trim_openapi_spec::run(args),
        "bs-cdp" => cdp_urls::run_bs(args),
        "lt-cdp" => cdp_urls::run_lt(args),
        "cj-journey" => llm_scripts::run_cj(args),
        "gf-functional" => llm_scripts::run_gf(args),
        "gs-security" => llm_scripts::run_gs(args),
        "vm-migrate" => llm_scripts::run_vm(args),
        _ => Err(ScriptError::Usage(format!("unknown script command: {cmd}"))),
    }
}


const SCRIPT_TMP_BASE: &str = "/tmp/hercules_workspace";

fn need(args: &[String], n: usize, usage: &str) -> Result<(), ScriptError> {
    if args.len() < n {
        return Err(ScriptError::Usage(usage.to_string()));
    }
    Ok(())
}

fn parse_json(raw: &str, what: &str) -> Result<serde_json::Value, ScriptError> {
    match py_json_parse(raw) {
        Ok(v) => Ok(v),
        Err(err) => Err(ScriptError::Domain(
            "ValueError".to_string(),
            format!("invalid {what}: {}", py_json_decode_error_text(&err, raw)),
        )),
    }
}

// py_json lives behind the crate root; thin aliases keep call sites short.
fn py_json_parse(raw: &str) -> Result<serde_json::Value, crate::utils::py_json::PyJsonError> {
    crate::utils::py_json::parse(raw)
}

fn py_json_decode_error_text(
    err: &crate::utils::py_json::PyJsonError,
    raw: &str,
) -> String {
    crate::utils::py_json::decode_error_text(err, raw)
}

fn dom(class: &str, message: impl Into<String>) -> ScriptError {
    ScriptError::Domain(class.to_string(), message.into())
}

/// `sys.exit(N)` with a string payload returns exit code 1 with the payload on stderr.
fn exit1(message: impl Into<String>) -> ScriptError {
    ScriptError::Exit(1, message.into())
}

/// Typed domain error rendered as an uncaught Python exception (exit status 1,
/// `<Class>: <msg>` on stderr) for script entry points without try/except.
fn uncaught(err: ScriptError) -> ScriptError {
    match err {
        ScriptError::Domain(class, message) => ScriptError::Exit(1, format!("{class}: {message}")),
        other => other,
    }
}

fn script_root(name: &str) -> Result<String, ScriptError> {
    let root = format!("{}/herc_cli_{}", SCRIPT_TMP_BASE, name);
    if std::fs::metadata(&root).map(|m| m.is_dir()).unwrap_or(false) {
        if let Err(err) = std::fs::remove_dir_all(&root) {
            return Err(py_os_error_for(&err, &root));
        }
    }
    if std::fs::create_dir_all(&root).is_err() {
        return Err(dom("OSError", format!("cannot create {root}")));
    }
    Ok(root)
}

fn seed_workspace(root: &str, spec: &serde_json::Value) -> Result<(), ScriptError> {
    let dict = match spec {
        serde_json::Value::Object(m) => m,
        _ => return Err(dom("TypeError", "seed must be an object")),
    };
    if let Some(files) = dict.get("files") {
        let files = match files {
            serde_json::Value::Object(m) => m,
            _ => return Err(dom("TypeError", "seed files must be an object")),
        };
        for (rel, content) in files {
            let content_str = match content {
                serde_json::Value::String(s) => s.clone(),
                _ => return Err(dom("TypeError", "seed file content must be a string")),
            };
            write_seed_file(root, rel, &content_str)?;
        }
    }
    if let Some(dirs) = dict.get("dirs") {
        let dirs = match dirs {
            serde_json::Value::Array(items) => items,
            _ => return Err(dom("TypeError", "seed dirs must be a list")),
        };
        for rel in dirs {
            let rel = match rel {
                serde_json::Value::String(s) => s.clone(),
                _ => return Err(dom("TypeError", "seed dirs entries must be strings")),
            };
            let path = py_join(root, &rel);
            if let Err(err) = std::fs::create_dir_all(&path) {
                return Err(py_os_error_for(&err, &path));
            }
        }
    }
    if let Some(links) = dict.get("links") {
        let links = match links {
            serde_json::Value::Object(m) => m,
            _ => return Err(dom("TypeError", "seed links must be an object")),
        };
        for (rel, target) in links {
            let target = match target {
                serde_json::Value::String(s) => s.clone(),
                _ => return Err(dom("TypeError", "seed file content must be a string")),
            };
            let link_path = py_join(root, rel);
            if let Some(parent) = py_dirname(&link_path) {
                std::fs::create_dir_all(&parent).map_err(|e| py_os_error_for(&e, &parent))?;
            }
            if let Err(err) = std::os::unix::fs::symlink(py_join(root, &target), &link_path) {
                return Err(py_os_error_for(&err, &link_path));
            }
        }
    }
    Ok(())
}

fn write_seed_file(root: &str, rel: &str, content: &str) -> Result<(), ScriptError> {
    let path = py_join(root, rel);
    if let Some(parent) = py_dirname(&path) {
        std::fs::create_dir_all(&parent).map_err(|e| py_os_error_for(&e, &parent))?;
    }
    std::fs::write(&path, crate::utils::py_json::collapse_doubled_nul_for_disk(content))
        .map_err(|e| py_os_error_for(&e, &path))
}

fn walk_rel_files(root: &str, rel: &str) -> Vec<String> {
    let mut out = Vec::new();
    if !std::fs::metadata(py_join(root, rel)).map(|m| m.is_dir()).unwrap_or(false) {
        return out;
    }
    let mut stack = vec![rel.to_string()];
    while let Some(cur) = stack.pop() {
        let dir = py_join(root, &cur);
        let mut names: Vec<String> = match std::fs::read_dir(&dir) {
            Ok(rd) => rd
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().to_string())
                .collect(),
            Err(_) => continue,
        };
        names.sort();
        for name in names {
            let child = if cur.is_empty() { name.clone() } else { format!("{cur}/{name}") };
            let full = py_join(root, &child);
            let meta = std::fs::symlink_metadata(&full);
            if meta.as_ref().map(|m| m.is_dir()).unwrap_or(false) {
                stack.push(child);
            } else if meta.as_ref().map(|m| m.is_file()).unwrap_or(false) {
                out.push(child);
            }
        }
    }
    out.sort();
    out
}

fn read_rel_files(root: &str, rels: &[String]) -> Result<Vec<String>, ScriptError> {
    let mut items = Vec::new();
    let mut sorted: Vec<&String> = rels.iter().collect();
    sorted.sort();
    for rel in sorted {
        let path = py_join(root, rel);
        let content = std::fs::read(&path).map_err(|e| py_os_error_for(&e, &path))?;
        let text = String::from_utf8_lossy(&content).to_string();
        items.push(format!("{rel}\u{1f}{text}"));
    }
    Ok(items)
}

/// Strip one trailing newline so the emit loop does not double-terminate lines.
fn split_output_lines(text: &str) -> Vec<String> {
    if let Some(stripped) = text.strip_suffix('\n') {
        stripped.split('\n').map(|s| s.to_string()).collect()
    } else if text.is_empty() {
        Vec::new()
    } else {
        vec![text.to_string()]
    }
}

/// CPython `os.path.join(base, rel)` for the relative fixtures used here.
fn py_join(base: &str, rel: &str) -> String {
    if rel.is_empty() {
        return base.to_string();
    }
    if rel.starts_with('/') {
        return rel.to_string();
    }
    format!("{base}/{rel}")
}

fn py_dirname(path: &str) -> Option<String> {
    match path.rfind('/') {
        Some(idx) if idx > 0 => Some(path[..idx].to_string()),
        Some(_) => None,
        None => None,
    }
}

/// Resolve paths through symlinks while lexically normalizing missing tail segments.
fn py_resolve(path: &str) -> String {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon.to_string_lossy().to_string();
    }
    let abs = if path.starts_with('/') {
        path.to_string()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => format!("{}/{}", cwd.to_string_lossy(), path),
            Err(_) => path.to_string(),
        }
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in abs.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    format!("/{}", parts.join("/"))
}

/// main.rs `py_os_error_for` equivalent (file handler contract): CPython errno
/// classes with the path interpolated like the reference messages.
fn py_os_error_for(e: &std::io::Error, path: &str) -> ScriptError {
    let class = match e.raw_os_error() {
        Some(2) => "FileNotFoundError",
        Some(20) => "NotADirectoryError",
        Some(17) => "FileExistsError",
        Some(13) => "PermissionError",
        Some(30) => "ReadOnlyFilesystemError",
        _ => "OSError",
    };
    let errno = e.raw_os_error().unwrap_or(0);
    dom(class, format!("[Errno {errno}] {}: '{}'", os_strerror(errno), path))
}

fn os_strerror(errno: i32) -> &'static str {
    match errno {
        2 => "No such file or directory",
        13 => "Permission denied",
        17 => "File exists",
        20 => "Not a directory",
        21 => "Is a directory",
        30 => "Read-only file system",
        _ => "os error",
    }
}

#[doc(hidden)]
pub mod helpers {
    /// json.dumps variants (sv blocked.json / eg summary / bs+lt caps).
    pub fn dump_indent(v: &serde_json::Value, ensure_ascii: bool, sort_keys: bool) -> String {
        super::jsonfmt::dump_indent(v, ensure_ascii, sort_keys)
    }
    pub fn dump_default(v: &serde_json::Value) -> String {
        super::jsonfmt::dump_default(v)
    }
    /// urllib.parse.quote defaults (browserstack/lambda_test URLs).
    pub fn cdp_quote(s: &str) -> String {
        super::cdp_urls::py_quote(s)
    }
    /// Format `lint_gherkin` per-file findings into CLI stdout lines.
    pub fn lint_render(path: &str, text: &str) -> Vec<String> {
        let (findings, _) = super::lint_gherkin::lint_feature_file(path, text);
        findings
            .iter()
            .map(|f| match f.line {
                Some(line) => format!("{}:{}: {}: {}", f.path, line, f.severity, f.message),
                None => format!("{}: {}: {}", f.path, f.severity, f.message),
            })
            .collect()
    }
    /// Invoke `assemble_version::find_scenarios` on inline feature text.
    #[cfg(test)]
    pub struct BlockInfo {
        pub blocked_category: Option<String>,
        pub blocked_line: usize,
    }
    #[cfg(test)]
    pub fn assemble_parse(text: &str) -> (Vec<String>, Vec<BlockInfo>) {
        let (header, blocks) = super::assemble_version::find_scenarios(text, "probe.feature")
            .expect("probe feature parses");
        (
            header,
            blocks
                .iter()
                .map(|b| BlockInfo {
                    blocked_category: b.blocked.as_ref().map(|m| m.category.clone()),
                    blocked_line: b.blocked.as_ref().map(|m| m.line).unwrap_or(0),
                })
                .collect(),
        )
    }
    /// assemble_version suite text join over pre-parsed header + block count
    /// (re-parses the given per-block text to reuse the emit path).
    #[cfg(test)]
    pub fn assemble_text(header: &[String], block_texts: &[&str]) -> String {
        let mut parts: Vec<String> = vec![header.join("\n")];
        for text in block_texts {
            let (_, blocks) = super::assemble_version::find_scenarios(text, "probe.feature").expect("probe block");
            for block in &blocks {
                parts.push(super::assemble_version::emit_block_lines(block).join("\n"));
            }
        }
        format!("{}\n", parts.join("\n\n"))
    }
    /// Round-trip XML through parsing, indentation, and CPython-style serialization.
    #[cfg(test)]
    pub fn e2e_xml_roundtrip(src: &str) -> String {
        let mut root = super::e2e_gate::xml_parse(src).expect("probe xml parses");
        super::e2e_gate::xml_indent(&mut root);
        super::e2e_gate::serialize_document(&root)
    }
    /// Serialize a value using `trim_openapi_spec`'s block YAML emitter.
    pub fn yaml_dump(v: &serde_json::Value) -> String {
        super::trim_openapi_spec::yaml_safe_dump_ordered(v)
    }
    /// Trim an OpenAPI specification by keeping the requested paths and references.
    pub fn tos_trim(spec: &serde_json::Value, exact: &[String], prefixes: &[String]) -> Result<(serde_json::Value, usize), String> {
        super::trim_openapi_spec::trim_spec(spec, exact, prefixes).map_err(|e| match e {
            super::ScriptError::Domain(_, m) => m,
            super::ScriptError::Exit(_, m) => m,
            super::ScriptError::Usage(m) => m,
        })
    }
    pub fn iter_schema_refs(node: &serde_json::Value, out: &mut Vec<String>) {
        super::trim_openapi_spec::iter_refs(node, out)
    }
    pub fn collect_lint_items(spec: &serde_json::Value, roots: Vec<serde_json::Value>) -> Vec<String> {
        super::trim_openapi_spec::collect_schema_refs(spec, roots)
    }
    pub fn llm_split(response: &str) -> (Vec<String>, String) {
        let parts: Vec<&str> = response.split("@@@@").collect();
        let features = super::llm_scripts::split_features(parts.first().copied().unwrap_or(""));
        let cleaned: Vec<String> = features
            .iter()
            .map(|f| f.replace("```", "").replace("gherkin", ""))
            .collect();
        let data = parts.get(1).map(|t| super::llm_scripts::clean_test_data(t)).unwrap_or_default();
        (cleaned, data)
    }
}

#[cfg(test)]
mod cli_script_tests {
    use super::helpers;

    #[test]
    fn assemble_version_grammar_and_text() {
        let text = "Feature: Pets API\n\n  @blocked:data\n  # blocked: backend fixture missing\n  Scenario: Create pet blocked\n    Given the api\n\n  Scenario: Create pet happy\n    Given the api\n    When I post a pet\n";
        let (header, blocks) = helpers::assemble_parse(text);
        assert_eq!(header, vec!["Feature: Pets API"]);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].blocked_category.as_deref(), Some("data"));
        assert_eq!(blocks[0].blocked_line, 3);
        assert_eq!(blocks[1].blocked_category, None);
        let suite = helpers::assemble_text(
            &header,
            &["Feature: Pets API\n\n  Scenario: Create pet happy\n    Given the api\n    When I post a pet\n"],
        );
        assert_eq!(suite, "Feature: Pets API\n\n  Scenario: Create pet happy\n    Given the api\n    When I post a pet\n");
    }

    #[test]
    fn e2e_xml_layer_serialization() {
        let xml = helpers::e2e_xml_roundtrip(
            "<testsuites><testsuite name=\"m\" tests=\"1\"><properties><property name=\"gate.verdict\" value=\"pass\" /></properties><testcase classname=\"c\" name=\"n\"/></testsuite></testsuites>",
        );
        assert!(xml.starts_with("<?xml version='1.0' encoding='utf-8'?>\n"));
        assert!(xml.contains("  <testsuite name=\"m\" tests=\"1\">\n"));
        assert!(xml.contains("    <property name=\"gate.verdict\" value=\"pass\" />\n"));
        assert!(xml.ends_with("</testsuites>"));
    }
}
