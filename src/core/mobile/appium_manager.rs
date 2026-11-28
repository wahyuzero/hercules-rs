
use serde_json::{json, Map, Value};

use crate::core::mobile::capabilities::build_capabilities_for;
use crate::core::mobile::keymaps::{
    android_hardware_keycode, android_keycode, android_metastate, expand_key_sequence,
    ios_unicode_key, ANDROID_KEYCODES,
};
use crate::core::mobile::settings::{
    get_app_path, get_apk_path, get_appium_capabilities, get_appium_server_url,
    get_automation_name, get_device_name, get_device_os, get_device_uuid, get_platform_version,
    get_session_start_timeout_seconds, reconcile_platform_name, validate_mobile_settings,
    warn_if_platform_name_set,
};
use crate::core::mobile::py_strip;
use crate::config::get_global_conf;
use crate::utils::py_json;

pub const APPIUM_INSTALL_HINT: &str =
    "Mobile automation requires the Appium client. Install with: pip install 'testzeus-hercules[mobile]'";

pub const ANDROID_ATTRIBUTE_MAP_ORDER: [(&str, &str); 5] = [
    ("content-desc", "label"),
    ("text", "value"),
    ("resource-id", "id"),
    ("bounds", "bounds"),
    ("class", "type"),
];

pub const IOS_ATTRIBUTE_MAP_ORDER: [(&str, &str); 4] = [
    ("label", "label"),
    ("value", "value"),
    ("name", "id"),
    ("type", "type"),
];

pub const ANDROID_INPUT_CLASSES: [&str; 3] = [
    "android.widget.EditText",
    "android.widget.AutoCompleteTextView",
    "android.widget.MultiAutoCompleteTextView",
];

pub const IOS_INPUT_TYPES: [&str; 4] = [
    "XCUIElementTypeTextField",
    "XCUIElementTypeSecureTextField",
    "XCUIElementTypeSearchField",
    "XCUIElementTypeTextView",
];

pub const IOS_HARDWARE_BUTTONS_ORDER: [(&str, &str); 3] =
    [("volume_up", "volumeUp"), ("volume_down", "volumeDown"), ("home", "home")];

pub const IOS_BACK_BUTTON_CLASS_CHAIN: &str = concat!(
    "**/XCUIElementTypeNavigationBar/XCUIElementTypeButton[`",
    "(name ==[c] \"back\" OR label ==[c] \"back\" OR name BEGINSWITH[c] \"back\" OR name ENDSWITH[c] \"backbutton\" OR name ENDSWITH[c] \"back_button\")",
    " AND NOT (label IN {\"Edit\", \"Cancel\", \"Close\"})`]"
);

pub const IOS_CLASS_CHAIN_LOCATOR: &str = "-ios class chain";

pub const MAX_PAGE_SOURCE_CHARS: usize = 10_000_000;
const XML_DTD_MARKERS: [&str; 2] = ["<!doctype", "<!entity"];

const ACCESSIBILITY_ID_LOCATOR: &str = "accessibility id";
const ID_LOCATOR: &str = "id";
const ANDROID_UIAUTOMATOR_LOCATOR: &str = "-android uiautomator";
const IOS_PREDICATE_LOCATOR: &str = "-ios predicate string";


/// `_escape_quoted` (L128-135): backslashes first, then double quotes.
pub fn escape_quoted(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// `element_locators` (L137-152): ordered `(strategy, selector)` lookups;
/// non-ios platforms fall through to the android list.
pub fn element_locators(identifier: &str, platform: &str) -> Vec<(String, String)> {
    let escaped = escape_quoted(identifier);
    if platform == "ios" {
        vec![
            (ACCESSIBILITY_ID_LOCATOR.to_string(), identifier.to_string()),
            (
                IOS_PREDICATE_LOCATOR.to_string(),
                format!("label == \"{escaped}\""),
            ),
        ]
    } else {
        vec![
            (ACCESSIBILITY_ID_LOCATOR.to_string(), identifier.to_string()),
            (ID_LOCATOR.to_string(), identifier.to_string()),
            (
                ANDROID_UIAUTOMATOR_LOCATOR.to_string(),
                format!("new UiSelector().text(\"{escaped}\")"),
            ),
        ]
    }
}

/// Mobile-domain error (upstream `MobileEnvironmentError` family): `class` is
/// `_is_expected_error`/`_clean_error_message`; `mobile_env_family` marks the
/// `MobileEnvironmentError` subclass family (the create_session wrap-check
/// re-raises family errors unwrapped).
#[derive(Debug, Clone)]
pub struct MobileError {
    pub class: String,
    pub message: String,
    pub mobile_env_family: bool,
}

impl MobileError {
    pub fn new(class: &str, message: impl Into<String>) -> Self {
        MobileError { class: class.to_string(), message: message.into(), mobile_env_family: false }
    }

    pub fn mobile_environment(message: impl Into<String>) -> Self {
        Self::new("MobileEnvironmentError", message)
    }

    /// Subclass of MobileEnvironmentError (AppiumClientMissingError etc.).
    pub fn client_missing(message: impl Into<String>) -> Self {
        let mut e = Self::new("AppiumClientMissingError", message);
        e.mobile_env_family = true;
        e
    }

    /// AppiumTimeoutError (subclass of MobileEnvironmentError).
    pub fn timeout(message: impl Into<String>) -> Self {
        let mut e = Self::new("AppiumTimeoutError", message);
        e.mobile_env_family = true;
        e
    }
}

/// `PyError` (keymap ValueError/TypeError) flows into the same catch-all as
/// any upstream exception.
impl From<crate::core::mobile::keymaps::PyError> for MobileError {
    fn from(e: crate::core::mobile::keymaps::PyError) -> Self {
        MobileError { class: e.class.to_string(), message: e.message, mobile_env_family: false }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ElementGeom {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

pub trait AppiumDriver {
    fn session_id(&self) -> &str;
    fn page_source(&mut self) -> String;
    fn get_window_size(&mut self) -> (i64, i64);
    fn press_keycode(&mut self, code: i64, metastate: Option<i64>);
    fn execute_w3c_touch(&mut self, x: i64, y: i64, hold_ms: i64);
    fn execute_key_input(&mut self, value: &str);
    fn execute_script(&mut self, script: &str, args: &Value);
    fn start_recording_screen(&mut self);
    fn stop_recording_screen(&mut self) -> String;
    fn get_screenshot_as_file(&mut self, path: &str);
    fn swipe(&mut self, x1: i64, y1: i64, x2: i64, y2: i64, duration_ms: i64);
    /// `driver.find_element(strategy, selector)` — Err models the raise used
    /// by the iOS back-button fallback.
    fn find_element(&mut self, strategy: &str, selector: &str) -> Result<ElementGeom, String>;
    fn quit(&mut self);
    fn calls(&self) -> Vec<Value> {
        Vec::new()
    }
}

#[derive(Debug, Clone)]
pub enum FactoryMode {
    /// The factory yields the driver kept in `factory_driver`.
    Driver,
    Hang,
    /// The factory raises (class + fixture message, e.g. RuntimeError).
    Error(String, String),
}

/// XML attribute lookup preserving document order + duplicates semantics of
/// ElementTree (`attrib` keeps the LAST occurrence of a duplicate attribute).
pub type XmlAttrs = Vec<(String, String)>;

fn attr_get<'a>(attrs: &'a XmlAttrs, name: &str) -> Option<&'a str> {
    // ElementTree: a duplicate attribute raises at parse time, so a parsed
    // doc never has duplicates; the last-inserted value is the effective one.
    attrs.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
}


/// Parsed element: tag, attributes, children in document order.
#[derive(Debug, Clone)]
pub struct XmlElement {
    pub tag: String,
    pub attrs: XmlAttrs,
    pub children: Vec<XmlElement>,
}

/// Expat-compatible position: 1-based line, 0-based byte column within line.
#[derive(Debug, Clone, Copy)]
struct Pos(usize, usize);

fn pos_error(message: &str, pos: Pos) -> MobileError {
    MobileError::new("ET.ParseError", format!("{}: line {}, column {}", message, pos.0, pos.1))
}

fn skip_ws(text: &[u8], idx: &mut usize) {
    while *idx < text.len() && matches!(text[*idx], b' ' | b'\t' | b'\r' | b'\n') {
        *idx += 1;
    }
}

fn line_col(text: &[u8], idx: usize) -> Pos {
    let mut line = 1usize;
    let mut line_start = 0usize;
    for (i, b) in text.iter().enumerate().take(idx.min(text.len())) {
        if *b == b'\n' {
            line += 1;
            line_start = i + 1;
        }
    }
    Pos(line, idx - line_start)
}

/// Decode the five standard XML entities + numeric character references.
fn decode_entities(raw: &str, start_pos: Pos) -> Result<String, MobileError> {
    let mut out = String::with_capacity(raw.len());
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '&' {
            let mut j = i + 1;
            while j < chars.len() && chars[j] != ';' && j - i <= 12 {
                j += 1;
            }
            if j < chars.len() && chars[j] == ';' && j > i + 1 {
                let name: String = chars[i + 1..j].iter().collect();
                let decoded = match name.as_str() {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    _ => {
                        if let Some(hex) = name.strip_prefix("#x").or_else(|| name.strip_prefix("#X")) {
                            u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
                        } else if let Some(dec) = name.strip_prefix('#') {
                            dec.parse::<u32>().ok().and_then(char::from_u32)
                        } else {
                            None
                        }
                    }
                };
                if let Some(c) = decoded {
                    out.push(c);
                    i = j + 1;
                    continue;
                }
            }
            return Err(pos_error("undefined entity", start_pos));
        }
        out.push(chars[i]);
        i += 1;
    }
    Ok(out)
}

struct XmlParser<'a> {
    text: &'a [u8],
    idx: usize,
}

