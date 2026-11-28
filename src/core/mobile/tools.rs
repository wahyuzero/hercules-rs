
use serde_json::{json, Map, Value};

use super::appium_manager::{AppiumDriver, AppiumManager, ElementGeom, MobileError};
use crate::core::extra_tools::geo_tools::py_float_of;
use crate::core::mobile::appium_manager::IOS_CLASS_CHAIN_LOCATOR;
use crate::core::mobile::settings::get_platform_name;
use crate::config::get_global_conf;
use crate::utils::model_utils::python_repr;

pub const NO_SESSION_MESSAGE: &str =
    "Error: No active Appium session. Please initialize a session first with start_mobile_session.";
/// `f"Error: {APPIUM_INSTALL_HINT}"` (tools.py L32) — distinct from the
/// manager's `_require_driver` message (no `start_mobile_session` suffix).
pub const INSTALL_HINT_MESSAGE: &str =
    "Error: Mobile automation requires the Appium client. Install with: pip install 'testzeus-hercules[mobile]'";

pub const MAX_ERROR_CHARS: usize = 500;
/// `_EXPECTED_ERROR_NAMES` (tools.py L76-78) — normal UI-automation failures.
const EXPECTED_ERROR_NAMES: [&str; 5] = [
    "NoSuchElementException",
    "TimeoutException",
    "StaleElementReferenceException",
    "ElementNotInteractableException",
    "InvalidElementStateException",
];

/// `_is_expected_error` (tools.py L79-81).
pub fn is_expected_error(err: &MobileError) -> bool {
    matches!(
        err.class.as_str(),
        "MobileEnvironmentError" | "ValueError" | "TimeoutError"
    ) || EXPECTED_ERROR_NAMES.contains(&err.class.as_str())
}

/// `_clean_error_message` (tools.py L70-78) over a pre-rendered
/// `str(error)` + type name: stacktrace strip, whitespace collapse, 500-char
/// cap, empty -> the class name.
pub fn clean_error_message(error_text: &str, type_name: &str) -> String {
    // `re.sub(r"\n?\s*Stacktrace:.*", "", text, flags=DOTALL|IGNORECASE)`
    let lower = error_text.to_lowercase();
    let text: String = match lower.find("stacktrace:") {
        Some(i) => {
            // The marker regex eats the optional leading newline + whitespace
            // run immediately before "Stacktrace:".
            let bytes = error_text.as_bytes();
            let mut start = i;
            while start > 0 && (bytes[start - 1] as char).is_whitespace() {
                start -= 1;
            }
            error_text[..start].to_string()
        }
        None => error_text.to_string(),
    };
    // `re.sub(r"\s*\n\s*", " ", text)` after the post-substitution
    // CONTAINING a newline collapse into one space; plain-space runs stay
    // verbatim.
    let text = text.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c));
    let mut collapsed = String::with_capacity(text.len());
    let mut run = String::new();
    for c in text.chars() {
        if c.is_whitespace() {
            run.push(c);
            continue;
        }
        if !run.is_empty() {
            if run.contains('\n') {
                collapsed.push(' ');
            } else {
                collapsed.push_str(&run);
            }
            run.clear();
        }
        collapsed.push(c);
    }
    if run.contains('\n') {
        collapsed.push(' ');
    } else {
        collapsed.push_str(&run);
    }
    let text = collapsed;
    if text.len() > MAX_ERROR_CHARS {
        // Truncate error messages by character count (`MAX_ERROR_CHARS`) before trimming trailing spaces.
        let cut: String = text.chars().take(MAX_ERROR_CHARS - 3).collect();
        format!("{}...", cut.trim_end())
    } else if text.is_empty() {
        type_name.to_string()
    } else {
        text
    }
}

/// `_format_error` (tools.py L83-89): the `Error: {action} failed: {message}`
/// shape (the warn/error logger split is silent under CRITICAL).
pub fn format_error(action: &str, err: &MobileError) -> String {
    let message = clean_error_message(&err.message, &err.class);
    if is_expected_error(err) {
        let _ = format!("Mobile tool {action} failed: {message}");
    } else {
        let _ = format!("Mobile tool {action} failed: {message}");
    }
    format!("Error: {action} failed: {message}")
}

