#![forbid(unsafe_code)]

use std::sync::OnceLock;

use crate::core::tool_registry::register_tool;

/// Upstream `@tool` registration for `read_clipboard`.
fn ensure_registered() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        register_tool(
            &["browser_nav_agent"],
            "Reads the clipboard content from the current page.\n    Accepts a parameter to specify the clipboard type: 'text' for plain text\n    or 'binary' for a binary object representation.",
            "read_clipboard",
        );
    });
}

/// The routed branch of `read_clipboard` (`text` reads
/// `navigator.clipboard.readText()`, `binary` reads `navigator.clipboard.read()`
/// — both browser-only, unreachable offline).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardBranch {
    Text,
    Binary,
}

pub fn clipboard_route(clipboard_type: &str) -> Result<ClipboardBranch, ClipboardError> {
    match clipboard_type.to_lowercase().as_str() {
        "text" => Ok(ClipboardBranch::Text),
        "binary" => Ok(ClipboardBranch::Binary),
        _ => Err(ClipboardError::invalid_type()),
    }
}

pub fn read_clipboard_offline(clipboard_type: &str) -> Result<ClipboardBranch, ClipboardError> {
    ensure_registered();
    crate::log_info!("Executing read_clipboard with type: {}", clipboard_type);
    let page = None::<PageHandle>;
    if page.is_none() {
        return Err(ClipboardError::no_page());
    }
    clipboard_route(clipboard_type)
}

#[derive(Debug)]
pub struct PageHandle;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardError {
    pub class: &'static str,
    pub message: String,
}

impl ClipboardError {
    fn invalid_type() -> Self {
        ClipboardError {
            class: "ValueError",
            message: "Invalid clipboard_type. Must be 'text' or 'binary'.".to_string(),
        }
    }

    fn no_page() -> Self {
        ClipboardError {
            class: "ValueError",
            message: "No active page found. Please open a page first.".to_string(),
        }
    }
}

impl std::fmt::Display for ClipboardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routing_is_case_insensitive() {
        assert_eq!(clipboard_route("text"), Ok(ClipboardBranch::Text));
        assert_eq!(clipboard_route("TEXT"), Ok(ClipboardBranch::Text));
        assert_eq!(clipboard_route("Text"), Ok(ClipboardBranch::Text));
        assert_eq!(clipboard_route("binary"), Ok(ClipboardBranch::Binary));
        assert_eq!(clipboard_route("Binary"), Ok(ClipboardBranch::Binary));
        assert_eq!(clipboard_route("BINARY"), Ok(ClipboardBranch::Binary));
    }

    #[test]
    fn routing_rejects_invalid_and_edge_types() {
        let err = clipboard_route("file").unwrap_err();
        assert_eq!(err.class, "ValueError");
        assert_eq!(err.message, "Invalid clipboard_type. Must be 'text' or 'binary'.");
        // Empty and whitespace-padded types do not match after `.lower()`.
        assert_eq!(
            clipboard_route("").unwrap_err().message,
            "Invalid clipboard_type. Must be 'text' or 'binary'."
        );
        assert_eq!(
            clipboard_route("text ").unwrap_err().message,
            "Invalid clipboard_type. Must be 'text' or 'binary'."
        );
    }

    #[test]
    fn offline_read_surfaces_no_page_before_type_check() {
        for arg in ["text", "binary", "bogus", ""] {
            let err = read_clipboard_offline(arg).unwrap_err();
            assert_eq!(err.class, "ValueError");
            assert_eq!(err.message, "No active page found. Please open a page first.");
        }
    }

    #[test]
    fn registration_is_idempotent_metadata() {
        ensure_registered();
        let before = crate::core::tool_registry::tools_for_agent("browser_nav_agent");
        ensure_registered();
        ensure_registered();
        let after = crate::core::tool_registry::tools_for_agent("browser_nav_agent");
        assert_eq!(before.len(), after.len());
        assert!(after.iter().any(|(name, _)| name == "read_clipboard"));
    }
}