impl<'a> XmlParser<'a> {
    fn parse_document(&mut self) -> Result<XmlElement, MobileError> {
        let mut root: Option<XmlElement> = None;
        loop {
            skip_ws(self.text, &mut self.idx);
            // Preamble: skip the XML declaration / PIs / comments (a DOCTYPE
            // never reaches here — the DTD guard rejects it first).
            loop {
                if self.text[self.idx..].starts_with(b"<?") {
                    match find_subsequence(self.text, self.idx, b"?>") {
                        Some(end) => self.idx = end + 2,
                        None => return Err(pos_error("unclosed token", line_col(self.text, self.idx))),
                    }
                } else if self.text[self.idx..].starts_with(b"<!--") {
                    match find_subsequence(self.text, self.idx, b"-->") {
                        Some(end) => self.idx = end + 3,
                        None => return Err(pos_error("unclosed token", line_col(self.text, self.idx))),
                    }
                } else {
                    break;
                }
                skip_ws(self.text, &mut self.idx);
            }
            if self.idx >= self.text.len() {
                break;
            }
            if self.text[self.idx] == b'<' {
                if root.is_some() {
                    return Err(pos_error("junk after document element", line_col(self.text, self.idx)));
                }
                let el = self.parse_element()?;
                root = Some(el);
            } else {
                // Top-level text is not allowed by ET.fromstring.
                return Err(pos_error("junk after document element", line_col(self.text, self.idx)));
            }
        }
        match root {
            Some(r) => Ok(r),
            None => Err(pos_error("no element found", Pos(1, 0))),
        }
    }

