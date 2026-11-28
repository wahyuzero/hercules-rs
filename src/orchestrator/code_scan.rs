#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/orchestrator/code_scan/{code_summary,git_diff}.py`
//! — heuristic codebase scanning: project summaries and git diff analysis.
//!
//! Everything is offline and heuristic, combining the code-summary and git-diff
//! helpers exposed by `code_scan`.
//!
//! Ported 1:1 (deterministic surface):
//! - [`generate_code_summary`] — walk a project tree (SKIP_DIRS pruned,
//!   sorted DFS, max file count/size caps) and detect languages, frameworks
//!   (manifest evidence), entry points, HTTP routes (Python decorator and
//!   Express-style call regexes + Next.js pages/app routing), package
//!   managers and test directories, producing the exact upstream dict shape.
//! - [`extract_json_object`] — defensive fenced-JSON extraction from LLM
//!   responses (the pure core of upstream `_extract_json_object`).
//! - [`save_summary`] — JSON persist (indent=2, ensure_ascii like Python).
//! - [`validate_base_ref`], [`get_diff_summary`], [`suggest_test_targets`],
//!   [`changed_file_tokens`] — git diff analysis; `git` runs through
//!   [`std::process::Command`] with a 60 s timeout.
//!
//! EXCLUDED (live-service surface, documented honestly): upstream
//! `enrich_with_llm` — the optional LLM enrichment hook needs the litellm
//! stack and a configured model (`litellm_helper.get_litellm_chat_model`
//! + `langchain_core`); its deterministic prompt-building role is covered by
//! the route-preview builder ([`route_preview_lines`]) that feeds it, and its
//! failure shape (`llm_notes_error`) is documented rather than simulated.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use crate::intelligence::pycompat::{py_repr_str, py_splitlines};

// ---------------------------------------------------------------------------
// code_summary.py — constants (verbatim)
// ---------------------------------------------------------------------------

pub const SKIP_DIRS: [&str; 12] = [
    ".git",
    "node_modules",
    ".venv",
    "venv",
    "dist",
    "build",
    "__pycache__",
    ".next",
    "vendor",
    "target",
    "opt",
    ".hercules",
];

pub const MAX_ROUTES: usize = 200;
pub const ROUTES_PREVIEW_LIMIT: usize = 30;

/// NODE_FRAMEWORK_DEPS: package.json dependency name -> framework name
pub const NODE_FRAMEWORK_DEPS: [(&str, &str); 14] = [
    ("react", "react"),
    ("next", "next"),
    ("vue", "vue"),
    ("nuxt", "nuxt"),
    ("svelte", "svelte"),
    ("@angular/core", "angular"),
    ("express", "express"),
    ("fastify", "fastify"),
    ("@nestjs/core", "nestjs"),
    ("vite", "vite"),
    ("jest", "jest"),
    ("playwright", "playwright"),
    ("@playwright/test", "playwright"),
    ("cypress", "cypress"),
];

pub const PYTHON_FRAMEWORKS: [&str; 6] = [
    "django",
    "flask",
    "fastapi",
    "sqlalchemy",
    "pytest",
    "playwright",
];

/// PACKAGE_MANAGERS: lock/manifest file name -> manager (insertion order).
pub const PACKAGE_MANAGERS: [(&str, &str); 7] = [
    ("package-lock.json", "npm"),
    ("yarn.lock", "yarn"),
    ("pnpm-lock.yaml", "pnpm"),
    ("uv.lock", "uv"),
    ("poetry.lock", "poetry"),
    ("Pipfile", "pipenv"),
    ("Cargo.lock", "cargo"),
];

pub const TEST_DIR_NAMES: [&str; 5] = ["tests", "test", "__tests__", "spec", "e2e"];

pub const ENTRY_POINT_CANDIDATES: [&str; 11] = [
    "main.py",
    "app.py",
    "manage.py",
    "server.py",
    "wsgi.py",
    "asgi.py",
    "index.ts",
    "index.js",
    "src/index.ts",
    "src/main.ts",
    "src/main.js",
];

const CODE_SUFFIXES: [&str; 5] = [".py", ".js", ".jsx", ".ts", ".tsx"];
const PAGE_SUFFIXES: [&str; 4] = [".js", ".jsx", ".ts", ".tsx"];

