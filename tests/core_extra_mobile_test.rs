//! Integration tests for browser, drag-and-drop, visual, and mobile helper tools.

#![forbid(unsafe_code)]

use std::sync::{Mutex, OnceLock};

use oxidized_hercules::core::extra_tools::browser_assist_tools::{
    capture_the_screen, slug_with_timestamp, take_browser_screenshot, OfflineScreens, ToolOutput,
};
use oxidized_hercules::core::extra_tools::drag_and_drop_tool as dd;
use oxidized_hercules::core::extra_tools::visual_skill as vs;
use oxidized_hercules::core::mobile::appium_manager::{
    build_default_capabilities, element_center, element_locators, escape_quoted, format_g,
    ios_bounds, keycode_display_name, keycode_to_unicode_char, parse_accessibility_tree,
    render_screen_legend, safe_name, scroll_geometry, timeout_message, FactoryMode, MobileError,
    XmlAttrs,
};
use oxidized_hercules::core::mobile::settings;
use oxidized_hercules::core::mobile::tools as mt;
use oxidized_hercules::utils::py_json;
use serde_json::{json, Value};

/// Serializes every test: the config singleton, the manager state and the
/// process environment are process-global and cargo runs test threads in
/// parallel.
fn mobile_extra_lock() -> &'static Mutex<()> {
    static CELL: OnceLock<Mutex<()>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(()))
}

fn mobile_extra_baseline(envs: &[(&str, &str)]) {
    for k in settings::MOBILE_ENV_KEYS {
        std::env::remove_var(k);
    }
    let mut conf_keys = serde_json::Map::new();
    conf_keys.insert(
        "REACTION_DELAY_TIME".to_string(),
        Value::String("0".to_string()),
    );
    conf_keys.insert(
        "PROJECT_SOURCE_ROOT".to_string(),
        Value::String("/tmp/hercules_workspace".to_string()),
    );
    for (k, v) in envs {
        std::env::set_var(k, v);
    }
    oxidized_hercules::config::set_global_conf_keys(&conf_keys)
        .unwrap_or_else(|e| panic!("conf keys: {}", e.message()));
    let conf = oxidized_hercules::config::get_global_conf();
    let mut guard = conf.lock().unwrap_or_else(|p| p.into_inner());
    guard.timestamp = "0".to_string();
}

// ---------------------------------------------------------------------------
// browser_assist_tools
// ---------------------------------------------------------------------------

#[test]
fn browser_shot_slug_rules_and_error_dict() {
    let _seq = mobile_extra_lock().lock().unwrap_or_else(|p| p.into_inner());
    mobile_extra_baseline(&[]);
    let mut src = OfflineScreens { stream: None };
    assert_eq!(
        take_browser_screenshot("My Shot", 1234567890, &mut src).render(),
        "{\"error\":\"Failed to capture current browser view\"}"
    );
    assert_eq!(slug_with_timestamp("My Weird/Title: v2", 1234567890), "my_weird_title__v2_1234567890");
    assert_eq!(slug_with_timestamp("", 1234567890), "_1234567890");
    assert_eq!(slug_with_timestamp("cmd=x", 1234567890), "cmd=x_1234567890");
    let mut src = OfflineScreens { stream: Some(b"fixture".to_vec()) };
    match take_browser_screenshot("My Weird/Title: v2", 1234567890, &mut src) {
        ToolOutput::Text(msg) => {
            assert!(msg.starts_with("Screenshot saved successfully to: "), "{msg}");
            assert!(msg.ends_with("/browser_screenshots/my_weird_title__v2_1234567890.png"), "{msg}");
        }
        other => panic!("expected text, got {other:?}"),
    }
    let mut src = OfflineScreens { stream: Some(b"fixture".to_vec()) };
    let base = std::env::temp_dir().join(format!("herc_mobile_extra_test_{}", std::process::id()));
    assert_eq!(capture_the_screen(&base.to_string_lossy(), &mut src).render(), "log_files/current_page.png");
}

// ---------------------------------------------------------------------------
// drag_and_drop_tool
// ---------------------------------------------------------------------------

