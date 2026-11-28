//! Unit tests for `oxidized_hercules::utils::mcp_helpers`.

#![forbid(unsafe_code)]

use oxidized_hercules::utils::mcp_helpers::*;
use serde_json::json;
use std::sync::Mutex;

// Env-mutating tests must not race (cargo runs tests in parallel threads and
// these helpers read env per call, like upstream).
static ENV_LOCK: Mutex<()> = Mutex::new(());

// ── compute_exit_code (__main__.py) ──────────────────────────────────────────

#[test]
fn exit_code_empty_and_null_summaries() {
    assert_eq!(compute_exit_code(&json!([])).unwrap(), 0);
    assert_eq!(compute_exit_code(&json!(null)).unwrap(), 0);
    assert_eq!(compute_exit_code(&json!([{}])).unwrap(), 0);
}

#[test]
fn exit_code_failed_or_errors() {
    assert_eq!(compute_exit_code(&json!([{"failed": 1, "errors": 0}])).unwrap(), 1);
    assert_eq!(compute_exit_code(&json!([{"failed": 0, "errors": 2}])).unwrap(), 1);
    assert_eq!(
        compute_exit_code(&json!([{"failed": 0}, {"failed": 0, "errors": 0}, {"failed": 3}]))
            .unwrap(),
        1
    );
}

#[test]
fn exit_code_bool_and_float_semantics() {
    assert_eq!(compute_exit_code(&json!([{"failed": true}])).unwrap(), 1);
    assert_eq!(compute_exit_code(&json!([{"failed": 1.5}])).unwrap(), 1);
    assert_eq!(compute_exit_code(&json!([{"failed": 0.0}])).unwrap(), 0);
}

#[test]
fn exit_code_type_and_attribute_errors() {
    let err = compute_exit_code(&json!([{"failed": "2"}])).unwrap_err();
    assert_eq!(err.class(), "TypeError");
    assert_eq!(err.message(), "'>' not supported between instances of 'str' and 'int'");
    let err = compute_exit_code(&json!([{"failed": null}])).unwrap_err();
    assert_eq!(err.message(), "'>' not supported between instances of 'NoneType' and 'int'");
    let err = compute_exit_code(&json!([123])).unwrap_err();
    assert_eq!(err.class(), "AttributeError");
    assert_eq!(err.message(), "'int' object has no attribute 'get'");
}

// ── classification transform + file write (__main__.py) ─────────────────────

const UNCLASSIFIED: &str = "Unclassified (auto-classification pending)";

#[test]
fn classification_transform_replaces_all_placeholders() {
    assert_eq!(
        classification_transform(&format!("pre {UNCLASSIFIED} mid {UNCLASSIFIED} post\n"), "MD"),
        "pre MD mid MD post\n"
    );
}

#[test]
fn classification_transform_append_path() {
    assert_eq!(
        classification_transform("# Bundle\ntail\n", "MD"),
        "# Bundle\ntail\n\n## Classification\n\nMD\n"
    );
    assert_eq!(
        classification_transform("# Bundle\ntail", "MD"),
        "# Bundle\ntail\n\n## Classification\n\nMD\n"
    );
    assert_eq!(classification_transform("", "MD"), "\n\n## Classification\n\nMD\n");
}

#[test]
fn classification_write_swallow_missing_bundle() {
    // Missing bundle paths are ignored cleanly without creating parent directories.
    let missing = "/tmp/mcp_helpers_missing_bundle_no_such_dir/x.md";
    write_classification_into_bundle(missing, "MD");
    assert!(std::fs::metadata(missing).is_err());
}

#[test]
fn classification_write_replaces_in_place() {
    let path = std::env::temp_dir().join(format!("mcp_helpers_test_bc_{}.md", std::process::id()));
    std::fs::write(&path, format!("# B\n\n{UNCLASSIFIED}\n")).unwrap();
    write_classification_into_bundle(path.to_str().unwrap(), "### Classification: A\n- x");
    let got = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(&path).ok();
    assert_eq!(got, "# B\n\n### Classification: A\n- x\n");
}


