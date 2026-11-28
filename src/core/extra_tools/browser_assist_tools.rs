
use serde_json::{json, Map, Value};

use crate::config::get_global_conf;
use crate::utils::py_json;

pub trait ScreenshotSource {
    /// `await browser_manager.get_latest_screenshot_stream()`.
    fn latest_stream(&mut self) -> Option<Vec<u8>>;
    /// `await browser_manager.take_screenshots(label, page)` — the offline
    /// fallback never launches a browser.
    fn take_screenshots(&mut self, label: &str);
}

/// Offline screenshot source: `stream` is served on every call, or `None`
/// exercises the no-stream fallback path.
#[derive(Debug, Default, Clone)]
pub struct OfflineScreens {
    pub stream: Option<Vec<u8>>,
}

impl ScreenshotSource for OfflineScreens {
    fn latest_stream(&mut self) -> Option<Vec<u8>> {
        self.stream.clone()
    }

    fn take_screenshots(&mut self, _label: &str) {}
}

/// Outcome of invoking a browser helper tool (`Text`, serialized `ErrorDict`, or `Raise`).
#[derive(Debug, Clone, PartialEq)]
pub enum ToolOutput {
    Text(String),
    ErrorDict(String),
    Raise(String, String),
}

impl ToolOutput {
    /// Render tool outcomes as serialized JSON strings or map `Raise` to domain errors.
    pub fn render(&self) -> String {
        match self {
            ToolOutput::Text(s) => s.clone(),
            ToolOutput::ErrorDict(msg) => {
                let mut map = Map::new();
                map.insert("error".to_string(), Value::String(msg.clone()));
                py_json::dump(&Value::Object(map))
            }
            ToolOutput::Raise(class, message) => format!("{class}: {message}"),
        }
    }
}

/// Format `os.strerror`-style text for catch-all `{"error": str(e)}` responses.
fn io_error_text(err: &std::io::Error, path: &str) -> String {
    match err.raw_os_error() {
        Some(code) => {
            let full = err.to_string();
            let text = full
                .split(" (os error")
                .next()
                .unwrap_or(&full)
                .to_string();
            format!("[Errno {code}] {text}: '{path}'")
        }
        None => err.to_string(),
    }
}

/// Title slug: `title.replace(" ", "_").replace("/", "_").replace(":", "_").lower() + f"_{timestamp}"`.
pub fn slug_with_timestamp(title: &str, timestamp: i64) -> String {
    let base = title
        .replace(' ', "_")
        .replace('/', "_")
        .replace(':', "_")
        .to_lowercase();
    format!("{base}_{timestamp}")
}

pub(crate) fn capture_or_error_internal(source: &mut dyn ScreenshotSource, fallback_label: &str) -> Option<Vec<u8>> {
    let mut stream = source.latest_stream();
    if stream.is_none() {
        source.take_screenshots(fallback_label);
        stream = source.latest_stream();
    }
    stream
}

pub fn take_browser_screenshot(
    title: &str,
    now_unix: i64,
    source: &mut dyn ScreenshotSource,
) -> ToolOutput {
    // Return structured error dicts on capture failure inside the outer handler.
    let stream = match capture_or_error_internal(source, "browser_screenshot") {
        Some(s) => s,
        None => return ToolOutput::ErrorDict("Failed to capture current browser view".to_string()),
    };
    // proof_path = get_global_conf().get_proof_path() or "."
    let proof_path = match proof_path_or_dot() {
        Ok(p) => p,
        Err(msg) => return ToolOutput::ErrorDict(msg),
    };
    let screenshots_dir = py_join(&proof_path, "browser_screenshots");
    if let Err(e) = std::fs::create_dir_all(&screenshots_dir) {
        return ToolOutput::ErrorDict(io_error_text(&e, &screenshots_dir));
    }
    let base_filename = slug_with_timestamp(title, now_unix);
    let screenshot_file = py_join(&screenshots_dir, &format!("{base_filename}.png"));
    if let Err(e) = std::fs::write(&screenshot_file, &stream) {
        return ToolOutput::ErrorDict(io_error_text(&e, &screenshot_file));
    }
    ToolOutput::Text(format!("Screenshot saved successfully to: {screenshot_file}"))
}