/// Validate a non-empty UI element identifier string.
pub fn check_identifier(identifier: &Value) -> Option<String> {
    match identifier {
        Value::String(s) if !s.trim().is_empty() => None,
        _ => Some(
            "Error: accessibility_id must be a non-empty element identifier. Read the screen and copy an identifier exactly as shown in the legend."
                .to_string(),
        ),
    }
}

/// Coercion failure rendered either as a user-facing message or a raised error.
pub enum CoerceError {
    Message(String),
    Raise(MobileError),
}

/// `_to_int` (tools.py L97-108): bool/None rejected before float(), finite
/// check, `int()` truncation; the error carries `{value!r}`.
pub fn to_int(name: &str, value: &Value) -> Result<i64, CoerceError> {
    let repr = python_repr(value);
    let is_bool = matches!(value, Value::Bool(_));
    if is_bool || matches!(value, Value::Null) {
        return Err(CoerceError::Message(format!(
            "Error: {name} must be a number, got {repr}."
        )));
    }
    let number = match py_float_of(value) {
        Ok(f) => f,
        Err(e) => {
            if e.class == "OverflowError" {
                return Err(CoerceError::Raise(MobileError::new("OverflowError", e.message)));
            }
            return Err(CoerceError::Message(format!(
                "Error: {name} must be a number, got {repr}."
            )));
        }
    };
    if !number.is_finite() {
        return Err(CoerceError::Message(format!(
            "Error: {name} must be a finite number, got {repr}."
        )));
    }
    Ok(number.trunc() as i64)
}

/// `_to_non_negative` (tools.py L110-120): negatives are rejected, not
/// clamped; returns the float value.
pub fn to_non_negative(name: &str, value: &Value) -> Result<f64, CoerceError> {
    let repr = python_repr(value);
    let is_bool = matches!(value, Value::Bool(_));
    if is_bool || matches!(value, Value::Null) {
        return Err(CoerceError::Message(format!(
            "Error: {name} must be a number, got {repr}."
        )));
    }
    let number = match py_float_of(value) {
        Ok(f) => f,
        Err(e) => {
            if e.class == "OverflowError" {
                return Err(CoerceError::Raise(MobileError::new("OverflowError", e.message)));
            }
            return Err(CoerceError::Message(format!(
                "Error: {name} must be a number, got {repr}."
            )));
        }
    };
    if !number.is_finite() || number < 0.0 {
        return Err(CoerceError::Message(format!(
            "Error: {name} must be zero or a positive number, got {repr}."
        )));
    }
    Ok(number)
}

/// `_validate_coordinates` (tools.py L122-131) with the upstream axis quirk:
/// the axis is chosen by PREFIX (`"x" if name.startswith("x")`), so
/// `start_x`/`end_x` are checked against the HEIGHT. `coords` keeps the
/// caller's insertion order (first failure wins).
pub fn validate_coordinates(viewport: (i64, i64), coords: &Map<String, Value>) -> Option<String> {
    let (width, height) = viewport;
    for (coord_name, value) in coords.iter() {
        let axis_is_x = coord_name.starts_with('x');
        let limit = if axis_is_x { width } else { height };
        let value = match value.as_i64() {
            Some(v) => v,
            None => {
                // Non-integer coordinate values format via Python `repr` in the bounds error message.
                return Some(format!(
                    "Error: Coordinate {coord_name}={} is outside the device viewport ({width}x{height}). Read the screen and retry within bounds.",
                    python_repr(value)
                ));
            }
        };
        if !(0 <= value && value < limit) {
            return Some(format!(
                "Error: Coordinate {coord_name}={value} is outside the device viewport ({width}x{height}). Read the screen and retry within bounds."
            ));
        }
    }
    None
}

/// The recorded fixture video payload (`base64.b64encode(b"mote-a-video")`).
pub const FAKE_RECORDING_B64: &str = "bW90ZS1hLXZpZGVv";