// Regexes (transcribed 1:1 for the regex crate; no backreferences needed).
fn py_route_re() -> Option<regex::Regex> {
    regex::Regex::new(r#"@(\w+)\.(get|post|put|delete|patch|route|api_route)\(\s*["']([^"']+)"#)
        .ok()
}

fn py_methods_re() -> Option<regex::Regex> {
    regex::Regex::new(r#"methods\s*=\s*\[([^\]]*)\]"#).ok()
}

fn js_route_re() -> Option<regex::Regex> {
    regex::Regex::new(r#"\b(?:app|router)\.(get|post|put|delete|patch|all|use)\(\s*["'`]([^"'`]+)"#)
        .ok()
}

fn quoted_word_re() -> Option<regex::Regex> {
    regex::Regex::new(r#"["'](\w+)["']"#).ok()
}


/// Errors surfaced by this module. `class()` carries the upstream exception
/// class name (`"ValueError"`, `"JSONDecodeError"`).
#[derive(Debug, Clone)]
pub struct CodeScanError {
    class: String,
    message: String,
}

impl CodeScanError {
    pub fn new(class: &str, message: impl Into<String>) -> Self {
        CodeScanError {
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

impl std::fmt::Display for CodeScanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

impl std::error::Error for CodeScanError {}

// ---------------------------------------------------------------------------
// Tree collection (upstream _collect_files)
// ---------------------------------------------------------------------------

/// (posix_relpath, abs_path) pairs, skipping junk dirs and oversized files.
fn collect_files(project_path: &str, max_files: usize, max_file_bytes: u64) -> Vec<(String, String)> {
    let root = PathBuf::from(project_path);
    let mut collected: Vec<(String, String)> = Vec::new();
    if !root.is_dir() {
        return collected;
    }
    walk(&root, &root, &mut collected, max_files, max_file_bytes);
    collected
}

/// os.walk(root) with `dirnames[:] = [d for d in dirnames if d not in
/// SKIP_DIRS]; dirnames.sort()` and per-dir `sorted(filenames)` — a
/// deterministic top-down DFS (files of the dir first, then subdirs in sorted
/// order). Symlinked directories are listed but not descended
/// (followlinks=False).
fn walk(
    dir: &Path,
    root: &Path,
    collected: &mut Vec<(String, String)>,
    max_files: usize,
    max_file_bytes: u64,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut files: Vec<String> = Vec::new();
    for entry in entries.flatten() {
        // os.walk classifies via is_dir() (follows symlinks).
        let is_dir = entry.path().is_dir();
        if is_dir {
            dirs.push(entry.path());
        } else {
            files.push(entry.file_name().to_string_lossy().to_string());
        }
    }
    dirs.retain(|d| {
        !SKIP_DIRS.contains(
            &d.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default()
                .as_str(),
        )
    });
    dirs.sort();
    files.sort();

    let rel_dir = dir
        .strip_prefix(root)
        .map(|p| p.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/"))
        .unwrap_or_default();
    for name in &files {
        let abs_path = dir.join(name);
        let rel = if rel_dir.is_empty() {
            name.clone()
        } else {
            format!("{}/{}", rel_dir, name)
        };
        // Oversized files skipped (getsize OSError -> skip).
        let size = std::fs::metadata(&abs_path).map(|m| m.len());
        match size {
            Ok(size) if size > max_file_bytes => continue,
            Err(_) => continue,
            Ok(_) => {}
        }
        collected.push((rel, abs_path.to_string_lossy().to_string()));
        if collected.len() >= max_files {
            return;
        }
    }
    for subdir in dirs {
        if subdir
            .symlink_metadata()
            .map(|m| m.is_symlink())
            .unwrap_or(true)
        {
            continue; // followlinks=False
        }
        walk(&subdir, root, collected, max_files, max_file_bytes);
        if collected.len() >= max_files {
            return;
        }
    }
}

/// `open(abs_path, encoding="utf-8", errors="replace").read()`; OSError → "".
fn read_text(abs_path: &str) -> String {
    match std::fs::read(abs_path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).to_string(),
        Err(_) => String::new(),
    }
}

/// `json.loads(_read_text(abs_path))`; JSONDecodeError → {}; non-dict → {}.
fn read_json(abs_path: &str) -> Map<String, Value> {
    let text = read_text(abs_path);
    match crate::utils::py_json::parse(&text) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

fn manifest_evidence(framework: &str, manifest_rel: &str) -> String {
    format!("{} ({})", framework, manifest_rel)
}

// ---------------------------------------------------------------------------
// Framework / entry point / route detection
// ---------------------------------------------------------------------------

/// Detect frameworks from manifest files, recording evidence per framework
/// (upstream `_detect_frameworks`). Evidence set → sorted.
fn detect_frameworks(files: &[(String, String)]) -> Vec<String> {
    let mut evidence: HashSet<String> = HashSet::new();
    for (rel, abs_path) in files {
        let name = py_posix_name(rel);
        if name == "package.json" {
            let data = read_json(abs_path);
            // deps.update(dependencies or {}); deps.update(devDependencies or {})
            let mut deps: Vec<(String, Value)> = Vec::new();
            if let Some(Value::Object(map)) = data.get("dependencies") {
                deps.extend(map.iter().map(|(k, v)| (k.clone(), v.clone())));
            }
            if let Some(Value::Object(map)) = data.get("devDependencies") {
                deps.extend(map.iter().map(|(k, v)| (k.clone(), v.clone())));
            }
            for (dep, framework) in NODE_FRAMEWORK_DEPS {
                if deps.iter().any(|(k, _)| *k == dep) {
                    evidence.insert(manifest_evidence(framework, rel));
                }
            }
        } else if name == "requirements.txt" {
            for line in py_splitlines(&read_text(abs_path)) {
                let req = split_requirements_name(&line).to_lowercase();
                if PYTHON_FRAMEWORKS.contains(&req.as_str()) {
                    evidence.insert(manifest_evidence(&req, rel));
                }
            }
        } else if name == "pyproject.toml" {
            let content = read_text(abs_path);
            for framework in PYTHON_FRAMEWORKS {
                // re.search(rf"(?i)\b{re.escape(framework)}\b", content)
                if let Ok(re) = regex::RegexBuilder::new(&format!(r"\b{}\b", regex::escape(framework)))
                    .case_insensitive(true)
                    .build()
                {
                    if re.is_match(&content) {
                        evidence.insert(manifest_evidence(framework, rel));
                    }
                }
            }
        } else if name == "go.mod" {
            evidence.insert(manifest_evidence("go", rel));
        } else if name == "Gemfile" {
            evidence.insert(manifest_evidence("rails", rel));
        } else if name == "pom.xml" || name == "build.gradle" {
            let content = read_text(abs_path).to_lowercase();
            if content.contains("spring") {
                evidence.insert(manifest_evidence("java-spring", rel));
            }
            evidence.insert(manifest_evidence("java", rel));
        } else if name == "composer.json" {
            let data = read_json(abs_path);
            let mut deps: Vec<(String, Value)> = Vec::new();
            if let Some(Value::Object(map)) = data.get("require") {
                deps.extend(map.iter().map(|(k, v)| (k.clone(), v.clone())));
            }
            if let Some(Value::Object(map)) = data.get("require-dev") {
                deps.extend(map.iter().map(|(k, v)| (k.clone(), v.clone())));
            }
            if deps.iter().any(|(k, _)| *k == "laravel/framework") {
                evidence.insert(manifest_evidence("laravel", rel));
            }
            if deps.iter().any(|(k, _)| k.starts_with("symfony/")) {
                evidence.insert(manifest_evidence("symfony", rel));
            }
        }
    }
    let mut sorted_evidence: Vec<String> = evidence.into_iter().collect();
    sorted_evidence.sort();
    sorted_evidence
}

/// `re.split(r"[<>=~!;\[\s]", line.strip(), maxsplit=1)[0]` — the prefix
/// before the first split character.
fn split_requirements_name(line: &str) -> &str {
    let trimmed = line.trim();
    for (idx, c) in trimmed.char_indices() {
        if matches!(c, '<' | '>' | '=' | '~' | '!' | ';' | '[' | ']') || c.is_whitespace() {
            return &trimmed[..idx];
        }
    }
    trimmed
}

/// Detect entry points (upstream `_detect_entry_points`).
fn detect_entry_points(files: &[(String, String)]) -> Vec<String> {
    let rel_files: HashSet<&str> = files.iter().map(|(rel, _)| rel.as_str()).collect();
    let mut entry_points: Vec<String> = Vec::new();
    for candidate in ENTRY_POINT_CANDIDATES {
        if rel_files.contains(candidate) && !entry_points.iter().any(|e| e == candidate) {
            entry_points.push(candidate.to_string());
        }
    }
    for (rel, abs_path) in files {
        if py_posix_name(rel) != "package.json" {
            continue;
        }
        let data = read_json(abs_path);
        let main_field = data.get("main");
        if let Some(Value::String(main)) = main_field {
            if !main.is_empty() && !entry_points.iter().any(|e| e == main) {
                entry_points.push(main.clone());
            }
        }
        let start_cmd = data.get("scripts").and_then(|s| s.as_object()).and_then(|s| s.get("start"));
        if let Some(Value::String(start)) = start_cmd {
            if !start.is_empty() && !entry_points.iter().any(|e| e == start) {
                entry_points.push(start.clone());
            }
        }
    }
    entry_points
}

/// Python route from one source line (upstream `_python_route_from_line`).
fn python_route_from_line(line: &str) -> Option<(String, Option<String>)> {
    let re = py_route_re()?;
    let captures = re.captures(line)?;
    let var = captures.get(1)?.as_str();
    let verb = captures.get(2)?.as_str();
    let route = captures.get(3)?.as_str();
    if !matches!(var.to_lowercase().as_str(), "app" | "router" | "api" | "blueprint" | "bp") {
        return None;
    }
    if matches!(verb, "get" | "post" | "put" | "delete" | "patch") {
        return Some((route.to_string(), Some(verb.to_uppercase())));
    }
    // _PY_METHODS_RE.search(line, match.end())
    let methods_re = py_methods_re()?;
    // re.search(line, match.end()): match from the decorator end onwards.
    let tail_start = captures.get(0).map(|m| m.end()).unwrap_or(0);
    let tail = &line[tail_start.min(line.len())..];
    if let Some(methods_match) = methods_re.captures(tail) {
        let group = methods_match.get(1)?.as_str();
        let word_re = quoted_word_re()?;
        let methods: Vec<String> = word_re
            .captures_iter(group)
            .filter_map(|c| c.get(1).map(|m| m.as_str().to_string()))
            .collect();
        if !methods.is_empty() {
            return Some((
                route.to_string(),
                Some(
                    methods
                        .iter()
                        .map(|m| m.to_uppercase())
                        .collect::<Vec<_>>()
                        .join(", "),
                ),
            ));
        }
    }
    Some((route.to_string(), None))
}

/// JS route from one source line (upstream `_js_route_from_line`).
fn js_route_from_line(line: &str) -> Option<(String, Option<String>)> {
    let re = js_route_re()?;
    let captures = re.captures(line)?;
    let verb = captures.get(1)?.as_str();
    let route = captures.get(2)?.as_str();
    if verb == "use" {
        return Some((route.to_string(), None));
    }
    Some((route.to_string(), Some(verb.to_uppercase())))
}

/// `PurePosixPath(p).suffix` (lowercased) — the last dotted extension of the
/// final component.
fn posix_suffix_lower(name: &str) -> String {
    match name.rfind('.') {
        Some(idx) if idx > 0 => name[idx..].to_lowercase(),
        _ => String::new(),
    }
}

/// `PurePosixPath(p).stem` — final component without its last suffix.
fn posix_stem(name: &str) -> String {
    match name.rfind('.') {
        Some(idx) if idx > 0 => name[..idx].to_string(),
        _ => name.to_string(),
    }
}

/// `PurePosixPath(rel).name` — final path component.
fn py_posix_name(rel: &str) -> String {
    match rel.rfind('/') {
        Some(idx) => rel[idx + 1..].to_string(),
        None => rel.to_string(),
    }
}

/// Derive a route from a Next.js pages/ file or app/**/page.tsx file path
/// (upstream `_nextjs_page_route`).
fn nextjs_page_route(rel: &str) -> Option<String> {
    let parts: Vec<&str> = rel.split('/').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return None;
    }
    let name = parts[parts.len() - 1];
    if parts[0] == "pages" && parts.len() > 1 {
        if name.starts_with('_') || !PAGE_SUFFIXES.contains(&posix_suffix_lower(name).as_str()) {
            return None;
        }
        let mut segments: Vec<String> = parts[1..parts.len() - 1].iter().map(|s| s.to_string()).collect();
        if posix_stem(name) != "index" {
            segments.push(posix_stem(name));
        }
        return Some(if segments.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", segments.join("/"))
        });
    }
    if parts[0] == "app" && parts.len() > 2 && matches!(name, "page.tsx" | "page.js" | "page.jsx") {
        let segments: Vec<String> = parts[1..parts.len() - 1].iter().map(|s| s.to_string()).collect();
        return Some(if segments.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", segments.join("/"))
        });
    }
    None
}

/// Detect HTTP routes (upstream `_detect_routes`).
fn detect_routes(files: &[(String, String)]) -> Vec<Value> {
    let mut routes: Vec<Value> = Vec::new();
    let mut seen: HashSet<(String, Option<String>, String)> = HashSet::new();

    // add(route, method, file) with (route, method, file) dedupe + cap.
    fn add(
        routes: &mut Vec<Value>,
        seen: &mut HashSet<(String, Option<String>, String)>,
        route: &str,
        method: Option<&str>,
        file: &str,
    ) {
        let key = (route.to_string(), method.map(|m| m.to_string()), file.to_string());
        if !seen.contains(&key) && routes.len() < MAX_ROUTES {
            seen.insert(key);
            let mut obj = Map::new();
            obj.insert("route".to_string(), Value::from(route));
            obj.insert(
                "method".to_string(),
                match method {
                    Some(m) => Value::from(m),
                    None => Value::Null,
                },
            );
            obj.insert("file".to_string(), Value::from(file));
            routes.push(Value::Object(obj));
        }
    }

    for (rel, abs_path) in files {
        // suffix = PurePosixPath(rel).suffix.lower()
        let suffix = posix_suffix_lower(&py_posix_name(rel));
        if CODE_SUFFIXES.contains(&suffix.as_str()) {
            for line in py_splitlines(&read_text(abs_path)) {
                if suffix == ".py" {
                    if let Some((route, method)) = python_route_from_line(&line) {
                        add(&mut routes, &mut seen, &route, method.as_deref(), rel);
                    }
                } else if let Some((route, method)) = js_route_from_line(&line) {
                    add(&mut routes, &mut seen, &route, method.as_deref(), rel);
                }
            }
        }
        if let Some(page_route) = nextjs_page_route(rel) {
            add(&mut routes, &mut seen, &page_route, None, rel);
        }
    }
    routes
}

/// Detect package managers (upstream `_detect_package_managers`).
fn detect_package_managers(files: &[(String, String)]) -> Vec<String> {
    let mut found: HashSet<String> = HashSet::new();
    for (rel, _) in files {
        let name = py_posix_name(rel);
        for (file, manager) in PACKAGE_MANAGERS {
            if name == file {
                found.insert(manager.to_string());
            }
        }
    }
    let mut sorted_found: Vec<String> = found.into_iter().collect();
    sorted_found.sort();
    sorted_found
}

/// Detect test directories directly under the project root
/// (upstream `_detect_test_dirs`).
fn detect_test_dirs(project_path: &str) -> Vec<String> {
    TEST_DIR_NAMES
        .iter()
        .filter(|d| Path::new(project_path).join(d).is_dir())
        .map(|d| d.to_string())
        .collect()
}

/// Build the summary text (upstream `_build_summary_text`).
fn build_summary_text(
    project_path: &str,
    languages: &Map<String, Value>,
    total_files: usize,
    frameworks: &[String],
    entry_points: &[String],
    routes: &[Value],
    package_managers: &[String],
) -> String {
    // Counter(languages).most_common(3): the (already suffix-sorted) dict's
    // values ARE the counts; ties keep the sorted-suffix insertion order.
    let mut entries: Vec<(&String, i64)> = languages
        .iter()
        .map(|(ext, count)| (ext, count.as_i64().unwrap_or(0)))
        .collect();
    entries.sort_by(|a, b| b.1.cmp(&a.1)); // stable: ties keep insertion order
    let top_langs = entries
        .iter()
        .take(3)
        .map(|(ext, count)| format!("{} ({})", ext, count))
        .collect::<Vec<_>>()
        .join(", ");
    let mut parts: Vec<String> = Vec::new();
    parts.push(format!(
        "Project at {} contains {} files.",
        project_path, total_files
    ));
    if !top_langs.is_empty() {
        parts.push(format!("Top languages: {}.", top_langs));
    }
    if !frameworks.is_empty() {
        parts.push(format!("Frameworks detected: {}.", frameworks.join(", ")));
    }
    let entry_preview = entry_points
        .iter()
        .take(5)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    let entry_preview = if entry_preview.is_empty() {
        "none".to_string()
    } else {
        entry_preview
    };
    parts.push(format!(
        "Entry points found: {} ({}).",
        entry_points.len(),
        entry_preview
    ));
    parts.push(format!("HTTP routes detected: {}.", routes.len()));
    if !package_managers.is_empty() {
        parts.push(format!("Package managers: {}.", package_managers.join(", ")));
    }
    parts.join(" ")
}

/// Walk a project tree and return a heuristic, LLM-free summary dict
/// (upstream `generate_code_summary`; upstream defaults max_files=5000,
/// max_file_bytes=512_000).
pub fn generate_code_summary(project_path: &str) -> Result<Value, CodeScanError> {
    generate_code_summary_with_limits(project_path, 5000, 512_000)
}

/// Explicit-limits variant (upstream keyword defaults).
pub fn generate_code_summary_with_limits(
    project_path: &str,
    max_files: usize,
    max_file_bytes: u64,
) -> Result<Value, CodeScanError> {
    let files = collect_files(project_path, max_files, max_file_bytes);
    let mut counts: Vec<(String, i64)> = Vec::new();
    let mut suffixes: HashSet<String> = HashSet::new();
    for (rel, _) in &files {
        let suffix = posix_suffix_lower(&py_posix_name(rel));
        if !suffix.is_empty() && suffixes.insert(suffix.clone()) {
            counts.push((suffix, 0));
        }
    }
    counts.sort_by(|a, b| a.0.cmp(&b.0));
    for (rel, _) in &files {
        let suffix = posix_suffix_lower(&py_posix_name(rel));
        if !suffix.is_empty() {
            if let Some(slot) = counts.iter_mut().find(|(s, _)| *s == suffix) {
                slot.1 += 1;
            }
        }
    }
    let mut languages = Map::new();
    for (suffix, count) in &counts {
        languages.insert(suffix.clone(), Value::from(*count));
    }

    let frameworks = detect_frameworks(&files);
    let entry_points = detect_entry_points(&files);
    let routes = detect_routes(&files);
    let package_managers = detect_package_managers(&files);
    let test_dirs = detect_test_dirs(project_path);
    let total_files = files.len();
    let summary_text = build_summary_text(
        project_path,
        &languages,
        total_files,
        &frameworks,
        &entry_points,
        &routes,
        &package_managers,
    );
    let mut out = Map::new();
    out.insert("project_path".to_string(), serde_json::json!(project_path));
    out.insert("generated_at".to_string(), serde_json::json!(utc_now_iso()));
    out.insert("languages".to_string(), Value::Object(languages));
    out.insert("total_files".to_string(), Value::from(total_files));
    out.insert("frameworks".to_string(), Value::Array(frameworks.into_iter().map(Value::String).collect()));
    out.insert("entry_points".to_string(), Value::Array(entry_points.into_iter().map(Value::String).collect()));
    out.insert("routes".to_string(), Value::Array(routes));
    out.insert("package_managers".to_string(), Value::Array(package_managers.into_iter().map(Value::String).collect()));
    out.insert("test_dirs".to_string(), Value::Array(test_dirs.into_iter().map(Value::String).collect()));
    out.insert("summary_text".to_string(), serde_json::json!(summary_text));
    Ok(Value::Object(out))
}

/// `datetime.now(timezone.utc).isoformat()` (shared with session.rs shape).
fn utc_now_iso() -> String {
    let now = chrono::Utc::now();
    use chrono::{Datelike, Timelike};
    let base = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        now.year(),
        now.month(),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    );
    let micros = now.timestamp_subsec_micros();
    if micros == 0 {
        format!("{}+00:00", base)
    } else {
        format!("{}.{:06}+00:00", base, micros)
    }
}

/// Defensively extract a JSON object from an LLM response string
/// (upstream `_extract_json_object`).
pub fn extract_json_object(content: &str) -> Result<Value, CodeScanError> {
    let cleaned = content
        .replace("```json", "")
        .replace("```", "")
        .trim()
        .to_string();
    let parsed = match crate::utils::py_json::parse(&cleaned) {
        Ok(parsed) => parsed,
        Err(_) => {
            // re.search(r"\{.*\}", cleaned, re.DOTALL) — greedy to the LAST }.
            let re = match regex::Regex::new(r"(?s)\{.*\}") {
                Ok(re) => re,
                Err(_) => {
                    return Err(CodeScanError::value(
                        "LLM response does not contain a JSON object",
                    ))
                }
            };
            let Some(found) = re.find(&cleaned) else {
                return Err(CodeScanError::value(
                    "LLM response does not contain a JSON object",
                ));
            };
            // json.loads(match.group(0)) — JSONDecodeError propagates upstream.
            crate::utils::py_json::parse(found.as_str())
                .map_err(|err| {
                    CodeScanError::new(
                        "JSONDecodeError",
                        crate::utils::py_json::decode_error_text(&err, found.as_str()),
                    )
                })?
        }
    };
    if !parsed.is_object() {
        return Err(CodeScanError::value("LLM response JSON is not an object"));
    }
    Ok(parsed)
}

/// Build the route preview lines that feed the (excluded) LLM enrichment
/// hook: `"{method or 'ANY'} {route} ({file})"` for the first
/// ROUTES_PREVIEW_LIMIT routes. The LLM call itself is the documented
/// exclusion of this port.
pub fn route_preview_lines(summary: &Value) -> Vec<String> {
    let routes = summary
        .get("routes")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    routes
        .iter()
        .take(ROUTES_PREVIEW_LIMIT)
        .map(|route| {
            // f"{route['method'] or 'ANY'} ..." — null and "" are falsy.
            let method_raw = route.get("method").and_then(|v| v.as_str()).unwrap_or("");
            let method = if method_raw.is_empty() { "ANY" } else { method_raw };
            let route_path = route.get("route").and_then(|v| v.as_str()).unwrap_or("");
            let file = route.get("file").and_then(|v| v.as_str()).unwrap_or("");
            format!("{} {} ({})", method, route_path, file)
        })
        .collect()
}

/// Persist a summary dict as JSON and return the output path
/// (upstream `save_summary`; json.dump(..., indent=2), ensure_ascii default).
pub fn save_summary(summary: &Value, out_path: &str) -> Result<String, CodeScanError> {
    let parent = py_dirname(&crate::intelligence::pycompat::py_abspath(out_path));
    std::fs::create_dir_all(&parent)
        .map_err(|e| CodeScanError::new("OSError", format!("{}", e)))?;
    let body = crate::intelligence::pycompat::py_json_dumps(summary, Some(2), false, true);
    std::fs::write(out_path, body)
        .map_err(|e| CodeScanError::new("OSError", format!("[Errno {}] {}", e.raw_os_error().unwrap_or(5), e)))?;
    Ok(out_path.to_string())
}

impl CodeScanError {
    /// Python `ValueError`.
    pub fn value(message: impl Into<String>) -> Self {
        CodeScanError::new("ValueError", message)
    }
}

/// `os.path.dirname` (POSIX).
fn py_dirname(p: &str) -> String {
    match p.rfind('/') {
        Some(idx) if idx == 0 => "/".to_string(),
        Some(idx) => p[..idx].to_string(),
        None => String::new(),
    }
}

// ---------------------------------------------------------------------------
// git_diff.py
// ---------------------------------------------------------------------------

pub const GIT_TIMEOUT_SECONDS: u64 = 60;
pub const MAX_STAT_LINES: usize = 40;

const TRACKED_STATUSES: [&str; 4] = ["A", "M", "D", "R"];

/// Top-level directories that carry no feature meaning when deriving "area"
/// tokens.
pub const GENERIC_TOP_DIRS: [&str; 10] = [
    "src",
    "lib",
    "app",
    "test",
    "tests",
    "__tests__",
    "spec",
    "e2e",
    "packages",
    "source",
];

/// `subprocess.CompletedProcess` subset.
#[derive(Debug, Clone)]
pub struct GitCompleted {
    pub args: Vec<String>,
    pub returncode: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Run `git -C <project_path> <args...>` (upstream `_run_git`); spawn errors
/// and timeouts degrade to `CompletedProcess(args, 1, "", str(exc))` exactly
/// like the upstream except-clause. The 60 s timeout is enforced by polling
/// (`subprocess.run(..., timeout=60)`), then killing the child.
fn run_git(project_path: &str, args: &[&str]) -> GitCompleted {
    let args_vec: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    let mut command = std::process::Command::new("git");
    command.arg("-C").arg(project_path).args(args_vec.iter());
    command.stdout(std::process::Stdio::piped());
    command.stderr(std::process::Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(exc) => {
            return GitCompleted {
                args: args_vec,
                returncode: 1,
                stdout: String::new(),
                stderr: format!("{}", exc),
            };
        }
    };
    // Drain pipes concurrently so large diffs cannot deadlock the poller.
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_thread = std::thread::spawn(move || {
        let mut out = Vec::new();
        if let Some(mut pipe) = stdout_pipe {
            use std::io::Read;
            let _ = pipe.read_to_end(&mut out);
        }
        String::from_utf8_lossy(&out).to_string()
    });
    let stderr_thread = std::thread::spawn(move || {
        let mut out = Vec::new();
        if let Some(mut pipe) = stderr_pipe {
            use std::io::Read;
            let _ = pipe.read_to_end(&mut out);
        }
        String::from_utf8_lossy(&out).to_string()
    });

    let deadline = Instant::now() + Duration::from_secs(GIT_TIMEOUT_SECONDS);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout = stdout_thread.join().unwrap_or_default();
                let stderr = stderr_thread.join().unwrap_or_default();
                return GitCompleted {
                    args: args_vec,
                    returncode: status.code().unwrap_or(1),
                    stdout,
                    stderr,
                };
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => {
                // Reap child process on poll failure and report exit code 1.
                let _ = child.wait();
                let stdout = stdout_thread.join().unwrap_or_default();
                let stderr = stderr_thread.join().unwrap_or_default();
                return GitCompleted {
                    args: args_vec,
                    returncode: 1,
                    stdout,
                    stderr,
                };
            }
        }
    }
    // Loop exit without a child exit == deadline hit: kill and degrade to the
    // upstream TimeoutExpired shape (CompletedProcess(args, 1, "", str(exc))).
    let _ = child.kill();
    let _ = child.wait();
    let _ = stdout_thread.join();
    let _ = stderr_thread.join();
    let cmd_repr = format!(
        "['git', '-C', '{}', {}]",
        py_repr_str(project_path),
        args_vec
            .iter()
            .map(|a| py_repr_str(a))
            .collect::<Vec<_>>()
            .join(", ")
    );
    GitCompleted {
        args: args_vec,
        returncode: 1,
        stdout: String::new(),
        stderr: format!(
            "Command '{}' timed out after {} seconds",
            cmd_repr, GIT_TIMEOUT_SECONDS
        ),
    }
}

/// Parse `git diff --name-status` output into {"path", "status"} entries
/// (upstream `_parse_name_status`).
fn parse_name_status(stdout: &str) -> Vec<Value> {
    let mut entries: Vec<Value> = Vec::new();
    for line in py_splitlines(stdout) {
        if line.trim().is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split('\t').collect();
        let status = parts
            .first()
            .and_then(|p| p.chars().next())
            .map(|c| c.to_uppercase().next().unwrap_or(c).to_string())
            .unwrap_or_default();
        // For renames the last field is the new path (R100\told\tnew).
        let path = parts[parts.len() - 1].to_string();
        let mut obj = Map::new();
        obj.insert("path".to_string(), Value::from(path));
        obj.insert("status".to_string(), Value::from(status));
        entries.push(Value::Object(obj));
    }
    entries
}

/// Parse `git status --porcelain` into entries plus an untracked count
/// (upstream `_parse_porcelain`).
fn parse_porcelain(stdout: &str) -> (Vec<Value>, usize) {
    let mut entries: Vec<Value> = Vec::new();
    let mut untracked = 0usize;
    for line in py_splitlines(stdout) {
        if line.trim().is_empty() {
            continue;
        }
        // Porcelain v1 is fixed-width: two status columns, a space, the path
        // (" M f", "M  f", "A  f", "R  old -> new"); splitting on the first
        // space would mangle entries whose index or worktree column is blank.
        if py_char_len(&line) < 4 {
            continue;
        }
        let chars: Vec<char> = line.chars().collect();
        let xy: String = chars[..2].iter().collect();
        let mut path: String = chars[3..].iter().collect();
        if let Some(pos) = path.find(" -> ") {
            path = path[pos + 4..].to_string();
        }
        if xy == "??" {
            untracked += 1;
            let mut obj = Map::new();
            obj.insert("path".to_string(), Value::from(path));
            obj.insert("status".to_string(), Value::from("A"));
            entries.push(Value::Object(obj));
            continue;
        }
        let first = chars[0];
        let code = if first != ' ' { first } else { chars[1] };
        let code = code.to_uppercase().next().unwrap_or(code).to_string();
        if TRACKED_STATUSES.contains(&code.as_str()) {
            let mut obj = Map::new();
            obj.insert("path".to_string(), Value::from(path));
            obj.insert("status".to_string(), Value::from(code));
            entries.push(Value::Object(obj));
        }
    }
    (entries, untracked)
}

/// `len()` in characters (porcelain lines can carry non-ASCII paths).
fn py_char_len(s: &str) -> usize {
    s.chars().count()
}

/// Reject unsafe git base references (leading `-`, whitespace, or control characters).
pub fn validate_base_ref(base_ref: &str) -> Result<String, CodeScanError> {
    let safe_ref_re = regex::Regex::new(r"^[A-Za-z0-9_][A-Za-z0-9_./@^~{}:+-]*$")
        .map_err(|_| CodeScanError::new("ValueError", "internal regex failure"))?;
    let valid = !base_ref.is_empty()
        && !base_ref.starts_with('-')
        && safe_ref_re
            .find(base_ref)
            .map(|m| m.as_str() == base_ref)
            .unwrap_or(false);
    if !valid {
        return Err(CodeScanError::value(format!(
            "Invalid base_ref {}: expected a branch, tag or commit-ish that does not start with '-'.",
            py_repr_str(base_ref)
        )));
    }
    Ok(base_ref.to_string())
}

/// Summarize git changes against `base_ref` plus optional uncommitted work
/// (upstream `get_diff_summary`; upstream defaults base_ref="HEAD~1",
/// include_uncommitted=True).
///
/// Fails with class `"ValueError"` when `project_path` is not inside a git
/// `base_ref` degrades gracefully: a warning is recorded and only
/// uncommitted changes are reported.
pub fn get_diff_summary(project_path: &str, base_ref: &str, include_uncommitted: bool) -> Result<Value, CodeScanError> {
    let base_ref = validate_base_ref(base_ref)?;
    let check = run_git(project_path, &["rev-parse", "--is-inside-work-tree"]);
    if check.returncode != 0 || check.stdout.trim() != "true" {
        return Err(CodeScanError::value(format!(
            "Not a git repository: {}",
            project_path
        )));
    }

    let mut changed_files: Vec<Value> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut untracked = 0usize;

    // extend(entries) — dedupe by (path, status), first occurrence wins.
    fn extend(
        changed_files: &mut Vec<Value>,
        seen: &mut HashSet<(String, String)>,
        entries: Vec<Value>,
    ) {
        for entry in entries {
            let path = entry.get("path").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let status = entry.get("status").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if seen.insert((path.clone(), status.clone())) {
                changed_files.push(entry);
            }
        }
    }

    let name_status = run_git(
        project_path,
        &["diff", "--name-status", &base_ref, "--"],
    );
    let base_valid = name_status.returncode == 0;
    if base_valid {
        extend(&mut changed_files, &mut seen, parse_name_status(&name_status.stdout));
    } else {
        warnings.push(format!(
            "Could not diff against base_ref '{}'; falling back to uncommitted changes only.",
            base_ref
        ));
    }

    if include_uncommitted {
        let status = run_git(project_path, &["status", "--porcelain"]);
        if status.returncode == 0 {
            let (entries, untracked_count) = parse_porcelain(&status.stdout);
            untracked = untracked_count;
            extend(&mut changed_files, &mut seen, entries);
        } else {
            warnings.push(format!("git status failed: {}", status.stderr.trim()));
        }
    }

    let mut counts = Map::new();
    counts.insert("added".to_string(), Value::from(0i64));
    counts.insert("modified".to_string(), Value::from(0i64));
    counts.insert("deleted".to_string(), Value::from(0i64));
    counts.insert("renamed".to_string(), Value::from(0i64));
    counts.insert("untracked".to_string(), Value::from(untracked as i64));
    for entry in &changed_files {
        let status = entry.get("status").and_then(|v| v.as_str()).unwrap_or("");
        let key = match status {
            "A" => "added",
            "M" => "modified",
            "D" => "deleted",
            "R" => "renamed",
            _ => continue,
        };
        let value = counts.get(key).and_then(|v| v.as_i64()).unwrap_or(0);
        counts.insert(key.to_string(), Value::from(value + 1));
    }

    let mut diff_stat = String::new();
    if base_valid {
        let stat = run_git(project_path, &["diff", "--stat", &base_ref, "--"]);
        if stat.returncode == 0 {
            let lines = py_splitlines(&stat.stdout);
            let start = lines.len().saturating_sub(MAX_STAT_LINES);
            diff_stat = lines[start..].join("\n");
        } else {
            warnings.push(format!("git diff --stat failed: {}", stat.stderr.trim()));
        }
    }

    let mut changed_list: Vec<Value> = Vec::new();
    for entry in &changed_files {
        let mut obj = Map::new();
        obj.insert(
            "path".to_string(),
            entry.get("path").cloned().unwrap_or(Value::Null),
        );
        obj.insert(
            "status".to_string(),
            entry.get("status").cloned().unwrap_or(Value::Null),
        );
        changed_list.push(Value::Object(obj));
    }
    // Direct build (same to_value number-token re-validation hazard).
    let mut out = Map::new();
    out.insert("project_path".to_string(), serde_json::json!(project_path));
    out.insert("base_ref".to_string(), serde_json::json!(base_ref));
    out.insert("changed_files".to_string(), Value::Array(changed_list));
    out.insert("counts".to_string(), Value::Object(counts));
    out.insert("diff_stat".to_string(), serde_json::json!(diff_stat));
    out.insert("warnings".to_string(), Value::Array(warnings.into_iter().map(Value::String).collect()));
    Ok(Value::Object(out))
}

/// Derive an "area" token plus matching tokens for a changed file path
/// (upstream `_changed_file_tokens`).
///
/// `auth/login.py` -> area "auth"; generic top dirs (src, tests, ...) are
/// skipped, and files without a directory fall back to their stem.
pub fn changed_file_tokens(path: &str) -> (String, Vec<String>) {
    let norm = path.replace('\\', "/");
    let norm = norm.trim_matches('/').to_string();
    let parts: Vec<String> = norm
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .map(|p| p.to_string())
        .collect();
    // PurePosixPath(norm).stem is the stem of the FINAL component.
    let stem = posix_stem(&py_posix_name(&norm)).to_lowercase();
    let parents: Vec<String> = parts[..parts.len().saturating_sub(1)].to_vec();
    let area = parents
        .iter()
        .map(|p| p.to_lowercase())
        .find(|p| !GENERIC_TOP_DIRS.contains(&p.as_str()))
        .or_else(|| parents.first().map(|p| p.to_lowercase()))
        .unwrap_or_else(|| stem.clone());
    let match_tokens = vec![area.clone(), stem, norm.to_lowercase()];
    (area, match_tokens)
}

/// Map changed files to suggested test targets (upstream
/// `suggest_test_targets`).
///
/// Without `plan_test_cases` returns the sorted, unique area tokens for the
/// changed files. With it, returns the ids of cases whose tags/description/
/// title mention any changed area or path stem.
pub fn suggest_test_targets(diff_summary: &Value, plan_test_cases: Option<&[Value]>) -> Vec<String> {
    let mut areas: Vec<String> = Vec::new();
    let mut match_tokens: Vec<String> = Vec::new();
    let changed = diff_summary
        .get("changed_files")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    for entry in &changed {
        let path = entry.get("path").and_then(|v| v.as_str()).unwrap_or("");
        let (area, tokens) = changed_file_tokens(path);
        if !areas.contains(&area) {
            areas.push(area);
        }
        for token in tokens {
            if !match_tokens.contains(&token) {
                match_tokens.push(token);
            }
        }
    }

    let plan_test_cases = match plan_test_cases {
        None => return sorted_strings(&areas),
        Some(cases) if cases.is_empty() => return sorted_strings(&areas),
        Some(cases) => cases,
    };

    let mut matched: Vec<String> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    for case in plan_test_cases {
        let case_id = case
            .get("id")
            .filter(|v| crate::intelligence::pycompat::py_truthy(v))
            .or_else(|| case.get("case_id").filter(|v| crate::intelligence::pycompat::py_truthy(v)))
            .map(|v| crate::intelligence::pycompat::py_str(v))
            .unwrap_or_default();
        if case_id.is_empty() || seen_ids.contains(&case_id) {
            continue;
        }
        let raw_tags = case.get("tags").filter(|v| crate::intelligence::pycompat::py_truthy(v));
        let tags: Vec<String> = match raw_tags {
            Some(Value::String(s)) => vec![s.clone()],
            Some(Value::Array(items)) => items
                .iter()
                .map(|v| crate::intelligence::pycompat::py_str(v))
                .collect(),
            Some(Value::Object(map)) => map.keys().cloned().collect(),
            _ => Vec::new(),
        };
        // str(case.get("description") or "") / str(case.get("title") or "")
        let description = case
            .get("description")
            .filter(|v| crate::intelligence::pycompat::py_truthy(v))
            .map(|v| crate::intelligence::pycompat::py_str(v))
            .unwrap_or_default();
        let title = case
            .get("title")
            .filter(|v| crate::intelligence::pycompat::py_truthy(v))
            .map(|v| crate::intelligence::pycompat::py_str(v))
            .unwrap_or_default();
        let mut pieces: Vec<String> = tags.clone();
        pieces.push(description);
        pieces.push(title);
        let haystack = pieces.join(" ").to_lowercase();
        if match_tokens.iter().any(|token| haystack.contains(token.as_str())) {
            seen_ids.insert(case_id.clone());
            matched.push(case_id);
        }
    }
    matched
}

fn sorted_strings(values: &[String]) -> Vec<String> {
    let mut out = values.to_vec();
    out.sort();
    out
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn tmpdir(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "herc_codescan_test_{}_{}_{}",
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
    fn generate_code_summary_on_fake_project() {
        let dir = tmpdir("fake");
        std::fs::write(
            dir.join("package.json"),
            json!({"dependencies": {"react": "18"}, "devDependencies": {"jest": "29"}, "main": "src/main.js"})
                .to_string(),
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("src/pages")).unwrap();
        std::fs::write(dir.join("src/main.js"), "const app = require('express');\napp.get('/users', handler);\n").unwrap();
        // The fifth file (no routes of its own; "src/pages/..." is NOT a
        // Next.js page route upstream — only a top-level "pages/" dir is).
        std::fs::write(dir.join("src/pages/index.js"), "export default function Home() {\n  return null;\n}\n").unwrap();
        std::fs::write(dir.join("app.py"), "@app.get(\"/items\")\ndef f(): pass\n\n@bp.post('/submit', methods=['GET', 'POST'])\n").unwrap();
        std::fs::create_dir_all(dir.join("tests")).unwrap();
        std::fs::write(dir.join("requirements.txt"), "flask>=2.0\nrequests\npytest==7\n").unwrap();

        let summary = generate_code_summary(dir.to_str().unwrap()).unwrap();
        let obj = summary.as_object().unwrap();
        assert_eq!(summary["project_path"], json!(dir.to_string_lossy().to_string()));
        assert!(summary["generated_at"].as_str().unwrap().ends_with("+00:00"));
        assert_eq!(summary["total_files"], json!(5));
        // Languages counted by suffix, sorted by suffix.
        assert_eq!(summary["languages"][".js"], json!(2));
        assert_eq!(summary["languages"][".json"], json!(1));
        assert_eq!(summary["languages"][".py"], json!(1));
        assert_eq!(summary["languages"][".txt"], json!(1));
        // Framework evidence: react + jest from package.json, flask + pytest
        // from requirements.txt.
        let frameworks = summary["frameworks"].as_array().unwrap();
        assert!(frameworks.contains(&json!("jest (package.json)")));
        assert!(frameworks.contains(&json!("react (package.json)")));
        assert!(frameworks.contains(&json!("flask (requirements.txt)")));
        assert!(frameworks.contains(&json!("pytest (requirements.txt)")));
        // Entry points: upstream candidates matching the fixture are app.py and
        // src/main.js (candidates run first); package.json "main" is
        // "src/main.js" and dedupes against the candidate (upstream
        // _detect_entry_points order: app.py, then src/main.js).
        let entry_points = summary["entry_points"].as_array().unwrap();
        assert_eq!(entry_points.len(), 2);
        assert_eq!(entry_points[0], json!("app.py"));
        assert_eq!(entry_points[1], json!("src/main.js"));
        // Routes in file-walk order (app.py before src/main.js): the two
        // Python routes first, then the JS one. Upstream returns the verb for
        // @bp.post immediately ("POST"); the methods=[...] clause is only
        // consulted for @*.route/@*.api_route decorators.
        let routes = summary["routes"].as_array().unwrap();
        assert_eq!(routes.len(), 3);
        assert_eq!(routes[0]["route"], json!("/items"));
        assert_eq!(routes[0]["method"], json!("GET"));
        assert_eq!(routes[1]["route"], json!("/submit"));
        assert_eq!(routes[1]["method"], json!("POST"));
        assert_eq!(routes[2]["route"], json!("/users"));
        assert_eq!(routes[2]["method"], json!("GET"));
        // Package managers + test dirs.
        assert_eq!(summary["package_managers"], json!([]));
        assert_eq!(summary["test_dirs"], json!(["tests"]));
        // Summary text assembled from the parts.
        let text = summary["summary_text"].as_str().unwrap();
        assert!(text.contains(&format!("Project at {} contains 5 files.", dir.to_string_lossy())));
        // most_common(3): .js (2) first; equal counts keep the suffix-sorted
        // dict order, so .json and .py fill the top-3.
        assert!(text.contains("Top languages: .js (2), .json (1), .py (1)."));
        assert!(text.contains("Entry points found: 2 (app.py, src/main.js)."));
        assert!(text.contains("HTTP routes detected: 3."));
        let _ = obj;
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn generate_code_summary_caps_and_size_limit() {
        let dir = tmpdir("caps");
        for i in 0..6 {
            std::fs::write(dir.join(format!("f{}.py", i)), b"x").unwrap();
        }
        std::fs::write(dir.join("big.py"), vec![b'a'; 600_000]).unwrap();
        // max_files=5 keeps the first 5 sorted files.
        let summary = generate_code_summary_with_limits(dir.to_str().unwrap(), 5, 512_000).unwrap();
        assert_eq!(summary["total_files"], json!(5));
        // max_file_bytes filters the oversized file.
        let summary2 = generate_code_summary_with_limits(dir.to_str().unwrap(), 5000, 512_000).unwrap();
        assert_eq!(summary2["total_files"], json!(6));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn generate_code_summary_empty_dir_and_skip_dirs() {
        let dir = tmpdir("empty");
        let summary = generate_code_summary(dir.to_str().unwrap()).unwrap();
        assert_eq!(summary["total_files"], json!(0));
        assert_eq!(summary["summary_text"], json!(format!(
            "Project at {} contains 0 files. Entry points found: 0 (none). HTTP routes detected: 0.",
            dir.to_string_lossy()
        )));
        // SKIP_DIRS pruned: files under node_modules/target/.git invisible.
        std::fs::create_dir_all(dir.join("node_modules/react")).unwrap();
        std::fs::write(dir.join("node_modules/react/index.js"), b"").unwrap();
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::write(dir.join("target/out.js"), b"").unwrap();
        let summary2 = generate_code_summary(dir.to_str().unwrap()).unwrap();
        assert_eq!(summary2["total_files"], json!(0));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn save_summary_roundtrip() {
        let dir = tmpdir("save");
        let summary = json!({"languages": {".py": 2}, "routes": [], "note": "héllo"});
        let out = dir.join("nested/summary.json");
        let path = save_summary(&summary, out.to_str().unwrap()).unwrap();
        assert_eq!(path, out.to_string_lossy());
        let content = std::fs::read_to_string(&out).unwrap();
        // indent=2, ensure_ascii escapes non-ASCII (json.dump default).
        assert!(content.contains("\"languages\": {\n    \".py\": 2\n  }"));
        assert!(content.contains("h\\u00e9llo"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn extract_json_object_defensive() {
        let parsed = extract_json_object("```json\n{\"notes\": \"ok\", \"testable_areas\": [\"a\"]}\n```").unwrap();
        assert_eq!(parsed["notes"], json!("ok"));
        // Fenced without the json tag + surrounding text.
        let parsed2 = extract_json_object("Sure!\n{\"notes\": \"n\"}\nDone.").unwrap();
        assert_eq!(parsed2["notes"], json!("n"));
        // No object at all -> ValueError.
        let err = extract_json_object("no json here").unwrap_err();
        assert_eq!(err.class(), "ValueError");
        assert_eq!(err.message(), "LLM response does not contain a JSON object");
        // Non-object JSON -> ValueError.
        let err2 = extract_json_object("[1, 2]").unwrap_err();
        assert_eq!(err2.message(), "LLM response JSON is not an object");
        // Greedy brace match with invalid JSON inside -> JSONDecodeError.
        let err3 = extract_json_object("{bad json}").unwrap_err();
        assert_eq!(err3.class(), "JSONDecodeError");
    }

    #[test]
    fn route_preview_lines_for_enrichment() {
        let summary = json!({
            "routes": [
                {"route": "/a", "method": "GET", "file": "app.py"},
                {"route": "/b", "method": null, "file": "m.js"}
            ]
        });
        let lines = route_preview_lines(&summary);
        assert_eq!(lines, vec!["GET /a (app.py)", "ANY /b (m.js)"]);
    }

    #[test]
    fn parse_name_status_and_porcelain() {
        let entries = parse_name_status("M\told.py\nA\tnew.py\nR100\told.js\tnew.js\nD\tdel.py\n");
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0]["status"], json!("M"));
        assert_eq!(entries[2]["path"], json!("new.js"));
        assert_eq!(entries[2]["status"], json!("R"));

        let (entries2, untracked) = parse_porcelain(" M f\nM  g\nA  h\n?? new_dir\nR  old -> new\n");
        assert_eq!(untracked, 1);
        assert_eq!(entries2.len(), 5);
        assert_eq!(entries2[0], json!({"path": "f", "status": "M"}));
        assert_eq!(entries2[4], json!({"path": "new", "status": "R"}));
        // Short lines skipped.
        let (entries3, untracked3) = parse_porcelain("ab\nok\n");
        assert!(entries3.is_empty());
        assert_eq!(untracked3, 0);
    }

    #[test]
    fn validate_base_ref_accepts_and_rejects() {
        for good in ["HEAD~1", "main", "origin/dev", "v1.2.3", "a@{1}", "abc^~", "feature_2"] {
            assert_eq!(validate_base_ref(good).unwrap(), good);
        }
        for bad in ["", "-main", "--output=/tmp/x", "has space", "weird;char", "tab\tchar"] {
            let err = validate_base_ref(bad).unwrap_err();
            assert_eq!(err.class(), "ValueError");
            assert!(err.message().starts_with(&format!("Invalid base_ref {}", py_repr_str(bad))));
            assert!(err.message().ends_with("expected a branch, tag or commit-ish that does not start with '-'."));
        }
    }

    #[test]
    fn changed_file_tokens_generic_dirs_and_stem_fallback() {
        let (area, tokens) = changed_file_tokens("auth/login.py");
        assert_eq!(area, "auth");
        assert_eq!(tokens, vec!["auth", "login", "auth/login.py"]);
        // Generic top dirs are skipped.
        let (area2, _) = changed_file_tokens("src/auth/login.py");
        assert_eq!(area2, "auth");
        // All-generic: falls back to the first parent.
        let (area3, _) = changed_file_tokens("src/lib/x.py");
        assert_eq!(area3, "src");
        // No directory: stem fallback.
        let (area4, tokens4) = changed_file_tokens("README.md");
        assert_eq!(area4, "readme");
        assert!(tokens4.contains(&"readme".to_string()));
        // Windows separators + dots normalized.
        let (area5, _) = changed_file_tokens("pkg\\sub\\mod.py");
        assert_eq!(area5, "pkg");
    }

    #[test]
    fn suggest_test_targets_without_plan_sorts_areas() {
        let diff = json!({"changed_files": [
            {"path": "auth/login.py", "status": "M"},
            {"path": "src/billing/invoice.py", "status": "A"},
            {"path": "README.md", "status": "M"}
        ]});
        let targets = suggest_test_targets(&diff, None);
        assert_eq!(targets, vec!["auth", "billing", "readme"]);
    }

    #[test]
    fn suggest_test_targets_with_plan_matches_tokens() {
        let diff = json!({"changed_files": [{"path": "auth/login.py", "status": "M"}]});
        let plan = vec![
            json!({"id": "TC1", "tags": ["auth"], "description": "login flow works"}),
            json!({"case_id": "TC2", "title": "unrelated checkout"}),
            json!({"id": "", "tags": ["skipped: no id"]}),
            json!({"id": "TC1", "tags": "auth"}), // duplicate id skipped
        ];
        let matched = suggest_test_targets(&diff, Some(&plan));
        assert_eq!(matched, vec!["TC1"]);
    }

    #[test]
    fn get_diff_summary_rejects_non_repo_and_bad_refs() {
        // Empty dir is not a git repo.
        let dir = tmpdir("norepo");
        let err = get_diff_summary(dir.to_str().unwrap(), "HEAD~1", true).unwrap_err();
        assert_eq!(err.class(), "ValueError");
        assert!(err.message().starts_with("Not a git repository:"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn get_diff_summary_on_a_real_repo() {
        let dir = tmpdir("repo");
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .output()
                .unwrap();
            (
                out.status.code().unwrap_or(1),
                String::from_utf8_lossy(&out.stdout).to_string(),
            )
        };
        let _ = git(&["init"]);
        let _ = git(&["config", "user.email", "t@example.com"]);
        let _ = git(&["config", "user.name", "t"]);
        std::fs::write(dir.join("a.py"), "print(1)\n").unwrap();
        let _ = git(&["add", "a.py"]);
        let _ = git(&["commit", "-m", "init"]);
        std::fs::write(dir.join("a.py"), "print(2)\n").unwrap();
        std::fs::write(dir.join("new_file.py"), "print(3)\n").unwrap();
        let summary = get_diff_summary(dir.to_str().unwrap(), "HEAD", true).unwrap();
        let changed = summary["changed_files"].as_array().unwrap();
        let paths: Vec<&str> = changed
            .iter()
            .map(|e| e["path"].as_str().unwrap_or(""))
            .collect();
        assert!(paths.contains(&"a.py"));
        assert!(paths.contains(&"new_file.py"));
        let counts = &summary["counts"];
        assert_eq!(counts["untracked"], json!(1));
        assert_eq!(counts["modified"], json!(1));
        // diff_stat present against HEAD.
        assert!(summary["diff_stat"].as_str().unwrap().contains("a.py"));
        let summary2 = get_diff_summary(dir.to_str().unwrap(), "no-such-ref-xyz", true).unwrap();
        let warnings = summary2["warnings"].as_array().unwrap();
        assert!(warnings[0].as_str().unwrap().contains("Could not diff against base_ref 'no-such-ref-xyz'"));
        assert_eq!(summary2["counts"]["untracked"], json!(1));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