#[test]
fn banner_bytes_exact() {
    assert_eq!(
        print_banner(),
        "\n #######   //  ########\n   ###    //        ##\n   ###   //___     ##\n   ###      //   ##\n   ###     //   ##\n   ###    //   #########\n\n"
    );
}

// ── PRD source (mcp_server.py) ───────────────────────────────────────────────

#[test]
fn normalize_prd_source_cases() {
    assert_eq!(normalize_prd_source(None), "");
    assert_eq!(normalize_prd_source(Some("")), "");
    assert_eq!(normalize_prd_source(Some("  http://X  ")), "http://X");
    assert_eq!(normalize_prd_source(Some("HTTP://Example.COM/a")), "http://Example.COM/a");
    assert_eq!(normalize_prd_source(Some("ftp://x")), "ftp://x");
}

#[test]
fn is_prd_url_case_sensitive() {
    assert!(is_prd_url("http://a"));
    assert!(is_prd_url("https://a"));
    assert!(!is_prd_url("HTTP://a"));
    assert!(!is_prd_url("https:/a"));
    assert!(!is_prd_url(""));
}

#[test]
fn prd_url_credentials_error_cases() {
    const MSG: &str = "prd_path URLs must not embed credentials (user:password@host); pass a public URL, or a token via a query parameter the host accepts.";
    assert_eq!(prd_url_credentials_error("http://example.com/f.md"), None);
    assert_eq!(prd_url_credentials_error("http://user:pw@example.com/f"), Some(MSG.to_string()));
    assert_eq!(prd_url_credentials_error("http://@example.com/f"), Some(MSG.to_string()));
    assert_eq!(prd_url_credentials_error("https://h/u?token=x"), None);
    // invalid IPv6 -> upstream ValueError fallback branch, no '@' in segment
    assert_eq!(prd_url_credentials_error("http://[::1/x"), None);
    assert_eq!(prd_url_credentials_error("http://h/a@b"), None);
    assert_eq!(prd_url_credentials_error("http://u@h:badport/x"), Some(MSG.to_string()));
}

// ── display / scrub (mcp_server.py) ──────────────────────────────────────────

fn with_testzeus_root<T>(root: &str, f: impl FnOnce() -> T) -> T {
    // ENV_LOCK because cargo test runs tests on parallel threads.
    let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    std::env::set_var("TESTZEUS_ROOT", root);
    let out = f();
    std::env::remove_var("TESTZEUS_ROOT");
    out
}

#[test]
fn display_path_root_relative_and_basename_fallback() {
    with_testzeus_root("/tmp/testzeus_root", || {
        assert_eq!(display_path("/tmp/testzeus_root/opt/output/x.md"), "opt/output/x.md");
        assert_eq!(display_path("/tmp/testzeus_root/opt/output"), "opt/output");
        assert_eq!(display_path("/tmp/testzeus_root"), ".");
        assert_eq!(display_path("/tmp/testzeus_root/outside/q.md"), "outside/q.md");
        assert_eq!(display_path("/a/b/c.txt"), "c.txt"); // outside -> basename
        assert_eq!(display_path("b.txt"), "b.txt");
        assert_eq!(display_path(""), "");
        assert_eq!(display_path("rel/ative.md"), "ative.md");
        assert_eq!(display_path("/tmp/testzeus_root/uni\u{e9}/x.md"), "uni\u{e9}/x.md");
    });
}

#[test]
fn display_optional_and_display_prd() {
    with_testzeus_root("/tmp/testzeus_root", || {
        assert_eq!(display_optional(None), None);
        assert_eq!(display_optional(Some("")), None);
        assert_eq!(display_optional(Some("/tmp/testzeus_root/opt/output/x.md")).unwrap(), "opt/output/x.md");
        assert_eq!(display_prd(""), "");
        assert_eq!(display_prd("https://h/f.md?token=secret"), "https://h/f.md?token=[REDACTED]");
        assert_eq!(display_prd("http://[bad"), "http://[bad");
    });
}