/// Offline driver: fixture page source / viewport / session id, the call
/// recorder, and the class-chain failure flag for the iOS back fallback.
#[derive(Debug, Clone)]
pub struct FakeAppiumDriver {
    session_id: String,
    pub calls: Vec<Value>,
    pub page_source: String,
    pub viewport: (i64, i64),
    pub fail_class_chain_find: bool,
    pub find_geometry: ElementGeom,
}

impl FakeAppiumDriver {
    pub fn new(session_id: &str) -> Self {
        FakeAppiumDriver {
            session_id: session_id.to_string(),
            calls: Vec::new(),
            page_source: String::new(),
            viewport: (1080, 1920),
            fail_class_chain_find: false,
            find_geometry: ElementGeom { x: 10.0, y: 20.0, width: 100.0, height: 50.0 },
        }
    }

    pub fn with_page_source(mut self, source: &str) -> Self {
        self.page_source = source.to_string();
        self
    }

    pub fn with_viewport(mut self, w: i64, h: i64) -> Self {
        self.viewport = (w, h);
        self
    }

    pub fn with_failing_class_chain(mut self) -> Self {
        self.fail_class_chain_find = true;
        self
    }
}

impl AppiumDriver for FakeAppiumDriver {
    fn session_id(&self) -> &str {
        &self.session_id
    }

    fn page_source(&mut self) -> String {
        self.calls.push(json!(["page_source"]));
        self.page_source.clone()
    }

    fn get_window_size(&mut self) -> (i64, i64) {
        self.calls.push(json!(["get_window_size"]));
        self.viewport
    }

    fn press_keycode(&mut self, code: i64, metastate: Option<i64>) {
        self.calls.push(match metastate {
            Some(m) => json!(["keycode", code, m]),
            None => json!(["keycode", code, Value::Null]),
        });
    }

    fn execute_w3c_touch(&mut self, x: i64, y: i64, hold_ms: i64) {
        // FakeDriver.execute decodes it to this exact triple.
        self.calls.push(json!(["w3c_touch", x, y, hold_ms]));
    }

    fn execute_key_input(&mut self, value: &str) {
        // Upstream iOS `ActionChains.send_keys(char).perform()` payload,
        // decoded to the keyDown value.
        self.calls.push(json!(["key_input", value]));
    }

    fn execute_script(&mut self, script: &str, args: &Value) {
        self.calls.push(json!(["script", script, args]));
    }

    fn start_recording_screen(&mut self) {
        self.calls.push(json!(["start_rec"]));
    }

    fn stop_recording_screen(&mut self) -> String {
        self.calls.push(json!(["stop_rec"]));
        FAKE_RECORDING_B64.to_string()
    }

    fn get_screenshot_as_file(&mut self, path: &str) {
        self.calls.push(json!(["shot", path]));
    }

    fn swipe(&mut self, x1: i64, y1: i64, x2: i64, y2: i64, duration_ms: i64) {
        self.calls.push(json!(["swipe", x1, y1, x2, y2, duration_ms]));
    }

    fn find_element(&mut self, strategy: &str, selector: &str) -> Result<ElementGeom, String> {
        self.calls.push(json!(["find", strategy, selector]));
        if self.fail_class_chain_find && strategy == IOS_CLASS_CHAIN_LOCATOR {
            return Err("no navigation-bar back button found".to_string());
        }
        Ok(self.find_geometry)
    }

    fn quit(&mut self) {
        self.calls.push(json!(["quit"]));
    }

    fn calls(&self) -> Vec<Value> {
        self.calls.clone()
    }
}


/// Readiness gate (`_ensure_ready`, tools.py L54-61): the client hint fires
/// before the session message.
pub fn ensure_ready(manager: &AppiumManager, appium_client_available: bool) -> Option<String> {
    if !appium_client_available {
        return Some(INSTALL_HINT_MESSAGE.to_string());
    }
    if manager.driver.is_none() {
        return Some(NO_SESSION_MESSAGE.to_string());
    }
    None
}

/// `start_mobile_session` (L134-152).
pub fn start_mobile_session(manager: &mut AppiumManager, appium_client_available: bool) -> String {
    if !appium_client_available {
        return INSTALL_HINT_MESSAGE.to_string();
    }
    match manager.create_session() {
        Ok((session_id, _caps, reused)) => {
            let platform = get_platform_name();
            let suffix = if reused {
                ""
            } else {
                " Screen recording starts automatically if RECORD_VIDEO is enabled."
            };
            format!("Successfully started mobile session on {platform} (session_id: {session_id}).{suffix}")
        }
        Err(e) => format_error("start_mobile_session", &e),
    }
}