fn drag_run(scenario: &str, source_sel: &str, target_sel: &str, wait: f64) -> (Result<String, ()>, dd::DragTrace) {
    let (source, target) = match scenario {
        "page_none" => (None, Err("timed out".to_string())),
        "no_source" => (None, Ok(dd::DragElement { bounding_box: Some(dd::ElementBox { x: 10.0, y: 20.0, width: 30.0, height: 40.0 }) })),
        "no_target" => (
            Some(dd::DragElement { bounding_box: Some(dd::ElementBox { x: 1.0, y: 2.0, width: 3.0, height: 4.0 }) }),
            Err("timed out".to_string()),
        ),
        "nobox" => (
            Some(dd::DragElement { bounding_box: None }),
            Ok(dd::DragElement { bounding_box: None }),
        ),
        _ => (
            Some(dd::DragElement { bounding_box: Some(dd::ElementBox { x: 1.0, y: 2.0, width: 3.0, height: 4.0 }) }),
            Ok(dd::DragElement { bounding_box: Some(dd::ElementBox { x: 10.0, y: 20.0, width: 30.0, height: 40.0 }) }),
        ),
    };
    let mut pg = dd::OfflineDragPage { trace: dd::DragTrace::default(), target };
    let present = scenario != "page_none";
    let page_arg = if present { Some(&mut pg as &mut dyn dd::DragPage) } else { None };
    let res = dd::drag_and_drop(source_sel, target_sel, wait, 0.0, source, page_arg);
    (res, pg.trace)
}

#[test]
fn drag_drop_messages_and_edge_cases() {
    let _seq = mobile_extra_lock().lock().unwrap_or_else(|p| p.into_inner());
    mobile_extra_baseline(&[]);
    assert_eq!(
        drag_run("no_source", "s", "#nope", 0.0).0.unwrap(),
        "Failed to perform drag and drop operation: Source element with selector: '[md='s']' not found"
    );
    assert_eq!(
        drag_run("no_target", "s", "#nope", 0.0).0.unwrap(),
        "Failed to perform drag and drop operation: Target element not found using any of these selectors: ['#nope', \":text('nope')\", \"*:has-text('nope')\", \"[aria-label='nope']\", \"[title='nope']\"]"
    );
    assert_eq!(
        drag_run("nobox", "s", "t", 0.0).0.unwrap(),
        "Failed to perform drag and drop: Unable to determine element positions"
    );
    assert_eq!(
        drag_run("ok", "my src", "#Log In", 0.0).0.unwrap(),
        "Successfully performed drag and drop from '#Log In' to '#Log In'"
    );
    assert_eq!(
        drag_run("ok", "cmd=x", "t", 0.0).0.unwrap(),
        "Successfully performed drag and drop from 't' to 't'"
    );
    assert_eq!(drag_run("page_none", "s", "t", 0.0).0, Err(()));
}

#[test]
fn drag_drop_trace_shape_and_ieee_interpolation() {
    let _seq = mobile_extra_lock().lock().unwrap_or_else(|p| p.into_inner());
    mobile_extra_baseline(&[]);
    let (_, trace) = drag_run("ok", "s", "t", 2.5);
    assert_eq!(trace.sleeps.first(), Some(&2.5));
    assert_eq!(trace.sleeps.len(), 26);
    // Interleaved mouse order: move, down, 20 steps, final move, up.
    assert_eq!(trace.mouse.first(), Some(&dd::MouseStep::Move(2.5, 4.0)));
    assert_eq!(trace.mouse.get(1), Some(&dd::MouseStep::Down));
    assert_eq!(trace.mouse.get(21), Some(&dd::MouseStep::Move(25.0, 40.0)));
    assert_eq!(trace.mouse.last(), Some(&dd::MouseStep::Up));
    // IEEE bit-exactness with CPython: i/steps then multiply then add.
    assert_eq!(trace.mouse.get(2), Some(&dd::MouseStep::Move(3.625, 5.8)));
    let moved: Vec<&dd::MouseStep> = trace.mouse.iter().filter(|m| matches!(m, dd::MouseStep::Move(..))).collect();
    assert_eq!(moved.len(), 22);
}

// ---------------------------------------------------------------------------
// visual_skill
// ---------------------------------------------------------------------------

