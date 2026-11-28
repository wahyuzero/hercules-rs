//! Integration tests for `oxidized_hercules::core::extra_tools`.
//!
//! Tests share a process-wide mutex because fixture roots and global config
//! keys are shared across threads.

#![forbid(unsafe_code)]

use std::sync::{Mutex, OnceLock};

use oxidized_hercules::core::extra_tools::clipboard_tools::{clipboard_route, read_clipboard_offline, ClipboardBranch};
use oxidized_hercules::core::extra_tools::file_handler_tool::{
    augment_findings, json_dump_indent, persist_findings, recall_findings, yaml_safe_dump_block,
};
use oxidized_hercules::core::extra_tools::geo_tools::{
    get_current_geo_location_offline, py_float_of, sdk_filter_forward, sdk_filter_reverse,
    sdk_forward_request, sdk_reverse_request, set_current_geo_location_with, OfflineBrowser,
};
use oxidized_hercules::core::extra_tools::pdf_text_extractor::{
    check_size_cap, cleanup_temp_files, extract_text_assembly, extract_text_offline, url_preflight,
    MAX_DOWNLOAD_BYTES,
};
use oxidized_hercules::utils::py_json;

/// Serializes every test that touches the process-global config singleton
/// (PROJECT_SOURCE_ROOT / TEST_DATA_PATH / GEO_* keys).
fn conf_lock() -> &'static Mutex<()> {
    static CELL: OnceLock<Mutex<()>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(()))
}

/// The guard is returned so the CALLER holds the config lock for the whole
/// test body (sibling fixtures wipe the same fixed roots under cargo's
/// parallel test threads).
struct FhFixture {
    _guard: std::sync::MutexGuard<'static, ()>,
}

fn fh_fixture() -> (FhFixture, String, String) {
    let guard = conf_lock().lock().unwrap_or_else(|p| p.into_inner());
    let ws = "/tmp/hercules_workspace/fh_ws".to_string();
    let td = "/tmp/hercules_workspace/fh_td".to_string();
    for dir in [&ws, &td] {
        if std::fs::metadata(dir).map(|m| m.is_dir()).unwrap_or(false) {
            let _ = std::fs::remove_dir_all(dir);
        }
        std::fs::create_dir_all(dir).expect("mkdir fixture root");
    }
    let mut keys = serde_json::Map::new();
    keys.insert("PROJECT_SOURCE_ROOT".to_string(), serde_json::Value::String(ws.clone()));
    keys.insert("TEST_DATA_PATH".to_string(), serde_json::Value::String(td.clone()));
    oxidized_hercules::config::set_global_conf_keys(&keys).expect("set fixture conf");
    (FhFixture { _guard: guard }, ws, td)
}

// ---- file_handler_tool through the global conf ------------------------------