/// `close_mobile_session` (L155-174).
pub fn close_mobile_session(manager: &mut AppiumManager, appium_client_available: bool) -> String {
    if !appium_client_available {
        return INSTALL_HINT_MESSAGE.to_string();
    }
    if manager.driver.is_none() {
        return NO_SESSION_MESSAGE.to_string();
    }
    manager.quit_session();
    match manager.get_latest_video_path() {
        Some(path) => format!("Successfully closed the mobile session. Recording saved to: {path}"),
        None => "Successfully closed the mobile session.".to_string(),
    }
}

/// The `Error: ...` catch-all renderer for the wrapper bodies.
fn caught(action: &str, err: MobileError) -> String {
    format_error(action, &err)
}

/// `tap` (L177-213).
pub fn tap(
    manager: &mut AppiumManager,
    appium_client_available: bool,
    x: &Value,
    y: &Value,
    wait_before_action: &Value,
) -> String {
    let x = match to_int("x", x) {
        Ok(v) => v,
        Err(CoerceError::Message(m)) => return m,
        Err(CoerceError::Raise(e)) => return caught("tap", e),
    };
    let y = match to_int("y", y) {
        Ok(v) => v,
        Err(CoerceError::Message(m)) => return m,
        Err(CoerceError::Raise(e)) => return caught("tap", e),
    };
    let wait = match to_non_negative("wait_before_action", wait_before_action) {
        Ok(v) => v,
        Err(CoerceError::Message(m)) => return m,
        Err(CoerceError::Raise(e)) => return caught("tap", e),
    };
    if let Some(err) = ensure_ready(manager, appium_client_available) {
        return err;
    }
    if wait > 0.0 {
        py_sleep(wait);
    }
    let viewport = match manager.get_viewport_size() {
        Ok(v) => v,
        Err(e) => return caught("tap", e),
    };
    let mut coords = Map::new();
    coords.insert("x".to_string(), Value::from(x));
    coords.insert("y".to_string(), Value::from(y));
    if let Some(msg) = validate_coordinates(viewport, &coords) {
        return msg;
    }
    if let Err(e) = manager.perform_tap(x, y) {
        return caught("tap", e);
    }
    py_sleep(delay_time());
    format!("Successfully performed tap at coordinates: ({x}, {y}). Read the screen to verify the outcome.")
}

/// `swipe` (L216-262).
pub fn swipe(
    manager: &mut AppiumManager,
    appium_client_available: bool,
    start_x: &Value,
    start_y: &Value,
    end_x: &Value,
    end_y: &Value,
    duration_ms: &Value,
) -> String {
    let sx = match to_int("start_x", start_x) {
        Ok(v) => v,
        Err(CoerceError::Message(m)) => return m,
        Err(CoerceError::Raise(e)) => return caught("swipe", e),
    };
    let sy = match to_int("start_y", start_y) {
        Ok(v) => v,
        Err(CoerceError::Message(m)) => return m,
        Err(CoerceError::Raise(e)) => return caught("swipe", e),
    };
    let ex = match to_int("end_x", end_x) {
        Ok(v) => v,
        Err(CoerceError::Message(m)) => return m,
        Err(CoerceError::Raise(e)) => return caught("swipe", e),
    };
    let ey = match to_int("end_y", end_y) {
        Ok(v) => v,
        Err(CoerceError::Message(m)) => return m,
        Err(CoerceError::Raise(e)) => return caught("swipe", e),
    };
    let duration = match to_non_negative("duration_ms", duration_ms) {
        Ok(v) => v,
        Err(CoerceError::Message(m)) => return m,
        Err(CoerceError::Raise(e)) => return caught("swipe", e),
    };
    let duration = duration.trunc() as i64;
    if let Some(err) = ensure_ready(manager, appium_client_available) {
        return err;
    }
    let viewport = match manager.get_viewport_size() {
        Ok(v) => v,
        Err(e) => return caught("swipe", e),
    };
    let mut coords = Map::new();
    coords.insert("start_x".to_string(), Value::from(sx));
    coords.insert("start_y".to_string(), Value::from(sy));
    coords.insert("end_x".to_string(), Value::from(ex));
    coords.insert("end_y".to_string(), Value::from(ey));
    if let Some(msg) = validate_coordinates(viewport, &coords) {
        return msg;
    }
    if let Err(e) = manager.perform_swipe(sx, sy, ex, ey, duration) {
        return caught("swipe", e);
    }
    py_sleep(delay_time());
    format!("Successfully performed swipe from ({sx}, {sy}) to ({ex}, {ey}).")
}