    fn parse_element(&mut self) -> Result<XmlElement, MobileError> {
        let open_pos = self.idx; // position of the opening '<'
        self.idx += 1; // consume '<'
        // XML declaration / processing instruction / comment / CDATA are not
        // part of element content — handled by the caller paths below.
        let name_start = self.idx;
        while self.idx < self.text.len()
            && !matches!(self.text[self.idx], b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/')
        {
            self.idx += 1;
        }
        if self.idx >= self.text.len() {
            return Err(pos_error("unclosed token", line_col(self.text, open_pos)));
        }
        let tag = String::from_utf8_lossy(&self.text[name_start..self.idx]).into_owned();
        let mut attrs: XmlAttrs = Vec::new();
        loop {
            skip_ws(self.text, &mut self.idx);
            if self.idx >= self.text.len() {
                return Err(pos_error("unclosed token", line_col(self.text, open_pos)));
            }
            match self.text[self.idx] {
                b'>' => {
                    self.idx += 1;
                    break;
                }
                b'/' => {
                    // Self-closing tag.
                    self.idx += 1;
                    skip_ws(self.text, &mut self.idx);
                    if self.idx < self.text.len() && self.text[self.idx] == b'>' {
                        self.idx += 1;
                        return Ok(XmlElement { tag, attrs, children: Vec::new() });
                    }
                    return Err(pos_error("expected '}'", line_col(self.text, self.idx)));
                }
                _ => {
                    let attr_start = self.idx;
                    while self.idx < self.text.len()
                        && !matches!(self.text[self.idx], b'=' | b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/')
                    {
                        self.idx += 1;
                    }
                    if self.idx >= self.text.len() || self.text[self.idx] != b'=' {
                        return Err(pos_error("invalid token", line_col(self.text, attr_start)));
                    }
                    let key = String::from_utf8_lossy(&self.text[attr_start..self.idx]).into_owned();
                    self.idx += 1; // '='
                    skip_ws(self.text, &mut self.idx);
                    if self.idx >= self.text.len() || !matches!(self.text[self.idx], b'"' | b'\'') {
                        return Err(pos_error("invalid token", line_col(self.text, self.idx)));
                    }
                    let quote = self.text[self.idx];
                    self.idx += 1;
                    let val_start = self.idx;
                    while self.idx < self.text.len() && self.text[self.idx] != quote {
                        self.idx += 1;
                    }
                    if self.idx >= self.text.len() {
                        return Err(pos_error("unclosed token", line_col(self.text, open_pos)));
                    }
                    let raw_val = String::from_utf8_lossy(&self.text[val_start..self.idx]).into_owned();
                    self.idx += 1; // closing quote
                    let decoded = decode_entities(&raw_val, line_col(self.text, val_start))?;
                    attrs.push((key, decoded));
                }
            }
        }
        // Inner content until the matching close tag.
        let mut children: Vec<XmlElement> = Vec::new();
        loop {
            if self.idx >= self.text.len() {
                return Err(pos_error("unclosed token", line_col(self.text, open_pos)));
            }
            if self.text[self.idx] == b'<' {
                if self.text[self.idx..].starts_with(b"<!--") {
                    match find_subsequence(self.text, self.idx, b"-->") {
                        Some(end) => self.idx = end + 3,
                        None => return Err(pos_error("unclosed token", line_col(self.text, self.idx))),
                    }
                    continue;
                }
                if self.text[self.idx..].starts_with(b"<![CDATA[") {
                    match find_subsequence(self.text, self.idx, b"]]>") {
                        Some(end) => self.idx = end + 3,
                        None => return Err(pos_error("unclosed token", line_col(self.text, self.idx))),
                    }
                    continue;
                }
                if self.text[self.idx..].starts_with(b"<?") {
                    match find_subsequence(self.text, self.idx, b"?>") {
                        Some(end) => self.idx = end + 2,
                        None => return Err(pos_error("unclosed token", line_col(self.text, self.idx))),
                    }
                    continue;
                }
                if self.text[self.idx..].starts_with(b"</") {
                    // Close tag: name must match.
                    let name_start = self.idx + 2;
                    let mut j = name_start;
                    while j < self.text.len() && self.text[j] != b'>' {
                        j += 1;
                    }
                    if j >= self.text.len() {
                        return Err(pos_error("unclosed token", line_col(self.text, self.idx)));
                    }
                    let close_name = String::from_utf8_lossy(&self.text[name_start..j]).trim().to_string();
                    if close_name != tag {
                        // Expat reports the position of the close-tag NAME
                        let pos = line_col(self.text, name_start);
                        return Err(pos_error("mismatched tag", pos));
                    }
                    self.idx = j + 1;
                    return Ok(XmlElement { tag, attrs, children });
                }
                let child = self.parse_element()?;
                children.push(child);
            } else {
                // Text content (ignored — the tree keeps elements only).
                self.idx += 1;
            }
        }
    }
}

fn find_subsequence(haystack: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if from > haystack.len() || needle.len() > haystack.len() - from {
        return None;
    }
    (from..=haystack.len() - needle.len()).find(|&i| &haystack[i..i + needle.len()] == needle)
}

/// `_parse_page_source` (L303-317): size + DTD guards before parsing.
pub fn parse_page_source(page_source: Option<&str>) -> Result<XmlElement, MobileError> {
    let text = page_source.unwrap_or("");
    if text.len() > MAX_PAGE_SOURCE_CHARS {
        return Err(MobileError::new(
            "ET.ParseError",
            format!("page source too large ({} characters)", text.chars().count()),
        ));
    }
    let lowered = text.to_lowercase();
    if XML_DTD_MARKERS.iter().any(|m| lowered.contains(m)) {
        return Err(MobileError::new(
            "ET.ParseError",
            "page source declares a DTD/entities, which is not allowed".to_string(),
        ));
    }
    let bytes = text.as_bytes();
    // ET.fromstring("") / whitespace-only -> "no element found: line 1, column 0".
    let mut probe = 0usize;
    skip_ws(bytes, &mut probe);
    if probe >= bytes.len() {
        return Err(pos_error("no element found", Pos(1, 0)));
    }
    let mut parser = XmlParser { text: bytes, idx: probe };
    parser.parse_document()
}

/// `parse_accessibility_tree` (L319-363): normalized tree dict with Python
/// key order (`platform`, `node_count`, `nodes`, optional `error`).
pub fn parse_accessibility_tree(page_source: Option<&str>, platform: &str) -> Value {
    let ios = platform == "ios";
    let root = match parse_page_source(page_source) {
        Ok(r) => r,
        Err(e) => {
            return json!({
                "platform": platform,
                "node_count": 0,
                "nodes": [],
                "error": e.message,
            })
        }
    };
    let mut nodes: Vec<Value> = Vec::new();
    for element in iter_elements(&root) {
        let attrs = &element.attrs;
        let (node_type, is_input, clickable) = if ios {
            let raw_type = attr_get(attrs, "type").unwrap_or(element.tag.as_str());
            let node_type = if raw_type.is_empty() {
                element.tag.clone()
            } else {
                raw_type.strip_prefix("XCUIElementType").unwrap_or(raw_type).to_string()
            };
            let is_input = IOS_INPUT_TYPES.contains(&element.tag.as_str());
            let clickable = attr_get(attrs, "enabled").unwrap_or("true") == "true";
            (node_type, is_input, clickable)
        } else {
            let raw_class = attr_get(attrs, "class").unwrap_or(element.tag.as_str());
            let node_type = raw_class.rsplit('.').next().unwrap_or(raw_class).to_string();
            let is_input = ANDROID_INPUT_CLASSES.contains(&raw_class);
            let clickable = attr_get(attrs, "clickable").unwrap_or("") == "true";
            (node_type, is_input, clickable)
        };

        let mut node = Map::new();
        node.insert("type".to_string(), Value::String(node_type));
        node.insert("label".to_string(), Value::String(String::new()));
        node.insert("value".to_string(), Value::String(String::new()));
        node.insert("id".to_string(), Value::String(String::new()));
        node.insert("bounds".to_string(), Value::String(String::new()));
        let map_order: &[(&str, &str)] =
            if ios { &IOS_ATTRIBUTE_MAP_ORDER } else { &ANDROID_ATTRIBUTE_MAP_ORDER };
        for (attr_name, legend_key) in map_order {
            if let Some(raw) = attr_get(attrs, attr_name) {
                if !raw.is_empty() {
                    let existing = node.get(*legend_key).and_then(Value::as_str).unwrap_or("");
                    if existing.is_empty() {
                        node.insert(legend_key.to_string(), Value::String(raw.to_string()));
                    }
                }
            }
        }
        if ios {
            let bounds = ios_bounds(attrs);
            node.insert("bounds".to_string(), Value::String(bounds));
        }
        node.insert("input".to_string(), Value::Bool(is_input));
        node.insert("clickable".to_string(), Value::Bool(clickable));

        let has_label = node.get("label").and_then(Value::as_str).unwrap_or("") != "";
        let has_value = node.get("value").and_then(Value::as_str).unwrap_or("") != "";
        let has_id = node.get("id").and_then(Value::as_str).unwrap_or("") != "";
        let has_input = node.get("input").and_then(Value::as_bool).unwrap_or(false);
        let has_clickable = node.get("clickable").and_then(Value::as_bool).unwrap_or(false);
        if has_label || has_value || has_id || has_input || has_clickable {
            nodes.push(Value::Object(node));
        }
    }
    let count = nodes.len();
    let mut out = Map::new();
    out.insert("platform".to_string(), Value::String(platform.to_string()));
    out.insert("node_count".to_string(), Value::from(count));
    out.insert("nodes".to_string(), Value::Array(nodes));
    Value::Object(out)
}

/// `root.iter()` document order — DFS preorder: the element first, then each
/// child subtree (ElementTree generator semantics).
fn iter_elements<'a>(root: &'a XmlElement) -> Vec<&'a XmlElement> {
    fn walk<'a>(el: &'a XmlElement, out: &mut Vec<&'a XmlElement>) {
        out.push(el);
        for child in &el.children {
            walk(child, out);
        }
    }
    let mut out = Vec::new();
    walk(root, &mut out);
    out
}