struct ConstFactory {
    content: &'static str,
}
impl vs::VisualAgentFactory for ConstFactory {
    fn create(&mut self) -> Result<Box<dyn vs::VisualAgent>, vs::FactoryError> {
        Ok(Box::new(ConstAgent(self.content)))
    }
}
struct ConstAgent(&'static str);
impl vs::VisualAgent for ConstAgent {
    fn invoke(&mut self, _prompt: &str) -> Result<String, String> {
        Ok(self.0.to_string())
    }
}

struct BoomFactory;
impl vs::VisualAgentFactory for BoomFactory {
    fn create(&mut self) -> Result<Box<dyn vs::VisualAgent>, vs::FactoryError> {
        Err(vs::FactoryError {
            class: "ValueError".to_string(),
            message: "LLM API key is missing. Set MODEL_API_KEY or model_api_key in config.".to_string(),
        })
    }
}

#[test]
fn visual_prompts_and_indent2_serializer() {
    let _seq = mobile_extra_lock().lock().unwrap_or_else(|p| p.into_inner());
    mobile_extra_baseline(&[]);
    let p = vs::build_comparison_prompt("/ref.png", "/shot.png");
    assert!(p.contains("\n        \n        Please analyze and describe:"));
    assert!(p.contains("return that comparioson failed with results."));
    assert!(p.ends_with("results.\n        "));
    let p = vs::build_validation_prompt("Login button", "/s.png");
    assert!(p.starts_with("Analyze this image and validate the following features/items:\n        Login button\n\n        Image to analyze:\n        <img /s.png>\n        \n        Please provide:"));
    let data = json!({"title": "t", "timestamp": 1234567890, "s": "héllo \"q\"\n", "arr": []});
    assert_eq!(
        vs::dump_indent_2(&data),
        "{\n  \"title\": \"t\",\n  \"timestamp\": 1234567890,\n  \"s\": \"héllo \\\"q\\\"\\n\",\n  \"arr\": []\n}"
    );
}

#[test]
fn visual_error_paths_report_expected_positions() {
    let _seq = mobile_extra_lock().lock().unwrap_or_else(|p| p.into_inner());
    mobile_extra_baseline(&[]);
    let mut screens = OfflineScreens { stream: Some(b"x".to_vec()) };
    let out = vs::compare_visual_screenshot("/tmp/x.png", "t", 1234567890, &mut screens, &mut BoomFactory);
    assert_eq!(
        out.render(),
        "ValueError: LLM API key is missing. Set MODEL_API_KEY or model_api_key in config."
    );
    let mut screens = OfflineScreens { stream: Some(b"x".to_vec()) };
    let mut factory = ConstFactory { content: vs::COMPARE_AGENT_CONTENT };
    let out = vs::compare_visual_screenshot("/nonexistent/ref.png", "t", 1234567890, &mut screens, &mut factory);
    assert_eq!(out.render(), "{\"error\":\"Reference image not found: /nonexistent/ref.png\"}");
    let existing = std::env::temp_dir().join("herc_mobile_extra_ref.png");
    let _ = std::fs::write(&existing, b"png");
    let mut screens = OfflineScreens { stream: None };
    let out = vs::compare_visual_screenshot(&existing.to_string_lossy(), "t", 1234567890, &mut screens, &mut factory);
    assert_eq!(out.render(), "{\"error\":\"Failed to capture current browser view\"}");
}

// ---------------------------------------------------------------------------
// mobile tools (pure helpers + wrapper flow with the fake driver)
// ---------------------------------------------------------------------------

#[test]
fn mobile_helpers_match_cases() {
    let _seq = mobile_extra_lock().lock().unwrap_or_else(|p| p.into_inner());
    mobile_extra_baseline(&[]);
    let err = |v: Value| match mt::to_int("x", &v) {
        Err(mt::CoerceError::Message(m)) => m,
        _ => panic!("expected message"),
    };
    assert_eq!(err(json!("a")), "Error: x must be a number, got 'a'.");
    assert_eq!(err(json!(true)), "Error: x must be a number, got True.");
    assert_eq!(mt::to_int("x", &json!(3.9)).ok(), Some(3));
    assert_eq!(mt::to_int("x", &json!("3_0")).ok(), Some(30));
    let nan = py_json::parse("NaN").unwrap_or(Value::Null);
    assert_eq!(err(nan), "Error: x must be a finite number, got nan.");
    match mt::to_non_negative("duration_ms", &json!(-1)) {
        Err(mt::CoerceError::Message(m)) => {
            assert_eq!(m, "Error: duration_ms must be zero or a positive number, got -1.")
        }
        _ => panic!("expected message"),
    }
    assert_eq!(mt::to_non_negative("duration_ms", &json!(2)).ok(), Some(2.0));
    let msg = "Error: accessibility_id must be a non-empty element identifier. Read the screen and copy an identifier exactly as shown in the legend.";
    assert_eq!(mt::check_identifier(&json!("")).as_deref(), Some(msg));
    assert_eq!(mt::check_identifier(&json!(42)).as_deref(), Some(msg));
    assert_eq!(mt::check_identifier(&json!("btn")), None);
    assert_eq!(mt::clean_error_message("boom\nStacktrace:\n  at x", "Exception"), "boom");
    assert_eq!(mt::clean_error_message("a\n\n  b", "Exception"), "a b");
    assert_eq!(mt::clean_error_message("", "Exception"), "Exception");
    let capped = mt::clean_error_message(&"x".repeat(600), "Exception");
    assert_eq!(capped.len(), 500);
    assert!(capped.ends_with("..."));
    let mut coords = serde_json::Map::new();
    coords.insert("x".to_string(), json!(1080));
    assert_eq!(
        mt::validate_coordinates((1080, 1920), &coords).as_deref(),
        Some("Error: Coordinate x=1080 is outside the device viewport (1080x1920). Read the screen and retry within bounds.")
    );
    coords.clear();
    coords.insert("start_x".to_string(), json!(100));
    assert_eq!(mt::validate_coordinates((100, 1920), &coords), None);
    // _is_expected_error: ValueError yes, TypeError no.
    assert!(mt::is_expected_error(&MobileError::new("ValueError", "v")));
    assert!(!mt::is_expected_error(&MobileError::new("TypeError", "t")));
    assert!(mt::is_expected_error(&MobileError::new("NoSuchElementException", "n")));
    // Message constants.
    assert_eq!(
        mt::NO_SESSION_MESSAGE,
        "Error: No active Appium session. Please initialize a session first with start_mobile_session."
    );
    assert_eq!(
        mt::INSTALL_HINT_MESSAGE,
        "Error: Mobile automation requires the Appium client. Install with: pip install 'testzeus-hercules[mobile]'"
    );
}

#[test]
fn mobile_tool_flows_with_fake_driver() {
    let _seq = mobile_extra_lock().lock().unwrap_or_else(|p| p.into_inner());
    mobile_extra_baseline(&[]);
    use oxidized_hercules::core::mobile::appium_manager::AppiumManager;
    let mut mgr = AppiumManager::new(Some("default"), 1234567890);
    assert_eq!(
        mt::tap(&mut mgr, true, &json!(1), &json!(2), &json!(0.0)),
        mt::NO_SESSION_MESSAGE
    );
    let mut mgr = AppiumManager::new(Some("default"), 1234567890);
    mgr.factory_mode = Some(FactoryMode::Driver);
    mgr.factory_driver = Some(Box::new(mt::FakeAppiumDriver::new("sess-42")));
    assert_eq!(
        mt::start_mobile_session(&mut mgr, true),
        "Successfully started mobile session on Android (session_id: sess-42). Screen recording starts automatically if RECORD_VIDEO is enabled."
    );
    assert_eq!(
        mt::tap(&mut mgr, true, &json!(5), &json!(6), &json!(0.0)),
        "Successfully performed tap at coordinates: (5, 6). Read the screen to verify the outcome."
    );
    assert_eq!(
        mgr.driver_calls_value(),
        json!([
            ["start_rec"],
            ["get_window_size"],
            ["shot", "/tmp/hercules_workspace/proofs/default/0/screenshots/tap_start_1234567890.png"],
            ["w3c_touch", 5, 6, 0],
            ["shot", "/tmp/hercules_workspace/proofs/default/0/screenshots/tap_end_1234567890.png"]
        ])
    );
    assert_eq!(
        mt::press_key(&mut mgr, true, &json!("f13")),
        "Error: press_key failed: Unknown key name: 'f13'. Supported keys: ['backspace', 'delete', 'down', 'enter', 'esc', 'escape', 'left', 'return', 'right', 'space', 'tab', 'up']"
    );
    assert_eq!(
        mt::close_mobile_session(&mut mgr, true),
        "Successfully closed the mobile session. Recording saved to: /tmp/hercules_workspace/proofs/default/0/videos/default_1234567890.mp4"
    );
    assert_eq!(
        mt::tap(&mut mgr, true, &json!(1), &json!(2), &json!(0.0)),
        mt::NO_SESSION_MESSAGE
    );
    // The retired driver keeps its full accumulated recorder (upstream
    // closure semantics): start + tap + keymap fail + close.
    assert_eq!(
        py_json::dump(&mgr.driver_calls_value()),
        "[[\"start_rec\"],[\"get_window_size\"],[\"shot\",\"/tmp/hercules_workspace/proofs/default/0/screenshots/tap_start_1234567890.png\"],[\"w3c_touch\",5,6,0],[\"shot\",\"/tmp/hercules_workspace/proofs/default/0/screenshots/tap_end_1234567890.png\"],[\"stop_rec\"],[\"quit\"]]"
    );
}

// ---------------------------------------------------------------------------
// appium manager pure functions + session paths
// ---------------------------------------------------------------------------

#[test]
fn appium_pure_functions_match_cases() {
    let _seq = mobile_extra_lock().lock().unwrap_or_else(|p| p.into_inner());
    mobile_extra_baseline(&[]);
    assert_eq!(escape_quoted("a\"b\\c"), "a\\\"b\\\\c");
    let locs = element_locators("com.app:id/btn", "android");
    assert_eq!(locs.len(), 3);
    assert_eq!(locs[2].1, "new UiSelector().text(\"com.app:id/btn\")");
    let locs = element_locators("btn", "ios");
    assert_eq!(locs.len(), 2);
    assert_eq!(locs[1].1, "label == \"btn\"");
    let tree = parse_accessibility_tree(Some(
        "<hierarchy><node class='android.widget.EditText' text='admin' resource-id='com.app:id/user' content-desc='username field' bounds='[0,40][300,80]' clickable='true'/></hierarchy>",
    ), "android");
    assert_eq!(tree.get("node_count").and_then(Value::as_i64), Some(1));
    assert!(render_screen_legend(&tree).contains("[0] EditText \"username field\" value=\"admin\" id=com.app:id/user [input] [clickable] @[0,40][300,80]"));
    let tree = parse_accessibility_tree(Some("<!DOCTYPE foo [<!ENTITY x 'y'>]><hierarchy/>"), "android");
    assert_eq!(tree.get("error").and_then(Value::as_str), Some("page source declares a DTD/entities, which is not allowed"));
    let tree = parse_accessibility_tree(Some("<hierarchy><node></other>"), "android");
    assert_eq!(tree.get("error").and_then(Value::as_str), Some("mismatched tag: line 1, column 19"));
    let tree = parse_accessibility_tree(Some(""), "android");
    assert_eq!(tree.get("error").and_then(Value::as_str), Some("no element found: line 1, column 0"));
    let tree = parse_accessibility_tree(Some(&"x".repeat(10_000_001)), "android");
    assert_eq!(tree.get("error").and_then(Value::as_str), Some("page source too large (10000001 characters)"));
    // Keycode helpers.
    assert_eq!(keycode_display_name(66), "enter");
    assert_eq!(keycode_display_name(19), "up");
    assert_eq!(keycode_display_name(9999), "keycode 9999");
    assert_eq!(keycode_to_unicode_char(66), "\u{e007}");
    assert_eq!(keycode_to_unicode_char(29), "a");
    assert_eq!(keycode_to_unicode_char(61), "");
    // Scroll geometry + element center.
    assert_eq!(scroll_geometry(1080, 1920, "up", 0.4, 800), (540, 576, 540, 1344, 800));
    assert_eq!(scroll_geometry(1080, 1920, "down", 0.9, 800), (540, 1344, 540, 0, 800));
    assert_eq!(scroll_geometry(1080, 1920, "down", 0.4, 800), (540, 1344, 540, 576, 800));
    assert_eq!(element_center((10.0, 20.0), (100.0, 50.0)), (60, 45));
    // ios_bounds + safe_name + format_g + timeout message.
    let attrs: XmlAttrs = vec![
        ("x".to_string(), "10.0".to_string()),
        ("y".to_string(), "20.5".to_string()),
        ("width".to_string(), "100".to_string()),
        ("height".to_string(), "50".to_string()),
    ];
    assert_eq!(ios_bounds(&attrs), "[10,20][110,70]");
    assert_eq!(safe_name("my shot/name"), "my_shot_name");
    assert_eq!(format_g(0.05), "0.05");
    assert_eq!(format_g(120.0), "120");
    assert!(timeout_message(0.05, "create_session").starts_with("Appium did not respond within 0.05s for create_session."));
    // Capability composition.
    let caps = build_default_capabilities();
    assert_eq!(caps.get("platformName").and_then(Value::as_str), Some("Android"));
    assert_eq!(caps.get("automationName").and_then(Value::as_str), Some("UiAutomator2"));
}

#[test]
fn appium_session_paths_match_cases() {
    let _seq = mobile_extra_lock().lock().unwrap_or_else(|p| p.into_inner());
    mobile_extra_baseline(&[]);
    use oxidized_hercules::core::mobile::appium_manager::AppiumManager;
    let mut mgr = AppiumManager::new(Some("default"), 1234567890);
    mgr.factory_mode = Some(FactoryMode::Driver);
    mgr.factory_driver = Some(Box::new(mt::FakeAppiumDriver::new("sess-42")));
    assert_eq!(
        mt::start_mobile_session(&mut mgr, true),
        "Successfully started mobile session on Android (session_id: sess-42). Screen recording starts automatically if RECORD_VIDEO is enabled."
    );
    assert_eq!(
        mt::start_mobile_session(&mut mgr, true),
        "Successfully started mobile session on Android (session_id: sess-42)."
    );
    let mut mgr = AppiumManager::new(Some("default"), 1234567890);
    mgr.factory_mode = Some(FactoryMode::Driver);
    mgr.factory_driver = Some(Box::new(mt::FakeAppiumDriver::new("")));
    assert_eq!(
        mt::start_mobile_session(&mut mgr, true),
        "Error: start_mobile_session failed: Appium session did not report a session id; check the Appium server logs"
    );
    assert_eq!(py_json::dump(&mgr.driver_calls_value()), "[[\"quit\"]]");
    let mut mgr = AppiumManager::new(Some("default"), 1234567890);
    mgr.factory_mode = Some(FactoryMode::Error("RuntimeError".to_string(), "refused-x".to_string()));
    assert_eq!(
        mt::start_mobile_session(&mut mgr, true),
        "Error: start_mobile_session failed: Could not start an Appium session at APPIUM_SERVER_URL (http://127.0.0.1:4723): refused-x"
    );
    std::env::set_var("APPIUM_SESSION_START_TIMEOUT_SECONDS", "0.05");
    let mut mgr = AppiumManager::new(Some("default"), 1234567890);
    mgr.factory_mode = Some(FactoryMode::Hang);
    assert_eq!(
        mt::start_mobile_session(&mut mgr, true),
        "Error: start_mobile_session failed: Appium did not respond within 0.05s for create_session. Check that the Appium server at APPIUM_SERVER_URL (http://127.0.0.1:4723) is running and responsive (timeouts: APPIUM_COMMAND_TIMEOUT_SECONDS / APPIUM_SESSION_START_TIMEOUT_SECONDS)."
    );
    std::env::remove_var("APPIUM_SESSION_START_TIMEOUT_SECONDS");
    std::env::set_var("DEVICE_OS", "windows");
    let mut mgr = AppiumManager::new(Some("default"), 1234567890);
    mgr.factory_mode = Some(FactoryMode::Hang);
    assert_eq!(
        mt::start_mobile_session(&mut mgr, true),
        "Error: start_mobile_session failed: Invalid mobile configuration: DEVICE_OS='windows' is not valid; use 'android' or 'ios'"
    );
    std::env::remove_var("DEVICE_OS");
    mobile_extra_baseline(&[]);
}