/// Shared tail of the ready-gated element/scroll tools.
fn ready_gate(manager: &mut AppiumManager, appium_client_available: bool) -> Option<String> {
    ensure_ready(manager, appium_client_available)
}

/// `scroll_up` (L265-280).
pub fn scroll_up(manager: &mut AppiumManager, appium_client_available: bool) -> String {
    if let Some(err) = ready_gate(manager, appium_client_available) {
        return err;
    }
    if let Err(e) = manager.scroll_up() {
        return caught("scroll_up", e);
    }
    py_sleep(delay_time());
    "Successfully scrolled up. Read the screen to check for newly revealed elements.".to_string()
}

/// `scroll_down` (L283-298).
pub fn scroll_down(manager: &mut AppiumManager, appium_client_available: bool) -> String {
    if let Some(err) = ready_gate(manager, appium_client_available) {
        return err;
    }
    if let Err(e) = manager.scroll_down() {
        return caught("scroll_down", e);
    }
    py_sleep(delay_time());
    "Successfully scrolled down. Read the screen to check for newly revealed elements.".to_string()
}

/// `long_press_element` (L301-337).
pub fn long_press_element(
    manager: &mut AppiumManager,
    appium_client_available: bool,
    accessibility_id: &Value,
    duration_ms: &Value,
) -> String {
    if let Some(msg) = check_identifier(accessibility_id) {
        return msg;
    }
    let duration = match to_non_negative("duration_ms", duration_ms) {
        Ok(v) => v,
        Err(CoerceError::Message(m)) => return m,
        Err(CoerceError::Raise(e)) => return caught("long_press_element", e),
    };
    let duration = duration.trunc() as i64;
    let id = match accessibility_id {
        Value::String(s) => s.clone(),
        _ => python_repr(accessibility_id),
    };
    if let Some(err) = ensure_ready(manager, appium_client_available) {
        return err;
    }
    if let Err(e) = manager.long_press_element(&id, duration) {
        return caught("long_press_element", e);
    }
    py_sleep(delay_time());
    format!("Successfully long pressed element with identifier '{id}' for {duration} ms.")
}

/// `click_element` (L340-368).
pub fn click_element(
    manager: &mut AppiumManager,
    appium_client_available: bool,
    accessibility_id: &Value,
) -> String {
    if let Some(msg) = check_identifier(accessibility_id) {
        return msg;
    }
    let id = match accessibility_id {
        Value::String(s) => s.clone(),
        _ => python_repr(accessibility_id),
    };
    if let Some(err) = ensure_ready(manager, appium_client_available) {
        return err;
    }
    if let Err(e) = manager.click_element(&id) {
        return caught("click_element", e);
    }
    py_sleep(delay_time());
    format!("Successfully clicked element with identifier '{id}'.")
}

/// `enter_text` (L371-402).
pub fn enter_text(
    manager: &mut AppiumManager,
    appium_client_available: bool,
    accessibility_id: &Value,
    text: &Value,
) -> String {
    if let Some(msg) = check_identifier(accessibility_id) {
        return msg;
    }
    let id = match accessibility_id {
        Value::String(s) => s.clone(),
        _ => python_repr(accessibility_id),
    };
    let text = match text {
        Value::String(s) => s.clone(),
        _ => python_repr(text),
    };
    if let Some(err) = ensure_ready(manager, appium_client_available) {
        return err;
    }
    if let Err(e) = manager.enter_text(&id, &text) {
        return caught("enter_text", e);
    }
    py_sleep(delay_time());
    format!("Successfully entered text into element with identifier '{id}'.")
}