/// `_ios_bounds` (L365-373): `[x1,y1][x2,y2]` from the XCUITest geometry
/// attributes; missing/invalid -> `""` (`int(float(v))` truncation).
pub fn ios_bounds(attrs: &XmlAttrs) -> String {
    let parse = |name: &str| -> Option<i64> {
        let raw = attr_get(attrs, name)?;
        raw.trim().parse::<f64>().ok().map(|f| f.trunc() as i64)
    };
    match (parse("x"), parse("y"), parse("width"), parse("height")) {
        (Some(x), Some(y), Some(w), Some(h)) => format!("[{x},{y}][{},{}]", x + w, y + h),
        _ => String::new(),
    }
}

/// `render_screen_legend` (L375-399).
pub fn render_screen_legend(tree: &Value) -> String {
    let nodes = tree.get("nodes").and_then(Value::as_array).cloned().unwrap_or_default();
    let platform = tree.get("platform").and_then(Value::as_str).unwrap_or("unknown");
    let header = format!(
        "Device screen ({platform}) - {} visible elements. Use on-screen labels / accessibility ids as element identifiers. Input fields are marked [input].",
        nodes.len()
    );
    if let Some(err) = tree.get("error").and_then(Value::as_str) {
        if !err.is_empty() {
            return format!(
                "{header}\nError reading screen: {err}. Retry read_mobile_screen once, then report the failure."
            );
        }
    }
    let mut lines = vec![header];
    for (index, node) in nodes.iter().enumerate() {
        let mut description = node.get("type").and_then(Value::as_str).unwrap_or("unknown").to_string();
        if let Some(label) = str_field(node, "label") {
            description.push_str(&format!(" \"{label}\""));
        }
        if let Some(value) = str_field(node, "value") {
            description.push_str(&format!(" value=\"{value}\""));
        }
        if let Some(id) = str_field(node, "id") {
            description.push_str(&format!(" id={id}"));
        }
        if node.get("input").and_then(Value::as_bool).unwrap_or(false) {
            description.push_str(" [input]");
        }
        if node.get("clickable").and_then(Value::as_bool).unwrap_or(false) {
            description.push_str(" [clickable]");
        }
        if let Some(bounds) = str_field(node, "bounds") {
            description.push_str(&format!(" @{bounds}"));
        }
        lines.push(format!("[{index}] {description}"));
    }
    lines.join("\n")
}

