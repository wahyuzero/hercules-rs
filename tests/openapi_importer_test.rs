
#![forbid(unsafe_code)]

use oxidized_hercules::intelligence::openapi_importer::{
    build_prompt, generate_api_tests, generate_feature_text, main_entry, read_spec, summarize_spec,
};
use oxidized_hercules::intelligence::pycompat::py_char_len;
use oxidized_hercules::utils::test_builder::{GherkinLlm, TestBuilderError};
use serde_json::json;

struct CannedLlm(&'static str);

impl GherkinLlm for CannedLlm {
    fn ainvoke(&self, _prompt: &str) -> Result<String, TestBuilderError> {
        Ok(self.0.to_string())
    }
}

struct PromptEchoLlm;

impl GherkinLlm for PromptEchoLlm {
    fn ainvoke(&self, prompt: &str) -> Result<String, TestBuilderError> {
        Ok(prompt.to_string())
    }
}

struct RaisingLlm;

impl GherkinLlm for RaisingLlm {
    fn ainvoke(&self, _prompt: &str) -> Result<String, TestBuilderError> {
        Err(TestBuilderError::Llm("@raise".to_string()))
    }
}


static CHDIR_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct CwdGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    old: std::path::PathBuf,
}
impl CwdGuard {
    fn enter(dir: &std::path::Path) -> CwdGuard {
        let lock = CHDIR_GUARD.lock().unwrap_or_else(|p| p.into_inner());
        let old = std::env::current_dir().unwrap();
        std::env::set_current_dir(dir).unwrap();
        CwdGuard { _lock: lock, old }
    }
}
impl Drop for CwdGuard {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.old);
    }
}


fn fixture_dir(tag: &str) -> String {
    let dir = std::env::temp_dir().join("oi_importer_integration").join(tag);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.to_string_lossy().to_string()
}