/// `clear_text` (L405-434).
pub fn clear_text(
    manager: &mut AppiumManager,
    appium_client_available: bool,
    accessibility_id: &Value,
) -> String {
    if let Some(msg) = check_identifier(accessibility_id) {
        return msg;
    }
    let id = match accessibility_id {
        Value::String(s) => s.clone(),
        _ => python_repr(accessibility_id),
    };
    if let Some(err) = ensure_ready(manager, appium_client_available) {
        return err;
    }
    if let Err(e) = manager.clear_text(&id) {
        return caught("clear_text", e);
    }
    py_sleep(delay_time());
    format!("Successfully cleared text of element with identifier '{id}'.")
}

/// `press_key` (L437-462) — no argument validation, keymap checked in the
/// manager with the driver present.
pub fn press_key(manager: &mut AppiumManager, appium_client_available: bool, key_name: &Value) -> String {
    if let Some(err) = ensure_ready(manager, appium_client_available) {
        return err;
    }
    let key = py_arg_str(key_name);
    if let Err(e) = manager.press_key(key_name) {
        return caught("press_key", e);
    }
    py_sleep(delay_time());
    format!("Successfully pressed key '{key}'.")
}

/// `press_hardware_key` (L465-490).
pub fn press_hardware_key(manager: &mut AppiumManager, appium_client_available: bool, key_name: &Value) -> String {
    if let Some(err) = ensure_ready(manager, appium_client_available) {
        return err;
    }
    let key = py_arg_str(key_name);
    if let Err(e) = manager.press_hardware_key(key_name) {
        return caught("press_hardware_key", e);
    }
    py_sleep(delay_time());
    format!("Successfully pressed hardware key '{key}'.")
}

/// `press_key_sequence` (L493-518).
pub fn press_key_sequence(manager: &mut AppiumManager, appium_client_available: bool, sequence: &Value) -> String {
    if let Some(err) = ensure_ready(manager, appium_client_available) {
        return err;
    }
    let seq = py_arg_str(sequence);
    if let Err(e) = manager.press_key_sequence(sequence) {
        return caught("press_key_sequence", e);
    }
    py_sleep(delay_time());
    format!("Successfully pressed key sequence '{seq}'.")
}

/// `press_back_button` (L521-542).
pub fn press_back_button(manager: &mut AppiumManager, appium_client_available: bool) -> String {
    if let Some(err) = ensure_ready(manager, appium_client_available) {
        return err;
    }
    if let Err(e) = manager.press_back() {
        return caught("press_back_button", e);
    }
    py_sleep(delay_time());
    "Successfully pressed the back button.".to_string()
}

/// `press_home_button` (L545-566).
pub fn press_home_button(manager: &mut AppiumManager, appium_client_available: bool) -> String {
    if let Some(err) = ensure_ready(manager, appium_client_available) {
        return err;
    }
    if let Err(e) = manager.press_home() {
        return caught("press_home_button", e);
    }
    py_sleep(delay_time());
    "Successfully pressed the home button.".to_string()
}

/// `read_mobile_screen` (L569-597): the empty-legend branch is unreachable
/// upstream (`render_screen_legend` always emits a header) — kept for shape.
pub fn read_mobile_screen(
    manager: &mut AppiumManager,
    appium_client_available: bool,
    refresh: bool,
) -> String {
    if let Some(err) = ensure_ready(manager, appium_client_available) {
        return err;
    }
    match manager.read_screen(true, refresh) {
        Ok(legend) => {
            if legend.trim().is_empty() {
                "The screen legend is empty; try scrolling or re-reading the screen.".to_string()
            } else {
                legend
            }
        }
        Err(e) => caught("read_mobile_screen", e),
    }
}

/// `take_mobile_screenshot` (L600-625).
pub fn take_mobile_screenshot(
    manager: &mut AppiumManager,
    appium_client_available: bool,
    name: Option<&str>,
) -> String {
    if let Some(err) = ensure_ready(manager, appium_client_available) {
        return err;
    }
    match manager.take_screenshot(name) {
        Ok(Some(path)) => format!("Successfully captured screenshot saved to: {path}"),
        Ok(None) => "Error: Screenshot capture is disabled (TAKE_SCREENSHOTS=false); no screenshot was taken.".to_string(),
        Err(e) => caught("take_mobile_screenshot", e),
    }
}