fn str_field(node: &Value, key: &str) -> Option<String> {
    match node.get(key) {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

/// `_keycode_display_name` (L1163-1169): first table match wins.
pub fn keycode_display_name(keycode: i64) -> String {
    for (name, code) in ANDROID_KEYCODES.iter() {
        if *code == keycode {
            return name.to_string();
        }
    }
    format!("keycode {keycode}")
}

/// `_keycode_to_unicode_char` (L1171-1180).
pub fn keycode_to_unicode_char(keycode: i64) -> String {
    for (name, code) in ANDROID_KEYCODES.iter() {
        if *code == keycode && (*name == "enter" || *name == "return") {
            return "\u{e007}".to_string();
        }
    }
    if (29..=54).contains(&keycode) {
        return char::from_u32(b'a' as u32 + (keycode - 29) as u32)
            .map(|c| c.to_string())
            .unwrap_or_default();
    }
    if (7..=16).contains(&keycode) {
        return char::from_u32(b'0' as u32 + (keycode - 7) as u32)
            .map(|c| c.to_string())
            .unwrap_or_default();
    }
    String::new()
}

/// Python `format(x, "g")` for the timeout message builder (`{limit:g}`).
pub fn format_g(x: f64) -> String {
    if x.is_nan() {
        return "nan".to_string();
    }
    if x.is_infinite() {
        return if x < 0.0 { "-inf".to_string() } else { "inf".to_string() };
    }
    let neg = x < 0.0 || (x == 0.0 && x.is_sign_negative());
    let a = x.abs();
    // 6 significant digits, then strip trailing zeros (Python %g / ":g").
    let sci = format!("{a:.5e}");
    let (mant, exp_str) = sci.split_once('e').unwrap_or((sci.as_str(), "0"));
    let exp10: i64 = exp_str.parse().unwrap_or(0);
    let raw_digits: String = mant.chars().filter(|c| c.is_ascii_digit()).collect();
    let digits = raw_digits.trim_end_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    if !(-4..6).contains(&exp10) {
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        out.push_str(&format!("{exp10:+03}"));
    } else if exp10 < 0 {
        out.push_str("0.");
        for _ in 0..(-exp10 - 1) {
            out.push('0');
        }
        out.push_str(digits);
    } else {
        // Positional form: the decimal point sits after exp10+1 digits;
        // zero-pad the integer part when the stripped digits run short
        // (120.0 -> digits "12", point 3 -> "120").
        let point = (exp10 + 1) as usize;
        if digits.len() > point {
            out.push_str(&digits[..point]);
            out.push('.');
            out.push_str(&digits[point..]);
        } else {
            out.push_str(digits);
            for _ in 0..(point - digits.len()) {
                out.push('0');
            }
        }
    }
    out
}

/// Timeout message builder (L565-578, `AppiumTimeoutError` text).
pub fn timeout_message(limit: f64, identifier: &str) -> String {
    format!(
        "Appium did not respond within {}s for {}. Check that the Appium server at APPIUM_SERVER_URL ({}) is running and responsive (timeouts: APPIUM_COMMAND_TIMEOUT_SECONDS / APPIUM_SESSION_START_TIMEOUT_SECONDS).",
        format_g(limit),
        identifier,
        get_appium_server_url()
    )
}

/// `scroll` geometry (L935-949): returns the `perform_swipe` arguments.
pub fn scroll_geometry(
    width: i64,
    height: i64,
    direction: &str,
    percent: f64,
    duration_ms: i64,
) -> (i64, i64, i64, i64, i64) {
    let center_x = width.div_euclid(2);
    let span = ((height as f64 * percent).trunc() as i64).max(1);
    if direction == "up" {
        let start_y = (height as f64 * 0.3).trunc() as i64;
        let end_y = (height - 1).min(start_y + span);
        (center_x, start_y, center_x, end_y, duration_ms)
    } else {
        let start_y = (height as f64 * 0.7).trunc() as i64;
        let end_y = 0.max(start_y - span);
        (center_x, start_y, center_x, end_y, duration_ms)
    }
}

/// `_element_center` (L1156-1161): `int(x + w/2)`, `int(y + h/2)`.
pub fn element_center(location: (f64, f64), size: (f64, f64)) -> (i64, i64) {
    let (lx, ly) = location;
    let (w, h) = size;
    ((lx + w / 2.0).trunc() as i64, (ly + h / 2.0).trunc() as i64)
}

/// Build default Appium capabilities from the current mobile settings getters.
pub fn build_default_capabilities() -> Map<String, Value> {
    warn_if_platform_name_set();
    let device_os = get_device_os();
    let device_name = Value::String(get_device_name());
    let automation_name = Value::String(get_automation_name());
    let app = match (get_app_path(), get_apk_path()) {
        (Some(app), _) => Some(Value::String(app)),
        (None, Some(apk)) => Some(Value::String(apk)),
        (None, None) => None,
    };
    let platform_version = get_platform_version().map(Value::String);
    let udid = get_device_uuid().map(Value::String);
    let extra = reconcile_platform_name(&get_appium_capabilities());
    build_capabilities_for(
        &device_os,
        &device_name,
        Some(&automation_name),
        app.as_ref(),
        platform_version.as_ref(),
        udid.as_ref(),
        Some(&extra),
    )
}


pub struct AppiumManager {
    pub stake_id: String,
    pub driver: Option<Box<dyn AppiumDriver>>,
    pub factory_mode: Option<FactoryMode>,
    pub factory_driver: Option<Box<dyn AppiumDriver>>,
    pub session_capabilities: Map<String, Value>,
    pub tree_cache: Option<Value>,
    pub latest_video_path: Option<String>,
    pub record_video: bool,
    pub take_screenshots: bool,
    pub screenshots_dir: String,
    pub video_dir: String,
    pub now_unix: i64,

}

impl AppiumManager {
    /// Upstream `__init__` state snapshot resolving proof directories from configuration.
    pub fn new(stake_id: Option<&str>, now_unix: i64) -> Self {
        let stake_id = stake_id.unwrap_or("0").to_string();
        let conf = get_global_conf();
        let mut guard = conf.lock().unwrap_or_else(|p| p.into_inner());
        let record_video = guard.should_record_video().unwrap_or(true);
        let take_screenshots = guard.should_take_screenshots().unwrap_or(true);
        let proof_path = match guard.get_proof_path(Some(&stake_id)) {
            Ok(p) => p,
            Err(_) => format!("/tmp/hercules_mobile_proofs/{stake_id}"),
        };
        drop(guard);
        AppiumManager {
            stake_id,
            driver: None,
            factory_mode: None,
            factory_driver: None,
            session_capabilities: Map::new(),
            tree_cache: None,
            latest_video_path: None,
            record_video,
            take_screenshots,
            screenshots_dir: format!("{proof_path}/screenshots"),
            video_dir: format!("{proof_path}/videos"),
            now_unix,
        }
    }

    fn require_driver(&mut self) -> Result<&mut Box<dyn AppiumDriver>, MobileError> {
        match self.driver.as_mut() {
            Some(driver) => Ok(driver),
            None => Err(MobileError::mobile_environment(
                "No active Appium session. Please initialize a session first.",
            )),
        }
    }

    fn clear_accessibility_cache(&mut self) {
        self.tree_cache = None;
    }

    fn maybe_screenshot(&mut self, label: &str) {
        if !self.take_screenshots || self.driver.is_none() {
            return;
        }
        let _ = self.take_screenshot(Some(label));
    }

    fn bounded_connect(&mut self, identifier: &str) -> Result<Box<dyn AppiumDriver>, MobileError> {
        let mode = match &self.factory_mode {
            Some(m) => m.clone(),
            None => {
                return Err(MobileError::client_missing(APPIUM_INSTALL_HINT));
            }
        };
        match mode {
            FactoryMode::Driver => match self.factory_driver.take() {
                Some(d) => Ok(d),
                None => Err(MobileError::client_missing(APPIUM_INSTALL_HINT)),
            },
            FactoryMode::Hang => Err(MobileError::timeout(timeout_message(
                get_session_start_timeout_seconds(),
                identifier,
            ))),
            FactoryMode::Error(class, message) => Err(MobileError::new(&class, message)),
        }
    }

    pub fn create_session(&mut self) -> Result<(String, Map<String, Value>, bool), MobileError> {
        if self.driver.is_some() {
            let session_id = self
                .driver
                .as_ref()
                .map(|d| d.session_id().to_string())
                .unwrap_or_default();
            return Ok((session_id, self.session_capabilities.clone(), true));
        }
        let problems = validate_mobile_settings();
        if !problems.is_empty() {
            return Err(MobileError::mobile_environment(format!(
                "Invalid mobile configuration: {}",
                problems.join("; ")
            )));
        }
        let caps = build_default_capabilities();
        let server_url = get_appium_server_url();
        let mut driver = match self.bounded_connect("create_session") {
            Ok(d) => d,
            Err(e) => {
                // `except MobileEnvironmentError: raise` (family unwrapped).
                if e.mobile_env_family {
                    return Err(e);
                }
                return Err(MobileError::mobile_environment(format!(
                    "Could not start an Appium session at APPIUM_SERVER_URL ({server_url}): {}",
                    e.message
                )));
            }
        };
        let session_id = driver.session_id().to_string();
        if session_id.is_empty() {
            // Do not leak a half-open session: quit before reporting; the
            // factory keeps the driver (a retry would hit the same path).
            driver.quit();
            self.factory_driver = Some(driver);
            return Err(MobileError::mobile_environment(
                "Appium session did not report a session id; check the Appium server logs",
            ));
        }
        self.driver = Some(driver);
        self.session_capabilities = caps.clone();
        self.tree_cache = None;
        let _ = std::fs::create_dir_all(&self.screenshots_dir);
        let _ = std::fs::create_dir_all(&self.video_dir);
        self.start_screen_recording();
        Ok((session_id, self.session_capabilities.clone(), false))
    }

    /// `start_screen_recording` (L728-742): True only when actually started.
    pub fn start_screen_recording(&mut self) -> bool {
        if !self.record_video {
            return false;
        }
        let driver = match self.driver.as_mut() {
            Some(d) => d,
            None => return false,
        };
        driver.start_recording_screen();
        true
    }

    /// `stop_screen_recording` (L745-757) -> saved video path or None.
    pub fn stop_screen_recording(&mut self) -> Option<String> {
        if !self.record_video {
            return None;
        }
        let data = match self.driver.as_mut() {
            Some(driver) => driver.stop_recording_screen(),
            None => return None,
        };
        if data.is_empty() {
            return None;
        }
        Some(self.write_recording(&data))
    }

    /// `_write_recording` (L758-777): base64 decode -> `{stake}_{epoch}.mp4`.
    fn write_recording(&mut self, recording_data: &str) -> String {
        let video_bytes = b64_decode(recording_data);
        let _ = std::fs::create_dir_all(&self.video_dir);
        let epoch = self.now_unix;
        let video_name = if self.stake_id.is_empty() {
            format!("recording_{epoch}.mp4")
        } else {
            format!("{}_{}.mp4", self.stake_id, epoch)
        };
        let video_path = format!("{}/{video_name}", self.video_dir);
        let _ = std::fs::write(&video_path, &video_bytes);
        self.latest_video_path = Some(video_path.clone());
        video_path
    }

    pub fn get_latest_video_path(&self) -> Option<String> {
        self.latest_video_path.clone()
    }

    /// `quit_session` (L678-696): best-effort recording stop, then quit; the
    /// driver returns to the factory slot (upstream closure semantics).
    pub fn quit_session(&mut self) {
        if self.driver.is_none() {
            return;
        }
        let _ = self.stop_screen_recording();
        if let Some(mut driver) = self.driver.take() {
            driver.quit();
            self.factory_driver = Some(driver);
        }
        self.driver = None;
        self.session_capabilities = Map::new();
        self.tree_cache = None;
    }

    // -- element interaction -------------------------------------------------

    /// `_locate` (L826-845): try each locator strategy in order.
    fn locate(&mut self, identifier: &str) -> Result<ElementGeom, MobileError> {
        let driver = self.require_driver()?;
        let platform = get_device_os();
        let mut last_error: Option<String> = None;
        for (strategy, selector) in element_locators(identifier, &platform) {
            match driver.find_element(&strategy, &selector) {
                Ok(geom) => return Ok(geom),
                Err(e) => last_error = Some(e),
            }
        }
        Err(MobileError::mobile_environment(format!(
            "No element found for identifier {} (tried accessibility id and platform fallbacks): {}",
            crate::utils::model_utils::python_repr_str(identifier),
            last_error.unwrap_or_default()
        )))
    }

    pub fn find_element(&mut self, accessibility_id: &str) -> Result<ElementGeom, MobileError> {
        self.require_driver()?;
        self.locate(accessibility_id)
    }

    pub fn click_element(&mut self, accessibility_id: &str) -> Result<(), MobileError> {
        let driver = self.require_driver()?;
        let _ = driver;
        self.maybe_screenshot("click_element_start");
        let geom = self.locate(accessibility_id)?;
        let _ = geom; // element.click() is an untraced no-op
        self.clear_accessibility_cache();
        self.maybe_screenshot("click_element_end");
        Ok(())
    }

    pub fn enter_text(&mut self, accessibility_id: &str, _text: &str) -> Result<(), MobileError> {
        self.require_driver()?;
        self.maybe_screenshot("enter_text_start");
        let geom = self.locate(accessibility_id)?;
        let _ = geom; // element.send_keys(text) untraced
        self.clear_accessibility_cache();
        self.maybe_screenshot("enter_text_end");
        Ok(())
    }

    pub fn clear_text(&mut self, accessibility_id: &str) -> Result<(), MobileError> {
        self.require_driver()?;
        self.maybe_screenshot("clear_text_start");
        let geom = self.locate(accessibility_id)?;
        let _ = geom; // element.clear() untraced
        self.clear_accessibility_cache();
        self.maybe_screenshot("clear_text_end");
        Ok(())
    }

    pub fn long_press_element(&mut self, accessibility_id: &str, duration_ms: i64) -> Result<(), MobileError> {
        self.require_driver()?;
        self.maybe_screenshot("long_press_start");
        let geom = self.locate(accessibility_id)?;
        let (cx, cy) = element_center((geom.x, geom.y), (geom.width, geom.height));
        let hold_ms = duration_ms.max(0);
        let driver = self.require_driver()?;
        driver.execute_w3c_touch(cx, cy, hold_ms);
        self.clear_accessibility_cache();
        self.maybe_screenshot("long_press_end");
        Ok(())
    }

    // -- gestures ------------------------------------------------------------

    pub fn perform_tap(&mut self, x: i64, y: i64) -> Result<(), MobileError> {
        self.require_driver()?;
        self.maybe_screenshot("tap_start");
        let driver = self.require_driver()?;
        driver.execute_w3c_touch(x, y, 0);
        self.clear_accessibility_cache();
        self.maybe_screenshot("tap_end");
        Ok(())
    }

    pub fn perform_swipe(
        &mut self,
        start_x: i64,
        start_y: i64,
        end_x: i64,
        end_y: i64,
        duration_ms: i64,
    ) -> Result<(), MobileError> {
        self.require_driver()?;
        self.maybe_screenshot("swipe_start");
        let driver = self.require_driver()?;
        driver.swipe(start_x, start_y, end_x, end_y, duration_ms);
        self.clear_accessibility_cache();
        self.maybe_screenshot("swipe_end");
        Ok(())
    }

    pub fn scroll(&mut self, direction: &str, percent: f64, duration_ms: i64) -> Result<(), MobileError> {
        let viewport = self.get_viewport_size()?;
        let (cx, sy, ex, ey, ms) = scroll_geometry(viewport.0, viewport.1, direction, percent, duration_ms);
        self.perform_swipe(cx, sy, ex, ey, ms)
    }

    pub fn scroll_up(&mut self) -> Result<(), MobileError> {
        self.scroll("up", 0.4, 800)
    }

    pub fn scroll_down(&mut self) -> Result<(), MobileError> {
        self.scroll("down", 0.4, 800)
    }

    // -- device keys ---------------------------------------------------------

    pub fn press_key(&mut self, key_name: &Value) -> Result<(), MobileError> {
        let driver = self.require_driver()?;
        let _ = driver;
        if get_device_os() == "ios" {
            let key_char = ios_unicode_key(&py_str(key_name))?;
            let driver = self.require_driver()?;
            driver.execute_key_input(&key_char);
        } else {
            let keycode = android_keycode(&py_str(key_name))?;
            let driver = self.require_driver()?;
            driver.press_keycode(keycode, None);
        }
        self.clear_accessibility_cache();
        Ok(())
    }

    pub fn press_hardware_key(&mut self, key_name: &Value) -> Result<(), MobileError> {
        self.require_driver()?;
        if get_device_os() == "ios" {
            let normalized = py_strip(&py_str(key_name)).to_lowercase();
            let mapped = IOS_HARDWARE_BUTTONS_ORDER.iter().find(|(k, _)| *k == normalized);
            let mapped = match mapped {
                Some((_, v)) => *v,
                None => {
                    let supported: Vec<String> =
                        IOS_HARDWARE_BUTTONS_ORDER.iter().map(|(k, _)| k.to_string()).collect();
                    let mut sorted = supported.clone();
                    sorted.sort();
                    return Err(MobileError::new(
                        "ValueError",
                        format!(
                            "Hardware key {} is not supported on iOS. Supported: [{}]",
                            crate::utils::model_utils::python_repr_str(&py_str(key_name)),
                            sorted
                                .iter()
                                .map(|s| format!("'{}'", s))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                    ));
                }
            };
            let driver = self.require_driver()?;
            driver.execute_script("mobile: pressButton", &json!({ "name": mapped }));
            self.clear_accessibility_cache();
            return Ok(());
        }
        let keycode = android_hardware_keycode(&py_str(key_name))?;
        let driver = self.require_driver()?;
        driver.press_keycode(keycode, None);
        self.clear_accessibility_cache();
        Ok(())
    }

    pub fn press_key_sequence(&mut self, sequence: &Value) -> Result<(), MobileError> {
        self.require_driver()?;
        let segments = expand_key_sequence(&py_str(sequence))?;
        if get_device_os() == "ios" {
            let mut unmapped: Vec<String> = segments
                .iter()
                .filter(|(_mods, main)| keycode_to_unicode_char(*main).is_empty())
                .map(|(_mods, main)| keycode_display_name(*main))
                .collect();
            unmapped.sort();
            if !unmapped.is_empty() {
                return Err(MobileError::new(
                    "ValueError",
                    format!(
                        "Keys not supported in key sequences on iOS: {}. Use press_key with a supported key or an in-app alternative.",
                        unmapped.join(", ")
                    ),
                ));
            }
            if segments.iter().any(|(mods, _)| !mods.is_empty()) {
                let repr = crate::utils::model_utils::python_repr_str(&py_str(sequence));
                return Err(MobileError::new(
                    "ValueError",
                    format!(
                        "Modifier key combinations (e.g. Control+A) are not supported in key sequences on iOS: {repr}. Use an in-app alternative."
                    ),
                ));
            }
            let driver = self.require_driver()?;
            for (_mods, main) in &segments {
                driver.execute_key_input(&keycode_to_unicode_char(*main));
            }
        } else {
            let driver = self.require_driver()?;
            for (mods, main) in &segments {
                if !mods.is_empty() {
                    let bigs: Vec<py_json::big::Big> =
                        mods.iter().map(|c| py_json::big::Big::from_i64(*c)).collect();
                    let metastate = android_metastate(&bigs)?;
                    driver.press_keycode(*main, Some(metastate));
                } else {
                    driver.press_keycode(*main, None);
                }
            }
        }
        self.clear_accessibility_cache();
        Ok(())
    }

    pub fn press_back(&mut self) -> Result<(), MobileError> {
        self.require_driver()?;
        if get_device_os() == "ios" {
            self.ios_navigate_back()?;
        } else {
            let keycode = android_hardware_keycode("back")?;
            let driver = self.require_driver()?;
            driver.press_keycode(keycode, None);
        }
        self.clear_accessibility_cache();
        Ok(())
    }

    /// `_ios_navigate_back` (L1013-1030): class-chain back button, else the
    /// left-edge swipe.
    fn ios_navigate_back(&mut self) -> Result<(), MobileError> {
        let driver = self.require_driver()?;
        match driver.find_element(IOS_CLASS_CHAIN_LOCATOR, IOS_BACK_BUTTON_CLASS_CHAIN) {
            Ok(_geom) => Ok(()), // .click() untraced
            Err(_) => {
                let driver = self.require_driver()?;
                let (width, height) = driver.get_window_size();
                let end_x = ((width as f64 * 0.7).trunc() as i64).max(2);
                let driver = self.require_driver()?;
                driver.swipe(1, height.div_euclid(2), end_x, height.div_euclid(2), 300);
                Ok(())
            }
        }
    }

    pub fn press_home(&mut self) -> Result<(), MobileError> {
        self.require_driver()?;
        if get_device_os() == "ios" {
            let driver = self.require_driver()?;
            driver.execute_script("mobile: pressButton", &json!({ "name": "home" }));
        } else {
            let keycode = android_hardware_keycode("home")?;
            let driver = self.require_driver()?;
            driver.press_keycode(keycode, None);
        }
        self.clear_accessibility_cache();
        Ok(())
    }

    // -- screen reading ------------------------------------------------------

    /// `get_accessibility_tree` (L1087-1096): error trees are cached too
    /// (upstream quirk — a second read does not re-fetch `page_source`).
    pub fn get_accessibility_tree(&mut self, use_cache: bool) -> Result<Value, MobileError> {
        if use_cache {
            if let Some(cached) = &self.tree_cache {
                return Ok(cached.clone());
            }
        }
        let source = {
            let driver = self.require_driver()?;
            driver.page_source()
        };
        let tree = parse_accessibility_tree(Some(&source), &get_device_os());
        self.tree_cache = Some(tree.clone());
        Ok(tree)
    }

    /// `read_screen` (L1100-1108).
    pub fn read_screen(&mut self, use_cache: bool, refresh: bool) -> Result<String, MobileError> {
        let tree = self.get_accessibility_tree(use_cache && !refresh)?;
        Ok(render_screen_legend(&tree))
    }

    /// `take_screenshot` (L1112-1123): None when disabled.
    pub fn take_screenshot(&mut self, name: Option<&str>) -> Result<Option<String>, MobileError> {
        if !self.take_screenshots {
            return Ok(None);
        }
        self.require_driver()?;
        let _ = std::fs::create_dir_all(&self.screenshots_dir);
        let safe_name = safe_name(name.unwrap_or(""));
        let screenshot_path =
            format!("{}/{safe_name}_{}.png", self.screenshots_dir, self.now_unix);
        let driver = self.require_driver()?;
        driver.get_screenshot_as_file(&screenshot_path);
        Ok(Some(screenshot_path))
    }

    /// `get_viewport_size` (L1126-1130).
    pub fn get_viewport_size(&mut self) -> Result<(i64, i64), MobileError> {
        let driver = self.require_driver()?;
        let (w, h) = driver.get_window_size();
        Ok((w, h))
    }

    pub fn driver_calls_value(&self) -> Value {
        if let Some(d) = &self.driver {
            return Value::Array(d.calls());
        }
        if let Some(d) = &self.factory_driver {
            return Value::Array(d.calls());
        }
        Value::Array(Vec::new())
    }
}

/// `re.sub(r"[^A-Za-z0-9_.-]+", "_", name or "mobile_screenshot")` (L1119).
pub fn safe_name(name: &str) -> String {
    let name = if name.is_empty() { "mobile_screenshot" } else { name };
    let mut out = String::with_capacity(name.len());
    let mut run = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-' {
            out.push(c);
            run = false;
        } else {
            if !run {
                out.push('_');
                run = true;
            }
        }
    }
    out
}

/// Python `str(value)` for key names passed as JSON args (strings verbatim).
fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => crate::utils::model_utils::python_repr(other),
    }
}