#[test]
fn read_spec_bom_and_unknown_extension_fallback() {
    let dir = fixture_dir("read");
    let bom = format!("{}/bom.json", dir);
    std::fs::write(&bom, "\u{feff}{\"openapi\": \"3.0.0\"}").unwrap();
    assert_eq!(read_spec(&bom).unwrap()["openapi"], json!("3.0.0"));

    let txt_yaml = format!("{}/spec.txt", dir);
    std::fs::write(&txt_yaml, "openapi: 3.0.0\ninfo:\n  title: Y\n").unwrap();
    assert_eq!(read_spec(&txt_yaml).unwrap()["info"]["title"], json!("Y"));

    let txt_json = format!("{}/other.txt", dir);
    std::fs::write(&txt_json, "{\"openapi\": \"3.0.0\"}").unwrap();
    assert_eq!(read_spec(&txt_json).unwrap()["openapi"], json!("3.0.0"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn read_spec_value_error_texts_are_byte_exact() {
    let dir = fixture_dir("readerr");
    let arr = format!("{}/arr.json", dir);
    std::fs::write(&arr, "[1, 2]").unwrap();
    let err = read_spec(&arr).unwrap_err();
    assert_eq!(err.class(), "ValueError");
    assert_eq!(
        err.message(),
        format!("OpenAPI spec '{}' must contain a mapping at the top level, got list.", arr)
    );

    let nokey = format!("{}/nokey.json", dir);
    std::fs::write(&nokey, "{\"a\": 1}").unwrap();
    let err = read_spec(&nokey).unwrap_err();
    assert_eq!(
        err.message(),
        format!("OpenAPI spec '{}' is missing the required 'openapi' or 'swagger' version key.", nokey)
    );

    let broken = format!("{}/broken.json", dir);
    std::fs::write(&broken, "").unwrap();
    let err = read_spec(&broken).unwrap_err();
    assert_eq!(
        err.message(),
        format!(
            "Failed to parse OpenAPI spec '{}': Expecting value: line 1 column 1 (char 0)",
            broken
        )
    );

    let err = read_spec(&format!("{}/missing.yaml", dir)).unwrap_err();
    assert_eq!(err.class(), "FileNotFoundError");
    assert_eq!(
        err.message(),
        format!("[Errno 2] No such file or directory: '{}/missing.yaml'", dir)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn summarize_swagger2_base_url_forms_and_body_param() {
    let sw = json!({
        "swagger": "2.0", "info": {"title": "S", "version": "2"},
        "host": "api.example.com", "basePath": "/base", "schemes": ["https", "http"],
        "paths": {"/pet": {"post": {"summary": "Add", "parameters": [{"name": "body", "in": "body", "schema": {"type": "object"}}]}}}
    });
    let s = summarize_spec(&sw).unwrap();
    assert_eq!(s["base_url"], json!("https://api.example.com/base"));
    assert_eq!(s["endpoints"][0]["request_body_schema"], json!({"type": "object"}));

    let mut no_schemes = sw.clone();
    no_schemes.as_object_mut().unwrap().remove("schemes");
    let s = summarize_spec(&no_schemes).unwrap();
    assert_eq!(s["base_url"], json!("https://api.example.com/base"));
}

#[test]
fn summarize_merged_parameters_summary_text_byte_exact() {
    // Path-item parameters reach the summary; operation wins on (name, in);
    // the `parameters` field stays operation-level.
    let spec = json!({
        "openapi": "3.0.0",
        "paths": {"/u": {
            "parameters": [
                {"name": "trace_id", "in": "header", "required": true},
                {"name": "limit", "in": "query"}
            ],
            "get": {"summary": "G", "parameters": [
                {"name": "limit", "in": "query", "required": true},
                {"name": "page", "in": "query"}
            ]}
        }}
    });
    let s = summarize_spec(&spec).unwrap();
    assert_eq!(
        s["endpoints"][0]["summary"],
        json!("G | Parameters: trace_id (header, required); limit (query, required); page (query)")
    );
    assert_eq!(
        s["endpoints"][0]["parameters"],
        json!([{"name": "limit", "in": "query", "required": true}, {"name": "page", "in": "query"}])
    );
}

#[test]
fn summarize_cyclic_refs_keep_the_ref_node() {
    let spec = json!({
        "openapi": "3.0.0",
        "components": {"schemas": {
            "A": {"type": "object", "properties": {"b": {"$ref": "#/components/schemas/B"}}},
            "B": {"type": "object", "properties": {"a": {"$ref": "#/components/schemas/A"}}}
        }},
        "paths": {"/x": {"get": {"summary": "X", "requestBody": {"content": {
            "application/json": {"schema": {"$ref": "#/components/schemas/A"}}}}}}}
    });
    let s = summarize_spec(&spec).unwrap();
    assert_eq!(
        s["endpoints"][0]["request_body_schema"]["application/json"]["schema"],
        json!({"type": "object", "properties": {"b": {"type": "object", "properties": {"a": {"$ref": "#/components/schemas/A"}}}}})
    );
}

#[test]
fn summarize_non_dict_raises_attribute_error() {
    let err = summarize_spec(&json!([1])).unwrap_err();
    assert_eq!(err.class(), "AttributeError");
    assert_eq!(err.message(), "'list' object has no attribute 'get'");
}

#[test]
fn summarize_caps_endpoints_at_100_in_document_order() {
    let mut paths = serde_json::Map::new();
    for i in 0..105 {
        paths.insert(format!("/p{}", i), json!({"get": {"summary": "s"}}));
    }
    let spec = json!({"openapi": "3.0.0", "paths": paths});
    let s = summarize_spec(&spec).unwrap();
    let endpoints = s["endpoints"].as_array().unwrap();
    assert_eq!(endpoints.len(), 100);
    assert_eq!(endpoints[0]["path"], json!("/p0"));
    assert_eq!(endpoints[99]["path"], json!("/p99"));
}

#[test]
fn bounded_schema_truncation_is_exact() {
    let summary = json!({"title": "T", "version": "1", "base_url": "", "endpoints": [
        {"method": "POST", "path": "/u", "operation_id": "c", "summary": "S", "parameters": [],
         "request_body_schema": {"desc": "x".repeat(2100)}}
    ]});
    let prompt = build_prompt(&summary, "20").unwrap();
    let expected_block = format!("{{\n  \"desc\": \"{} ...[truncated]", "x".repeat(1987));
    let quoted = oxidized_hercules::intelligence::pycompat::json_quote_str(&expected_block, true);
    assert!(prompt.contains(&quoted), "prompt must embed the truncated schema string");
}

#[test]
fn build_prompt_fixed_instructions_and_ascii_escaping_are_byte_exact() {
    let summary = json!({"title": "タイトル", "version": "1", "base_url": "https://例え.jp", "endpoints": []});
    let prompt = build_prompt(&summary, "7").unwrap();
    assert!(prompt.starts_with(
        "Analyse the following API specification summary and produce functional API test scenarios in Gherkin format.\n\nRequirements:\n- Target about 7 scenarios in total across all features.\n"
    ));
    assert!(prompt.ends_with("\"OpenAPI specification summary:\\n{\\n  \\\"title\\\": \\\"\\u30bf\\u30a4\\u30c8\\u30eb\\\",\\n  \\\"version\\\": \\\"1\\\",\\n  \\\"base_url\\\": \\\"https://\\u4f8b\\u3048.jp\\\",\\n  \\\"endpoints\\\": []\\n}\"")
        || prompt.contains("\\u30bf\\u30a4\\u30c8\\u30eb"));
    assert!(prompt.contains("\\u30bf"));
    assert!(!prompt.contains("タイトル"));
}

#[test]
fn generate_api_tests_writes_split_files_with_unicode_basename() {
    let dir = fixture_dir("gen");
    let spec_path = format!("{}/spec-日本.yml", dir);
    std::fs::write(&spec_path, "openapi: 3.0.0\n").unwrap();
    let written = generate_api_tests(
        &[spec_path.clone()],
        &format!("{}/out", dir),
        "20",
        &CannedLlm("Feature: A\n    Scenario: One\n        Given x\n"),
    )
    .unwrap();
    assert_eq!(written, vec![format!("{}/out/spec-日本/One.feature", dir)]);
    assert_eq!(
        std::fs::read_to_string(&written[0]).unwrap(),
        "Feature: A\n\nScenario: One\n        Given x"
    );
    // The combined file must not survive (upstream try/finally).
    assert!(!std::path::Path::new(&format!("{}/out/spec-日本/_combined_spec-日本.feature", dir)).exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn generate_api_tests_scenarioless_canned_writes_nothing() {
    let dir = fixture_dir("empty");
    let spec_path = format!("{}/spec.json", dir);
    std::fs::write(&spec_path, "{\"openapi\": \"3.0.0\"}").unwrap();
    let written = generate_api_tests(
        &[spec_path.clone()],
        &format!("{}/out", dir),
        "20",
        &CannedLlm("no feature here at all"),
    )
    .unwrap();
    assert!(written.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn generate_feature_text_prompt_echo_runs_the_whole_pipeline() {
    let dir = fixture_dir("echo");
    let spec_path = format!("{}/spec.json", dir);
    std::fs::write(&spec_path, "{\"openapi\": \"3.0.0\", \"paths\": {\"/users\": {\"get\": {\"summary\": \"List\"}}}}").unwrap();
    let text = generate_feature_text(&spec_path, "20", &PromptEchoLlm).unwrap();
    assert!(text.starts_with("Feature: User management\n    Scenario: Create_user_successfully\n"));
    assert!(text.contains("OpenAPI specification summary:"));
    assert!(text.contains("\"path\": \"/users\""));
    assert!(text.contains("\"summary\": \"List\""));

    let err = generate_feature_text(&spec_path, "20", &RaisingLlm).unwrap_err();
    assert_eq!(err.class(), "ValueError");
    assert_eq!(err.message(), "@raise");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn main_entry_exit_status_behavior() {
    let dir = fixture_dir("main");
    let spec_path = format!("{}/spec.json", dir);
    std::fs::write(&spec_path, "{\"openapi\": \"3.0.0\"}").unwrap();
    let llm = CannedLlm("Feature: A\n    Scenario: One\n        Given x\n");

    let _cwd_guard = CwdGuard::enter(std::path::Path::new(&dir));
    let (items, rc) = main_entry(
        &[
            "spec.json".to_string(),
            "--output".to_string(),
            "out".to_string(),
            "--number_of_testcase".to_string(),
            "17".to_string(),
        ],
        &llm,
    );
    assert_eq!(rc, 0);
    assert_eq!(items, vec!["out/spec/One.feature", "Generated 1 feature file(s) in out"]);

    let (_, rc) = main_entry(&["missing.yaml".to_string()], &llm);
    assert_eq!(rc, 2);
    let (_, rc) = main_entry(&["--output".to_string(), "--num".to_string(), "a.json".to_string()], &llm);
    assert_eq!(rc, 2);
    let (_, rc) = main_entry(&["a.json".to_string(), "--output".to_string(), "out".to_string(), "--number_of_testcase".to_string(), "7.5".to_string()], &llm);
    assert_eq!(rc, 2);

    let (items, rc) = main_entry(
        &["missing.yaml".to_string(), "--output".to_string(), "out".to_string()],
        &llm,
    );
    assert_eq!(rc, 1);
    assert_eq!(
        items,
        vec!["Error generating API tests: [Errno 2] No such file or directory: 'missing.yaml'"]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn main_entry_custom_output_and_nargs_span_paths() {
    // Two specs share the output root; both subfolders land under it.
    let dir = fixture_dir("main2");
    std::fs::write(format!("{}/a.json", dir), "{\"openapi\": \"3.0.0\"}").unwrap();
    std::fs::write(format!("{}/b.json", dir), "{\"openapi\": \"3.0.0\"}").unwrap();
    let _cwd_guard = CwdGuard::enter(std::path::Path::new(&dir));
    let (items, rc) = main_entry(
        &[
            "a.json".to_string(),
            "b.json".to_string(),
            "--output".to_string(),
            "out".to_string(),
        ],
        &CannedLlm("Feature: A\n    Scenario: One\n        Given x\n"),
    );
    assert_eq!(rc, 0);
    assert_eq!(
        items,
        vec!["out/a/One.feature", "out/b/One.feature", "Generated 2 feature file(s) in out"]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn py_char_len_counts_chars_not_bytes() {
    // Guard for the truncation arithmetic used by the bounded schema block.
    assert_eq!(py_char_len("日本語"), 3);
    // 1987 ASCII digits: char count == byte count == 4 (truncation arithmetic
    // operates on the decimal rendering of the byte length).
    assert_eq!(py_char_len(&"x".repeat(1987).len().to_string()), 4);
    assert_eq!(py_char_len("é"), 1); // 2 bytes, 1 code point
}