/// `start_screen_recording` (L628-649).
pub fn start_screen_recording(manager: &mut AppiumManager, appium_client_available: bool) -> String {
    if let Some(err) = ensure_ready(manager, appium_client_available) {
        return err;
    }
    if !manager.start_screen_recording() {
        return "Error: Screen recording was not started. It is disabled when RECORD_VIDEO=false; otherwise see the logs for the device error.".to_string();
    }
    "Successfully started screen recording.".to_string()
}

/// `stop_screen_recording` (L652-673).
pub fn stop_screen_recording(manager: &mut AppiumManager, appium_client_available: bool) -> String {
    if let Some(err) = ensure_ready(manager, appium_client_available) {
        return err;
    }
    match manager.stop_screen_recording() {
        Some(path) => format!("Successfully stopped screen recording. Video saved to: {path}"),
        None => "Error: No recording was saved. Recording may be disabled via RECORD_VIDEO=false, or no recording was active.".to_string(),
    }
}

/// `get_mobile_viewport_size` (L676-695).
pub fn get_mobile_viewport_size(manager: &mut AppiumManager, appium_client_available: bool) -> String {
    if let Some(err) = ensure_ready(manager, appium_client_available) {
        return err;
    }
    match manager.get_viewport_size() {
        Ok((w, h)) => format!("Device viewport size: {w}x{h} pixels."),
        Err(e) => caught("get_mobile_viewport_size", e),
    }
}


fn delay_time() -> f64 {
    let conf = get_global_conf();
    let guard = conf.lock().unwrap_or_else(|p| p.into_inner());
    match guard.get_delay_time() {
        Ok(v) => v,
        Err(_) => 0.0,
    }
}

/// `asyncio.sleep(seconds)` — zero-duration sleeps are skipped entirely
/// (upstream yields the loop; nothing observable differs).
fn py_sleep(seconds: f64) {
    if seconds > 0.0 {
        std::thread::sleep(std::time::Duration::from_secs_f64(seconds));
    }
}

/// `str(value)` for tool kwargs (strings verbatim; everything else repr).
fn py_arg_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => python_repr(other),
    }
}