#[test]
fn persist_write_recall_round_trip_through_workspace_conf() {
    let (_f, ws, _td) = fh_fixture();
    let path = format!("{}/sub/rt.json", ws);
    let out = persist_findings(&path, r#"{"b":1,"a":[1,2]}"#);
    assert_eq!(out, format!("Successfully wrote data to {}", path));
    let content = std::fs::read_to_string(&path).expect("read");
    assert_eq!(content, "{\n    \"b\": 1,\n    \"a\": [\n        1,\n        2\n    ]\n}");
    // Recall re-parses: the dict rides back through the Value layer.
    let recalled = recall_findings(&path);
    assert_eq!(py_json::dump(&recalled), r#"{"b":1,"a":[1,2]}"#);
}

#[test]
fn boundary_resolver_checks_allowed_roots_and_the_value_error() {
    let (_f, ws, td) = fh_fixture();
    // realpath of the workspace-joined candidate.
    let err = persist_findings("../etc/evil.json", "{}");
    let expected = format!(
        "Error writing file: Access denied: '../etc/evil.json' resolves to '{}' which is outside the workspace root and test-data directory. Allowed roots: '{}', '{}'.",
        "/tmp/hercules_workspace/etc/evil.json",
        ws,
        td
    );
    assert_eq!(err, expected);
}

#[test]
fn augment_merge_matrix_through_configured_workspace() {
    let (_f, ws, _td) = fh_fixture();
    let path = format!("{}/m.json", ws);
    assert_eq!(
        augment_findings(&path, r#"{"k":1}"#),
        format!("Successfully wrote data to {}", path)
    );
    assert_eq!(
        augment_findings(&path, r#"{"z":9}"#),
        format!("Successfully appended data to {}", path)
    );
    let content = std::fs::read_to_string(&path).expect("read");
    assert_eq!(content, "{\n    \"k\": 1,\n    \"z\": 9\n}");
    assert_eq!(
        augment_findings(&path, "[2]"),
        "Error appending file: Existing JSON file is a dict; new data must also be a dict to merge."
    );
    assert_eq!(std::fs::read_to_string(&path).expect("read"), "{\n    \"k\": 1,\n    \"z\": 9\n}");
}

#[test]
fn augment_missing_file_delegates_to_persist_with_the_write_message() {
    let (_f, ws, _td) = fh_fixture();
    let path = format!("{}/fresh.log", ws);
    assert_eq!(
        augment_findings(&path, "L1\n"),
        format!("Successfully wrote data to {}", path)
    );
    assert_eq!(std::fs::read_to_string(&path).expect("read"), "L1\n");
}

// ---- yaml / json emitters ----------------------------------------------------

#[test]
fn yaml_block_dump_matches_the_safe_dump_defaults() {
    // allow_unicode=False, empty collections flow.
    let doc = oxidized_hercules::core::memory::yaml_rt::yaml_safe_load_rt("z: 1\na:\n  - 1\nb: hello\n")
        .expect("load");
    assert_eq!(yaml_safe_dump_block(&doc), "a:\n- 1\nb: hello\nz: 1\n");
    let doc = oxidized_hercules::core::memory::yaml_rt::yaml_safe_load_rt("k: \"h\\u00e9llo\"\n")
        .expect("load");
    assert_eq!(yaml_safe_dump_block(&doc), "k: \"h\\xE9llo\"\n");
}

#[test]
fn json_indent_dump_is_ensure_ascii_true() {
    let v: serde_json::Value =
        py_json::parse(r#"{"s":"h\u00e9llo","n":42,"z":null,"e":[]}"#).expect("parse");
    assert_eq!(
        json_dump_indent(&v),
        "{\n    \"s\": \"h\\u00e9llo\",\n    \"n\": 42,\n    \"z\": null,\n    \"e\": []\n}"
    );
}

// ---- geo_tools ---------------------------------------------------------------

#[test]
fn geo_offline_current_location_checks_config_first() {
    let _seq = conf_lock().lock().unwrap_or_else(|p| p.into_inner());
    // Defaults (null provider/key) → the Missing-GEO error dict.
    {
        let conf = oxidized_hercules::config::get_global_conf();
        let mut guard = conf.lock().unwrap_or_else(|p| p.into_inner());
        guard.get_config_mut().remove("GEO_PROVIDER");
        guard.get_config_mut().remove("GEO_API_KEY");
    }
    let out = get_current_geo_location_offline();
    assert_eq!(
        py_json::dump(&out),
        r#"{"error":"Missing GEO_PROVIDER or GEO_API_KEY in get_global_conf()."}"#
    );
    let mut keys = serde_json::Map::new();
    keys.insert("GEO_PROVIDER".to_string(), serde_json::Value::String("google".to_string()));
    keys.insert("GEO_API_KEY".to_string(), serde_json::Value::String("k".to_string()));
    oxidized_hercules::config::set_global_conf_keys(&keys).expect("set geo");
    let out = get_current_geo_location_offline();
    assert_eq!(
        py_json::dump(&out),
        r#"{"error":"No current geolocation set in the browser."}"#
    );
}

#[test]
fn geo_sdk_requests_and_filters_keep_the_literal_orders() {
    let req = sdk_reverse_request(
        "google",
        &serde_json::Value::Number(py_json::number_from_f64_py(3.0)),
        &serde_json::Value::Number(py_json::number_from_f64_py(-4.5)),
        "",
    )
    .expect("request");
    assert_eq!(req.url, "https://maps.googleapis.com/maps/api/geocode/json");
    assert_eq!(py_json::dump(&req.params), r#"{"latlng":"3.0,-4.5","key":""}"#);

    let req = sdk_forward_request("maps_co", "Berlin", "").expect("request");
    assert_eq!(req.url, "https://geocode.maps.co/search");
    assert_eq!(py_json::dump(&req.params), r#"{"q":"Berlin","api_key":""}"#);

    let body: serde_json::Value =
        py_json::parse(r#"{"status":"OK","results":[{"formatted_address":"A"}]}"#).expect("json");
    assert_eq!(
        sdk_filter_reverse("google", &body, None).expect("addr"),
        Some(serde_json::Value::String("A".to_string()))
    );
    let body: serde_json::Value = py_json::parse(r#"[{"lat":"1.1","lon":"2.2"}]"#).expect("json");
    assert_eq!(
        py_json::dump(&sdk_filter_forward("maps_co", &body, None).expect("geo")),
        r#"{"lat":"1.1","lng":"2.2"}"#
    );
}

#[test]
fn geo_set_paths_carry_expected_success_and_error_texts() {
    let _seq = conf_lock().lock().unwrap_or_else(|p| p.into_inner());
    let mut keys = serde_json::Map::new();
    keys.insert("GEO_PROVIDER".to_string(), serde_json::Value::String("google".to_string()));
    keys.insert("GEO_API_KEY".to_string(), serde_json::Value::String("k".to_string()));
    oxidized_hercules::config::set_global_conf_keys(&keys).expect("set geo");
    let mut browser = OfflineBrowser::default();
    let geo: serde_json::Value = py_json::parse(r#"{"lat": 52.52, "lng": 13.405}"#).expect("json");
    match set_current_geo_location_with("Berlin", Some(&geo), &mut browser) {
        serde_json::Value::String(s) => {
            assert_eq!(s, "Set browser geolocation to 'Berlin' (lat=52.52, lng=13.405).")
        }
        other => panic!("expected string, got {}", other),
    }
    assert_eq!(browser.recorded, Some((52.52, 13.405)));
    // Missing lat/lng → the Could-not-find error dict.
    let out = set_current_geo_location_with("Berlin", Some(&serde_json::Value::Object(serde_json::Map::new())), &mut browser);
    assert_eq!(
        py_json::dump(&out),
        r#"{"error":"Could not find lat/lng for address: 'Berlin'"}"#
    );
}

#[test]
fn py_float_of_carries_the_cpython_error_texts() {
    let err = py_float_of(&serde_json::Value::Null).unwrap_err();
    assert_eq!(
        err.message,
        "float() argument must be a string or a real number, not 'NoneType'"
    );
    let err = py_float_of(&serde_json::Value::String("abc".to_string())).unwrap_err();
    assert_eq!(err.message, "could not convert string to float: 'abc'");
    assert_eq!(py_float_of(&serde_json::Value::String("1.5".to_string())).expect("f"), 1.5);
}


/// Parse a token the way the geo handlers do (`py_json::parse`) and return
/// the raw stored token of the resulting number.
fn geo_overflow_parsed_raw(token: &str) -> String {
    match py_json::parse(token).expect("parse") {
        serde_json::Value::Number(n) => py_json::number_raw(&n).to_string(),
        other => panic!("expected a number token, got {other:?}"),
    }
}

#[test]
fn geo_overflow_overflow_tokens_keep_python_number_semantics() {
    assert_eq!(geo_overflow_parsed_raw("1e400"), "Infinity");
    assert_eq!(geo_overflow_parsed_raw("-1e400"), "-Infinity");
    assert_eq!(geo_overflow_parsed_raw("1e309"), "Infinity");
    assert_eq!(geo_overflow_parsed_raw("2e308"), "Infinity");
    assert_eq!(geo_overflow_parsed_raw("1.7976931348623158e309"), "Infinity");
    assert_eq!(geo_overflow_parsed_raw("1e10000"), "Infinity");
    assert_eq!(geo_overflow_parsed_raw("NaN"), "NaN");
    assert_eq!(geo_overflow_parsed_raw("Infinity"), "Infinity");
    assert_eq!(geo_overflow_parsed_raw("-Infinity"), "-Infinity");
    assert_eq!(geo_overflow_parsed_raw("1e-400"), "0.0");
    assert_eq!(geo_overflow_parsed_raw("-1e-400"), "-0.0");
    let big = format!("1{}", "0".repeat(400));
    assert_eq!(geo_overflow_parsed_raw(&big), big);
}

#[test]
fn geo_overflow_float_of_overflow_tokens_matches_python_float() {
    let inf = py_float_of(&py_json::parse("1e400").unwrap()).unwrap();
    assert!(inf.is_infinite() && inf.is_sign_positive());
    let neg = py_float_of(&py_json::parse("-1e400").unwrap()).unwrap();
    assert!(neg.is_infinite() && neg.is_sign_negative());
    assert!(py_float_of(&py_json::parse("NaN").unwrap()).unwrap().is_nan());
    assert_eq!(py_float_of(&py_json::parse("1e-400").unwrap()).unwrap(), 0.0);
    assert_eq!(py_float_of(&py_json::parse("-1e-400").unwrap()).unwrap(), -0.0);
    // f-string rendering of the coerced float: 'inf'/'-inf'/'nan'/'0.0'.
    assert_eq!(py_json::py_repr_f64(py_float_of(&py_json::parse("1e400").unwrap()).unwrap()), "inf");
    assert_eq!(py_json::py_repr_f64(py_float_of(&py_json::parse("NaN").unwrap()).unwrap()), "nan");
    // A 10**400 int token raises OverflowError — int semantics, NOT inf.
    let big = format!("1{}", "0".repeat(400));
    let err = py_float_of(&py_json::parse(&big).unwrap()).unwrap_err();
    assert_eq!(err.class, "OverflowError");
    assert_eq!(err.message, "int too large to convert to float");
    // 10**308 still converts (f64 boundary guard).
    let fits = format!("1{}", "0".repeat(308));
    let f = py_float_of(&py_json::parse(&fits).unwrap()).unwrap();
    assert_eq!(py_json::py_repr_f64(f), "1e+308");
}

#[test]
fn geo_overflow_direct_map_build_and_dump_survive_the_raw_markers() {
    let mut geo = serde_json::Map::new();
    geo.insert("lat".to_string(), py_json::parse("1e400").unwrap());
    geo.insert("lng".to_string(), py_json::parse("13.405").unwrap());
    assert_eq!(
        py_json::dump(&serde_json::Value::Object(geo)),
        r#"{"lat":Infinity,"lng":13.405}"#
    );
    let mut neg_geo = serde_json::Map::new();
    neg_geo.insert("lat".to_string(), py_json::parse("13.405").unwrap());
    neg_geo.insert("lng".to_string(), py_json::parse("-1e400").unwrap());
    assert_eq!(
        py_json::dump(&serde_json::Value::Object(neg_geo)),
        r#"{"lat":13.405,"lng":-Infinity}"#
    );
    // maps_co raw params: nested markers ride through the dump untouched.
    let body = py_json::parse(r#"{"lat":[1e400,-1e-400],"lng":true}"#).unwrap();
    assert_eq!(py_json::dump(&body), r#"{"lat":[Infinity,-0.0],"lng":true}"#);
}

// ---- pdf_text_extractor -------------------------------------------------------

#[test]
fn pdf_preflight_checks_the_three_httpx_message_shapes() {
    match url_preflight("notaurl").unwrap_err() {
        oxidized_hercules::core::extra_tools::pdf_text_extractor::PdfSeamError::UnsupportedProtocol(m) => {
            assert_eq!(m, "Request URL is missing an 'http://' or 'https://' protocol.")
        }
        other => panic!("unexpected {:?}", other),
    }
    match url_preflight("ftp://host/x.pdf").unwrap_err() {
        oxidized_hercules::core::extra_tools::pdf_text_extractor::PdfSeamError::UnsupportedProtocol(m) => {
            assert_eq!(m, "Request URL has an unsupported protocol 'ftp://'.")
        }
        other => panic!("unexpected {:?}", other),
    }
    match url_preflight("https://[::1").unwrap_err() {
        oxidized_hercules::core::extra_tools::pdf_text_extractor::PdfSeamError::InvalidURL(m) => {
            assert_eq!(m, "Invalid port: ':1'")
        }
        other => panic!("unexpected {:?}", other),
    }
    // The wrapped tool surface.
    assert_eq!(
        extract_text_offline("notaurl"),
        "An error occurred while extracting text: Request URL is missing an 'http://' or 'https://' protocol."
    );
}

#[test]
fn pdf_size_cap_boundary_is_strict_gt_with_the_raw_int_text() {
    assert!(check_size_cap(MAX_DOWNLOAD_BYTES).is_ok());
    assert_eq!(
        check_size_cap(MAX_DOWNLOAD_BYTES + 1).unwrap_err(),
        "Downloaded PDF exceeds the maximum supported size of 52428800 bytes."
    );
}

#[test]
fn pdf_assembly_and_cleanup_match_the_upstream_shapes() {
    assert_eq!(
        extract_text_assembly(&["Hello".to_string(), "World".to_string()]),
        "Text found in the PDF:\nHello\nWorld"
    );
    assert_eq!(extract_text_assembly(&[]), "Text found in the PDF:\n");

    let base = format!(
        "{}/herc_core_extra_pdf_{}",
        std::env::temp_dir().display(),
        std::process::id()
    );
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).expect("mkdir");
    let file = format!("{}/a.pdf", base);
    std::fs::write(&file, "x").expect("write");
    let dir = format!("{}/d", base);
    std::fs::create_dir_all(&dir).expect("mkdir");
    // Only the existing FILE is removed; the directory removal is swallowed.
    assert_eq!(cleanup_temp_files(&[&file, &dir, &format!("{}/gone.pdf", base)]), 1);
    assert!(!std::path::Path::new(&file).exists());
    assert!(std::path::Path::new(&dir).is_dir());
    let _ = std::fs::remove_dir_all(&base);
}

// ---- clipboard_tools ------------------------------------------------------------

#[test]
fn clipboard_routing_and_no_page_ordering() {
    assert_eq!(clipboard_route("TEXT"), Ok(ClipboardBranch::Text));
    assert_eq!(clipboard_route("Binary"), Ok(ClipboardBranch::Binary));
    let err = clipboard_route("text ").unwrap_err();
    assert_eq!(err.message, "Invalid clipboard_type. Must be 'text' or 'binary'.");
    // The page check precedes the type check: every argument lands on the
    // no-page error offline.
    for arg in ["text", "binary", "bogus"] {
        let err = read_clipboard_offline(arg).unwrap_err();
        assert_eq!(err.message, "No active page found. Please open a page first.");
    }
}

#[test]
fn tool_registry_carries_the_extra_tools_metadata() {
    // The @tool registrations are LAZY (ensure_registered fires on the first
    // tool call), so this test must trigger registration itself: relying on
    // a sibling test to have called a tool first made the check racy under
    // cargo's parallel threads (and deterministically empty when filtered).
    // recall_findings("") is a pure conf read (error string, no FS write).
    let _ = recall_findings("");
    let _ = read_clipboard_offline("");
    let _ = extract_text_offline("x://registry-probe");
    let names: Vec<String> = oxidized_hercules::core::tool_registry::tools_for_agent("browser_nav_agent")
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    for expected in [
        "persist_findings",
        "recall_findings",
        "augment_findings",
        "read_clipboard",
        "extract_text_from_pdf",
    ] {
        assert!(names.iter().any(|n| n == expected), "missing {}", expected);
    }
    let api_names: Vec<String> = oxidized_hercules::core::tool_registry::tools_for_agent("api_nav_agent")
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    for expected in ["persist_findings", "recall_findings", "augment_findings"] {
        assert!(api_names.iter().any(|n| n == expected), "missing {}", expected);
    }
}