/// Minimal standard-base64 decoder for the recording fixture payloads.
pub fn b64_decode(data: &str) -> Vec<u8> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut value_of = [255u8; 256];
    for (i, &c) in TABLE.iter().enumerate() {
        value_of[c as usize] = i as u8;
    }
    let mut out = Vec::with_capacity(data.len() / 4 * 3);
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    for b in data.bytes() {
        if b == b'=' || b == b'\n' || b == b'\r' {
            continue;
        }
        let v = value_of[b as usize];
        if v == 255 {
            continue;
        }
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            // Keep only the unconsumed low bits (the accumulator must not
            // carry finished bytes into the next group).
            acc &= (1u32 << bits) - 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_quoted_matches_cases() {
        assert_eq!(escape_quoted("a\"b\\c"), "a\\\"b\\\\c");
        assert_eq!(escape_quoted("\\\\"), "\\\\\\\\");
        assert_eq!(escape_quoted("\""), "\\\"");
        assert_eq!(escape_quoted(""), "");
        assert_eq!(escape_quoted("héllo"), "héllo");
    }

    #[test]
    fn locators_match_cases() {
        let locs = element_locators("com.app:id/btn", "android");
        assert_eq!(locs[0], ("accessibility id".to_string(), "com.app:id/btn".to_string()));
        assert_eq!(locs[1], ("id".to_string(), "com.app:id/btn".to_string()));
        assert_eq!(
            locs[2],
            ("-android uiautomator".to_string(), "new UiSelector().text(\"com.app:id/btn\")".to_string())
        );
        let locs = element_locators("He said \"hi\"\n", "ios");
        assert_eq!(locs[1], ("-ios predicate string".to_string(), "label == \"He said \\\"hi\\\"\n\"".to_string()));
        assert_eq!(element_locators("btn", "windows").len(), 3);
    }

    const ANDROID_XML: &str = "<hierarchy><node class='android.widget.EditText' text='admin' resource-id='com.app:id/user' content-desc='username field' bounds='[0,40][300,80]' clickable='true'/></hierarchy>";
    const IOS_XML: &str = "<hierarchy><node type='XCUIElementTypeTextField' name='usernameField' label='Username' value='admin' enabled='true' x='10.0' y='20.5' width='100' height='50'/></hierarchy>";

    #[test]
    fn tree_android_node_is_exact() {
        let tree = parse_accessibility_tree(Some(ANDROID_XML), "android");
        assert_eq!(
            py_json::dump(&tree),
            "{\"platform\":\"android\",\"node_count\":1,\"nodes\":[{\"type\":\"EditText\",\"label\":\"username field\",\"value\":\"admin\",\"id\":\"com.app:id/user\",\"bounds\":\"[0,40][300,80]\",\"input\":true,\"clickable\":true}]}"
        );
    }

    #[test]
    fn tree_ios_bounds_truncate_and_filter() {
        let tree = parse_accessibility_tree(Some(IOS_XML), "ios");
        let nodes = tree.get("nodes").and_then(Value::as_array).expect("nodes");
        assert_eq!(nodes.len(), 2); // root kept (enabled default true), field kept
        assert_eq!(nodes[0].get("type").and_then(Value::as_str), Some("hierarchy"));
        assert_eq!(nodes[1].get("bounds").and_then(Value::as_str), Some("[10,20][110,70]"));
        assert_eq!(nodes[1].get("input").and_then(Value::as_bool), Some(false));
    }

    #[test]
    fn error_paths_match_spec() {
        let tree = parse_accessibility_tree(Some("<!DOCTYPE foo [<!ENTITY x 'y'>]><hierarchy/>"), "android");
        assert_eq!(
            tree.get("error").and_then(Value::as_str),
            Some("page source declares a DTD/entities, which is not allowed")
        );
        let tree = parse_accessibility_tree(Some("<hierarchy><node></other>"), "android");
        assert_eq!(tree.get("error").and_then(Value::as_str), Some("mismatched tag: line 1, column 19"));
        let tree = parse_accessibility_tree(Some(""), "android");
        assert_eq!(tree.get("error").and_then(Value::as_str), Some("no element found: line 1, column 0"));
        let tree = parse_accessibility_tree(None, "android");
        assert_eq!(tree.get("error").and_then(Value::as_str), Some("no element found: line 1, column 0"));
        let tree = parse_accessibility_tree(Some(&"x".repeat(MAX_PAGE_SOURCE_CHARS + 1)), "android");
        assert_eq!(
            tree.get("error").and_then(Value::as_str),
            Some("page source too large (10000001 characters)")
        );
        let tree = parse_accessibility_tree(Some("<hierarchy/>"), "android");
        assert!(tree.get("error").is_none());
        assert_eq!(tree.get("node_count").and_then(Value::as_i64), Some(0));
    }

    #[test]
    fn legend_matches_cases() {
        let tree = parse_accessibility_tree(Some(ANDROID_XML), "android");
        assert_eq!(
            render_screen_legend(&tree),
            "Device screen (android) - 1 visible elements. Use on-screen labels / accessibility ids as element identifiers. Input fields are marked [input].\n[0] EditText \"username field\" value=\"admin\" id=com.app:id/user [input] [clickable] @[0,40][300,80]"
        );
        let tree = parse_accessibility_tree(Some("<hierarchy><node></other>"), "ios");
        assert!(render_screen_legend(&tree).ends_with(
            "\nError reading screen: mismatched tag: line 1, column 19. Retry read_mobile_screen once, then report the failure."
        ));
    }

    #[test]
    fn keycode_helpers_match_cases() {
        assert_eq!(keycode_display_name(66), "enter");
        assert_eq!(keycode_display_name(9999), "keycode 9999");
        assert_eq!(keycode_display_name(19), "up");
        assert_eq!(keycode_display_name(29), "keycode 29");
        assert_eq!(keycode_to_unicode_char(66), "\u{e007}");
        assert_eq!(keycode_to_unicode_char(29), "a");
        assert_eq!(keycode_to_unicode_char(54), "z");
        assert_eq!(keycode_to_unicode_char(7), "0");
        assert_eq!(keycode_to_unicode_char(16), "9");
        assert_eq!(keycode_to_unicode_char(61), "");
        assert_eq!(keycode_to_unicode_char(9999), "");
    }

    #[test]
    fn scroll_geometry_match_cases() {
        assert_eq!(scroll_geometry(1080, 1920, "up", 0.4, 800), (540, 576, 540, 1344, 800));
        assert_eq!(scroll_geometry(1080, 1920, "down", 0.4, 800), (540, 1344, 540, 576, 800));
        assert_eq!(scroll_geometry(1080, 1920, "up", 0.9, 800), (540, 576, 540, 1919, 800));
        assert_eq!(scroll_geometry(5, 1, "up", 0.4, 800), (2, 0, 2, 0, 800));
    }

    #[test]
    fn format_g_matches_python() {
        assert_eq!(format_g(120.0), "120");
        assert_eq!(format_g(180.0), "180");
        assert_eq!(format_g(0.05), "0.05");
        assert_eq!(format_g(0.5), "0.5");
        assert_eq!(format_g(1e-05), "1e-05");
        assert_eq!(format_g(1234567.0), "1.23457e+06");
    }

    #[test]
    fn timeout_message_shape() {
        let msg = timeout_message(0.05, "create_session");
        assert!(msg.starts_with("Appium did not respond within 0.05s for create_session. Check that the Appium server at APPIUM_SERVER_URL (http://127.0.0.1:4723) is running and responsive (timeouts: APPIUM_COMMAND_TIMEOUT_SECONDS / APPIUM_SESSION_START_TIMEOUT_SECONDS)."), "{msg}");
    }

    #[test]
    fn safe_name_regex_cases() {
        assert_eq!(safe_name("my shot/name"), "my_shot_name");
        assert_eq!(safe_name("a/b\\c:d e"), "a_b_c_d_e");
        assert_eq!(safe_name(""), "mobile_screenshot");
    }

    #[test]
    fn b64_decode_fixture() {
        assert_eq!(b64_decode("bW90ZS1hLXZpZGVv"), b"mote-a-video".to_vec());
    }
}