pub fn capture_the_screen(
    cwd_base: &str,
    source: &mut dyn ScreenshotSource,
) -> ToolOutput {
    let stream = match capture_or_error_internal(source, "browser_snapshot") {
        Some(s) => s,
        None => return ToolOutput::ErrorDict("Failed to capture current browser view".to_string()),
    };
    let screenshots_dir = py_join(cwd_base, "log_files");
    if let Err(e) = std::fs::create_dir_all(&screenshots_dir) {
        return ToolOutput::ErrorDict(io_error_text(&e, &screenshots_dir));
    }
    let screenshot_file = py_join(&screenshots_dir, "current_page.png");
    if let Err(e) = std::fs::write(&screenshot_file, &stream) {
        return ToolOutput::ErrorDict(io_error_text(&e, &screenshot_file));
    }
    ToolOutput::Text("log_files/current_page.png".to_string())
}

/// Resolve `get_global_conf().get_proof_path()`, falling back to `"."`.
pub fn proof_path_or_dot() -> Result<String, String> {
    let conf = get_global_conf();
    let mut guard = conf.lock().unwrap_or_else(|p| p.into_inner());
    match guard.get_proof_path(None) {
        Ok(p) => Ok(if p.is_empty() { ".".to_string() } else { p }),
        Err(e) => Err(format!(
            "{}: {}",
            e.class(),
            e.message()
        )),
    }
}

/// `os.path.join` for the joined path literals used here (POSIX-forward, no
/// trailing-slash surprises for the fixed components used by this module).
pub(crate) fn py_join(base: &str, name: &str) -> String {
    if base.is_empty() {
        return name.to_string();
    }
    if base.ends_with('/') {
        return format!("{base}{name}");
    }
    format!("{base}/{name}")
}

pub(crate) fn error_dict_value(message: &str) -> Value {
    json!({ "error": message })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FixedSource(Option<Vec<u8>>);
    impl ScreenshotSource for FixedSource {
        fn latest_stream(&mut self) -> Option<Vec<u8>> {
            self.0.clone()
        }
        fn take_screenshots(&mut self, _label: &str) {}
    }

    #[test]
    fn slug_rules_match_cases() {
        assert_eq!(slug_with_timestamp("My Weird/Title: v2", 1234567890), "my_weird_title__v2_1234567890");
        assert_eq!(slug_with_timestamp("plain title", 1234567890), "plain_title_1234567890");
        assert_eq!(slug_with_timestamp("UPPER/Case:Mix", 1234567890), "upper_case_mix_1234567890");
        assert_eq!(slug_with_timestamp("", 1234567890), "_1234567890");
        assert_eq!(slug_with_timestamp("cmd=x", 1234567890), "cmd=x_1234567890");
        assert_eq!(slug_with_timestamp("trailing spaces  ", 1234567890), "trailing_spaces___1234567890");
    }

    #[test]
    fn no_stream_yields_expected_error_dict() {
        let mut src = FixedSource(None);
        let out = take_browser_screenshot("My Shot", 1234567890, &mut src);
        assert_eq!(
            out.render(),
            "{\"error\":\"Failed to capture current browser view\"}"
        );
        let mut src = FixedSource(None);
        let out = capture_the_screen("/tmp/hercules_workspace", &mut src);
        assert_eq!(
            out.render(),
            "{\"error\":\"Failed to capture current browser view\"}"
        );
    }

    #[test]
    fn success_message_uses_proof_path_shape() {
        let mut src = FixedSource(Some(b"png-bytes".to_vec()));
        let out = take_browser_screenshot("My Weird/Title: v2", 1234567890, &mut src);
        match &out {
            ToolOutput::Text(msg) => {
                assert!(msg.starts_with("Screenshot saved successfully to: "), "{msg}");
                assert!(msg.ends_with("/browser_screenshots/my_weird_title__v2_1234567890.png"), "{msg}");
            }
            other => panic!("expected text output, got {other:?}"),
        }
        let mut src = FixedSource(Some(b"png-bytes".to_vec()));
        let out = capture_the_screen("/tmp/herc_fixed_cwd", &mut src);
        assert_eq!(out.render(), "log_files/current_page.png");
    }
}