#[test]
fn replace_path_prefix_keep_sep_true() {
    assert_eq!(replace_path_prefix("/app/x /application/x", "/app", "ROOT", true), "ROOTx /application/x");
    assert_eq!(replace_path_prefix("home/u/app/x app/y", "app", "@", true), "home/u/@x @y");
}

#[test]
fn replace_path_prefix_keep_sep_false() {
    assert_eq!(replace_path_prefix("/app/x /application/x", "/app", "ROOT", false), "ROOT/x /application/x");
    assert_eq!(replace_path_prefix("app/y zappy", "app", "@", false), "@/y zappy");
    // (?!\.\w) lookahead: "x.md" keeps its extension from being a boundary
    assert_eq!(replace_path_prefix("a x.md y.pdf", "x", "@", false), "a x.md y.pdf");
    assert_eq!(replace_path_prefix("x~ y", "x", "@", false), "x~ y");
}

#[test]
fn scrub_paths_root_and_home() {
    with_testzeus_root("/tmp/testzeus_root", || {
        assert_eq!(scrub_paths("/tmp/testzeus_root/opt/output/x.md failed"), "opt/output/x.md failed");
        assert_eq!(scrub_paths("/tmp/testzeus_rootapplication/x"), "/tmp/testzeus_rootapplication/x");
        assert_eq!(scrub_paths("/tmp/testzeus_root/opt"), "opt");
        assert_eq!(scrub_paths(""), "");
    });
}

#[test]
fn display_summary_transform_and_passthrough() {
    with_testzeus_root("/tmp/testzeus_root", || {
        let shown = display_summary(&json!({
            "junit_xml": "/tmp/testzeus_root/opt/output/j.xml",
            "report_md": "/tmp/testzeus_root/opt/output/r.md",
            "feature_file": "f.feature",
            "html": "",
            "other": "/tmp/testzeus_root/opt/output/o",
            "bundles": ["/tmp/testzeus_root/opt/output/b.md", "", null],
        })).unwrap();
        assert_eq!(
            shown,
            json!({
                "junit_xml": "opt/output/j.xml",
                "report_md": "opt/output/r.md",
                "feature_file": "f.feature",
                "html": "",
                "other": "/tmp/testzeus_root/opt/output/o",
                "bundles": ["opt/output/b.md"],
            })
        );
        assert_eq!(display_summary(&json!("notdict")).unwrap(), json!("notdict"));
        assert_eq!(display_summary(&json!(42)).unwrap(), json!(42));
        let err = display_summary(&json!({"junit_xml": 5})).unwrap_err();
        assert_eq!(err.class(), "TypeError");
        assert_eq!(err.message(), "argument should be a str or an os.PathLike object where __fspath__ returns a str, not 'int'");
    });
}

// ── static config (mcp_server.py) ────────────────────────────────────────────

#[test]
fn mcp_host_port_path_defaults_and_overrides() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    assert_eq!(mcp_host(), "127.0.0.1");
    assert_eq!(mcp_port().unwrap(), 8000);
    assert_eq!(mcp_path(), "/mcp");
    std::env::set_var("MCP_HOST", "0.0.0.0");
    std::env::set_var("MCP_PORT", "9999");
    std::env::set_var("MCP_PATH", "mcp");
    assert_eq!(mcp_host(), "0.0.0.0");
    assert_eq!(mcp_port().unwrap(), 9999);
    assert_eq!(mcp_path(), "/mcp");
    std::env::remove_var("MCP_HOST");
    std::env::remove_var("MCP_PORT");
    std::env::remove_var("MCP_PATH");
}

