
pub mod appium_manager;
pub mod capabilities;
pub mod keymaps;
pub mod prompts;
pub mod settings;
pub mod tools;

/// CPython `str.strip()` over the exact `str.isspace()` set: Unicode
/// White_Space (Rust `char::is_whitespace`) plus the four bidi separators
/// U+001C..U+001F that the White_Space property excludes but Python strips.
/// Shared by the three mobile modules wherever upstream calls `.strip()` on
/// setting values / key names.
pub(crate) fn py_strip(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}