/// The 20 tool names in `MOBILE_TOOLS` order (tools.py L537-558).
pub const MOBILE_TOOLS: [&str; 20] = [
    "start_mobile_session",
    "close_mobile_session",
    "tap",
    "swipe",
    "scroll_up",
    "scroll_down",
    "long_press_element",
    "click_element",
    "enter_text",
    "clear_text",
    "press_key",
    "press_hardware_key",
    "press_key_sequence",
    "press_back_button",
    "press_home_button",
    "read_mobile_screen",
    "take_mobile_screenshot",
    "start_screen_recording",
    "stop_screen_recording",
    "get_mobile_viewport_size",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_int_matches_cases() {
        let err = |v: Value| match to_int("x", &v) {
            Err(CoerceError::Message(m)) => m,
            _ => panic!("expected message"),
        };
        assert_eq!(err(json!("a")), "Error: x must be a number, got 'a'.");
        assert_eq!(err(json!(true)), "Error: x must be a number, got True.");
        assert_eq!(err(Value::Null), "Error: x must be a number, got None.");
        assert_eq!(to_int("x", &json!(3.9)).ok(), Some(3));
        // serde_json cannot hold NaN/Infinity — build them via the
        // Python-JSON parser (parse_argv_text accepts the bare tokens).
        let nan = crate::utils::py_json::parse("NaN").unwrap_or(Value::Null);
        let inf = crate::utils::py_json::parse("Infinity").unwrap_or(Value::Null);
        assert_eq!(err(nan), "Error: x must be a finite number, got nan.");
        assert_eq!(err(inf), "Error: x must be a finite number, got inf.");
        assert_eq!(to_int("x", &json!("3_0")).ok(), Some(30));
        assert_eq!(to_int("x", &json!(7)).ok(), Some(7));
    }

    #[test]
    fn to_non_negative_matches_cases() {
        let err = |v: Value| match to_non_negative("duration_ms", &v) {
            Err(CoerceError::Message(m)) => m,
            _ => panic!("expected message"),
        };
        assert_eq!(
            err(json!(-1)),
            "Error: duration_ms must be zero or a positive number, got -1."
        );
        let nan = crate::utils::py_json::parse("NaN").unwrap_or(Value::Null);
        assert_eq!(
            err(nan),
            "Error: duration_ms must be zero or a positive number, got nan."
        );
        assert_eq!(to_non_negative("duration_ms", &json!(2)).ok(), Some(2.0));
        assert_eq!(err(json!(true)), "Error: duration_ms must be a number, got True.");
        assert_eq!(err(json!("x")), "Error: duration_ms must be a number, got 'x'.");
        assert_eq!(to_non_negative("duration_ms", &json!(2.9)).ok(), Some(2.9));
    }

    #[test]
    fn check_identifier_matches_cases() {
        let msg = "Error: accessibility_id must be a non-empty element identifier. Read the screen and copy an identifier exactly as shown in the legend.";
        assert_eq!(check_identifier(&json!("")).as_deref(), Some(msg));
        assert_eq!(check_identifier(&json!("   ")).as_deref(), Some(msg));
        assert_eq!(check_identifier(&json!(42)).as_deref(), Some(msg));
        assert_eq!(check_identifier(&json!("btn")), None);
    }

    #[test]
    fn clean_error_message_matches_cases() {
        assert_eq!(clean_error_message("boom\nStacktrace:\n  at x", "Exception"), "boom");
        assert_eq!(clean_error_message("a\n\n  b", "Exception"), "a b");
        assert_eq!(clean_error_message("", "Exception"), "Exception");
        assert_eq!(clean_error_message("plain", "Exception"), "plain");
        assert_eq!(clean_error_message("\n\n", "Exception"), "Exception");
        assert_eq!(clean_error_message("A\nStacktrace: z\nmore", "Exception"), "A");
        let capped = clean_error_message(&"x".repeat(600), "Exception");
        assert_eq!(capped.len(), 500);
        assert!(capped.ends_with("..."));
    }

    #[test]
    fn coordinates_match_cases() {
        let mut coords = Map::new();
        coords.insert("x".to_string(), json!(1080));
        coords.insert("y".to_string(), json!(5));
        assert_eq!(
            validate_coordinates((1080, 1920), &coords).as_deref(),
            Some("Error: Coordinate x=1080 is outside the device viewport (1080x1920). Read the screen and retry within bounds.")
        );
        let mut coords = Map::new();
        coords.insert("y".to_string(), json!(-1));
        assert!(validate_coordinates((1080, 1920), &coords).unwrap().contains("Coordinate y=-1"));
        // Axis quirk: start_x is checked against the HEIGHT.
        let mut coords = Map::new();
        coords.insert("start_x".to_string(), json!(100));
        assert_eq!(validate_coordinates((100, 1920), &coords), None);
        let mut coords = Map::new();
        coords.insert("x".to_string(), json!(0));
        coords.insert("y".to_string(), json!(1919));
        assert_eq!(validate_coordinates((1080, 1920), &coords), None);
    }

    #[test]
    fn no_session_messages_are_distinct() {
        assert_ne!(NO_SESSION_MESSAGE, "Error: No active Appium session. Please initialize a session first.");
        assert!(NO_SESSION_MESSAGE.ends_with("with start_mobile_session."));
        // The tool-level hint is the f-string of the manager constant.
        assert_eq!(
            INSTALL_HINT_MESSAGE,
            format!("Error: {}", crate::core::mobile::appium_manager::APPIUM_INSTALL_HINT)
        );
    }

    #[test]
    fn whitespace_collapse_keeps_plain_spaces() {
        assert_eq!(clean_error_message("a  b", "Exception"), "a  b");
        assert_eq!(clean_error_message("a\n\n  b", "Exception"), "a b");
        assert_eq!(clean_error_message("a \n b", "Exception"), "a b");
    }
}