#[test]
fn mcp_port_invalid_literal_valueerror() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    std::env::set_var("MCP_PORT", "abc");
    let err = mcp_port().unwrap_err();
    assert_eq!(err.class(), "ValueError");
    assert_eq!(err.message(), "invalid literal for int() with base 10: 'abc'");
    std::env::remove_var("MCP_PORT");
}

#[test]
fn mcp_env_flag_truthy_words() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    // Uses `env_flags::env_flag` truthy word semantics.
    assert!(!env_flag("MCP_FLAG_TEST_UNSET"));
    std::env::set_var("MCP_FLAG_TEST_YES", " YES ");
    assert!(env_flag("MCP_FLAG_TEST_YES"));
    std::env::set_var("MCP_FLAG_TEST_NO", "0");
    assert!(!env_flag("MCP_FLAG_TEST_NO"));
    std::env::remove_var("MCP_FLAG_TEST_YES");
    std::env::remove_var("MCP_FLAG_TEST_NO");
}

// ── allowed roots / confine (mcp_server.py path safety) ─────────────────────

#[test]
fn allowed_roots_order_and_env_items() {
    with_testzeus_root("/tmp/testzeus_root", || {
        std::env::set_var(
            "HERCULES_MCP_ALLOWED_ROOTS",
            "/tmp/testzeus_root/proj:/tmp/testzeus_root/data ",
        );
        let roots = allowed_roots();
        std::env::remove_var("HERCULES_MCP_ALLOWED_ROOTS");
        assert_eq!(roots[0], "/tmp/testzeus_root");
        assert_eq!(roots[3], "/tmp/testzeus_root/proj");
        // Trailing spaces on configured root entries are preserved.
        assert_eq!(roots[4], "/tmp/testzeus_root/data ");
    });
}

#[test]
fn confine_path_inside_and_escape() {
    with_testzeus_root("/tmp/testzeus_root", || {
        std::env::set_var("HERCULES_MCP_ALLOWED_ROOTS", "/tmp/testzeus_root/proj");
        let ok = confine_path("/tmp/testzeus_root/proj/prd.md", "project_path", &[]);
        std::env::remove_var("HERCULES_MCP_ALLOWED_ROOTS");
        assert_eq!(ok.unwrap(), "/tmp/testzeus_root/proj/prd.md");
        std::env::set_var("HERCULES_MCP_ALLOWED_ROOTS", "/tmp/testzeus_root/proj");
        let err = confine_path("../escape.md", "project_path", &[]).unwrap_err();
        std::env::remove_var("HERCULES_MCP_ALLOWED_ROOTS");
        assert_eq!(err.class(), "PathOutsideRootsError");
        assert_eq!(
            err.message(),
            "project_path 'escape.md' is outside the allowed roots; place it under the project/test-data directory or add its directory to the allowed roots setting."
        );
        let err = confine_path("", "project_path", &[]).unwrap_err();
        assert_eq!(err.message(), "project_path is empty");
    });
}

#[test]
fn confine_prd_document_and_secret_refusal() {
    with_testzeus_root("/tmp/testzeus_root", || {
        std::env::set_var("HERCULES_MCP_ALLOWED_ROOTS", "/tmp/testzeus_root/proj");
        let err = confine_prd_path("/tmp/testzeus_root/proj/tool.exe", &[]).unwrap_err();
        std::env::remove_var("HERCULES_MCP_ALLOWED_ROOTS");
        assert_eq!(err.class(), "ForbiddenFileError");
        assert_eq!(
            err.message(),
            "prd_path must be one of .docx, .markdown, .md, .pdf, .rst, .txt (got '.exe')."
        );
        std::env::set_var("HERCULES_MCP_ALLOWED_ROOTS", "/tmp/testzeus_root/proj");
        let err = confine_prd_path("/tmp/testzeus_root/proj/sessions.json", &[]).unwrap_err();
        std::env::remove_var("HERCULES_MCP_ALLOWED_ROOTS");
        assert_eq!(
            err.message(),
            "prd_path 'sessions.json' is not an allowed PRD document."
        );
    });
}
