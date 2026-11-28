#![forbid(unsafe_code)]

use crate::utils::model_utils::python_repr_str;
use crate::utils::py_json;

#[derive(Debug, Clone)]
pub struct PyError {
    pub class: String,
    pub message: String,
}

impl PyError {
    pub fn new(class: &str, message: impl Into<String>) -> Self {
        Self { class: class.to_string(), message: message.into() }
    }
    fn value_error(message: impl Into<String>) -> Self {
        Self::new("ValueError", message)
    }
    fn type_error(message: impl Into<String>) -> Self {
        Self::new("TypeError", message)
    }
}

/// Upstream `ANDROID_KEYCODES` (keymaps.py L16-29), literal order preserved.
pub const ANDROID_KEYCODES: [(&str, i64); 12] = [
    ("enter", 66),
    ("return", 66),
    ("tab", 61),
    ("space", 62),
    ("backspace", 67),
    ("delete", 112),
    ("escape", 111),
    ("esc", 111),
    ("up", 19),
    ("down", 20),
    ("left", 21),
    ("right", 22),
];

/// Upstream `ANDROID_HARDWARE_KEYCODES` (keymaps.py L31-43).
pub const ANDROID_HARDWARE_KEYCODES: [(&str, i64); 10] = [
    ("volume_up", 24),
    ("volume_down", 25),
    ("power", 26),
    ("camera", 27),
    ("call", 5),
    ("end_call", 6),
    ("menu", 82),
    ("back", 4),
    ("home", 3),
    ("app_switch", 187),
];

/// Upstream `ANDROID_MODIFIER_KEYCODES` (keymaps.py L45-51).
pub const ANDROID_MODIFIER_KEYCODES: [(&str, i64); 5] = [
    ("ctrl", 113),
    ("control", 113),
    ("shift", 59),
    ("alt", 57),
    ("meta", 117),
];

/// Upstream `ANDROID_MODIFIER_METASTATES` (keymaps.py L57-63): keycode →
/// `META_*_ON | META_*_LEFT_ON` mask.
pub const ANDROID_MODIFIER_METASTATES: [(i64, i64); 4] =
    [(113, 0x1000 | 0x2000), (59, 0x1 | 0x40), (57, 0x2 | 0x10), (117, 0x10000 | 0x20000)];

/// Upstream `IOS_UNICODE_KEYS` (keymaps.py L65-78): value = private-use
/// unicode character, emitted raw (jdump `ensure_ascii=False`).
pub const IOS_UNICODE_KEYS: [(&str, &str); 11] = [
    ("enter", "\u{e007}"),
    ("return", "\u{e006}"),
    ("tab", "\u{e004}"),
    ("space", "\u{e00d}"),
    ("backspace", "\u{e003}"),
    ("delete", "\u{e017}"),
    ("escape", "\u{e00c}"),
    ("up", "\u{e013}"),
    ("down", "\u{e015}"),
    ("left", "\u{e012}"),
    ("right", "\u{e014}"),
];

fn find_code(table: &[(&str, i64)], key: &str) -> Option<i64> {
    table.iter().find(|(name, _)| *name == key).map(|(_, code)| *code)
}

/// Python `sorted(set(table))` rendered as a repr list (single quotes,
/// `", "` separators, codepoint order) for the `_lookup` error messages.
fn sorted_keys_repr(table: &[(&str, i64)]) -> String {
    let mut keys: Vec<&str> = table.iter().map(|(k, _)| *k).collect();
    keys.sort_unstable();
    keys.dedup();
    let items: Vec<String> = keys.iter().map(|k| python_repr_str(k)).collect();
    format!("[{}]", items.join(", "))
}

/// Upstream `_lookup` (keymaps.py L80-85):
/// `key = (name or "").strip().lower()`; miss →
/// `ValueError: Unknown key name: {name!r}. Supported keys: {sorted(set(table))}`.
fn lookup(table: &[(&str, i64)], sorted_repr: &str, name: &str) -> Result<i64, PyError> {
    let key = super::py_strip(name).to_lowercase();
    match find_code(table, &key) {
        Some(code) => Ok(code),
        None => Err(PyError::value_error(format!(
            "Unknown key name: {}. Supported keys: {}",
            python_repr_str(name),
            sorted_repr
        ))),
    }
}

/// Upstream `android_keycode(name)` — keyboard key name → Android keycode.
pub fn android_keycode(name: &str) -> Result<i64, PyError> {
    let sorted = sorted_keys_repr(&ANDROID_KEYCODES);
    lookup(&ANDROID_KEYCODES, &sorted, name)
}

/// Upstream `android_hardware_keycode(name)` — hardware button name → keycode.
pub fn android_hardware_keycode(name: &str) -> Result<i64, PyError> {
    let sorted = sorted_keys_repr(&ANDROID_HARDWARE_KEYCODES);
    lookup(&ANDROID_HARDWARE_KEYCODES, &sorted, name)
}

/// Upstream `ios_unicode_key(name)` — key name → private-use unicode
/// character (message differs from [`lookup`], keymaps.py L97-102).
pub fn ios_unicode_key(name: &str) -> Result<String, PyError> {
    let key = super::py_strip(name).to_lowercase();
    match IOS_UNICODE_KEYS.iter().find(|(n, _)| *n == key) {
        Some((_, ch)) => Ok((*ch).to_string()),
        None => {
            let mut keys: Vec<&str> = IOS_UNICODE_KEYS.iter().map(|(k, _)| *k).collect();
            keys.sort_unstable();
            let items: Vec<String> = keys.iter().map(|k| python_repr_str(k)).collect();
            Err(PyError::value_error(format!(
                "Unknown iOS key name: {}. Supported keys: [{}]",
                python_repr_str(name),
                items.join(", ")
            )))
        }
    }
}

/// Upstream `android_metastate(modifier_codes)` — OR the per-modifier
/// meta-state masks in press order; unknown keycode → `ValueError`
/// (`{code!r}` of the parsed int, digit text for bigints). No dedup:
/// `113,113` → 12288 (OR is idempotent).
pub fn android_metastate(codes: &[py_json::big::Big]) -> Result<i64, PyError> {
    let mut state: i64 = 0;
    for code in codes {
        let mask = match ANDROID_MODIFIER_METASTATES.iter().find(|(k, _)| py_json::big::Big::from_i64(*k) == *code) {
            Some((_, mask)) => *mask,
            None => {
                return Err(PyError::value_error(format!(
                    "Unknown modifier keycode: {}",
                    code.to_decimal_string()
                )))
            }
        };
        state |= mask;
    }
    Ok(state)
}

/// Upstream `single_char_keycode(char)` — single letter/digit → Android
/// keycode (`A`..`Z` are 29..54, `0`..`9` are 7..16).
///
/// Validates single-codepoint input; characters whose lowercase form expands
/// (such as `İ` → `"i\u{307}"`) trigger Python's multi-char `TypeError`.
pub fn single_char_keycode(s: &str) -> Result<i64, PyError> {
    if s.chars().count() != 1 {
        return Err(PyError::value_error(format!(
            "Expected a single character, got {}",
            python_repr_str(s)
        )));
    }
    let lowered = s.to_lowercase();
    if lowered.as_str() >= "a" && lowered.as_str() <= "z" {
        let mut chars = lowered.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) => {
                return Ok(29 + (c as i64 - 'a' as i64));
            }
            // ord() on the expanded lowercase string (e.g. "i̇" from 'İ').
            (Some(_), Some(_)) => {
                return Err(PyError::type_error(format!(
                    "ord() expected a character, but string of length {} found",
                    lowered.chars().count()
                )))
            }
            // Unreachable: "" fails the `"a" <= lowered` comparison above.
            (None, _) => {
                return Err(PyError::value_error(format!(
                    "Unsupported character for key sequence: {}",
                    python_repr_str(s)
                )))
            }
        }
    }
    // Digit check uses the ORIGINAL character (`"0" <= char <= "9"`).
    if let Some(c) = s.chars().next() {
        if ('0'..='9').contains(&c) {
            return Ok(7 + (c as i64 - '0' as i64));
        }
    }
    Err(PyError::value_error(format!(
        "Unsupported character for key sequence: {}",
        python_repr_str(s)
    )))
}

/// Upstream `expand_key_sequence(sequence)` — expand a human key sequence
/// (`,`-separated segments, `+`-separated modifiers) into press-order
/// `(modifier_keycodes, main_keycode)` tuples.
///
/// empty `+`-parts are dropped (`"ctrl++a"` → ctrl+a); a segment with no
/// surviving parts raises `Empty segment in key sequence: {sequence!r}` with
/// the FULL original sequence repr; the main key falls back to
/// [`single_char_keycode`] on the UNLOWERED name when it is one codepoint.
pub fn expand_key_sequence(sequence: &str) -> Result<Vec<(Vec<i64>, i64)>, PyError> {
    if sequence.is_empty() || super::py_strip(sequence).is_empty() {
        return Err(PyError::value_error("Key sequence must not be empty"));
    }
    let sorted_keys = sorted_keys_repr(&ANDROID_KEYCODES);
    let sorted_modifiers = sorted_keys_repr(&ANDROID_MODIFIER_KEYCODES);
    let mut expanded: Vec<(Vec<i64>, i64)> = Vec::new();
    for segment in sequence.split(',') {
        let parts: Vec<&str> = segment
            .split('+')
            .map(super::py_strip)
            .filter(|p| !p.is_empty())
            .collect();
        if parts.is_empty() {
            return Err(PyError::value_error(format!(
                "Empty segment in key sequence: {}",
                python_repr_str(sequence)
            )));
        }
        let mut modifier_codes: Vec<i64> = Vec::new();
        for modifier_name in &parts[..parts.len() - 1] {
            let mod_key = modifier_name.to_lowercase();
            match find_code(&ANDROID_MODIFIER_KEYCODES, &mod_key) {
                Some(code) => modifier_codes.push(code),
                None => {
                    return Err(PyError::value_error(format!(
                        "Unknown modifier name: {}. Supported modifiers: {}",
                        python_repr_str(modifier_name),
                        sorted_modifiers
                    )))
                }
            }
        }
        let main_name = parts[parts.len() - 1];
        let main = main_name.to_lowercase();
        let main_code = match find_code(&ANDROID_KEYCODES, &main) {
            Some(code) => code,
            None => {
                if main_name.chars().count() == 1 {
                    single_char_keycode(main_name)?
                } else {
                    return Err(PyError::value_error(format!(
                        "Unknown key name: {}. Supported keys: {} or a single letter/digit",
                        python_repr_str(main_name),
                        sorted_keys
                    )));
                }
            }
        };
        expanded.push((modifier_codes, main_code));
    }
    Ok(expanded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn android_keycodes_table_complete() {
        let expected = [
            ("enter", 66), ("return", 66), ("tab", 61), ("space", 62),
            ("backspace", 67), ("delete", 112), ("escape", 111), ("esc", 111),
            ("up", 19), ("down", 20), ("left", 21), ("right", 22),
        ];
        assert_eq!(ANDROID_KEYCODES, expected);
        for (name, code) in expected {
            assert_eq!(android_keycode(name).unwrap_or_default(), code, "{name}");
        }
    }

    #[test]
    fn android_hardware_table_matches_expected() {
        let expected = [
            ("volume_up", 24), ("volume_down", 25), ("power", 26), ("camera", 27),
            ("call", 5), ("end_call", 6), ("menu", 82), ("back", 4),
            ("home", 3), ("app_switch", 187),
        ];
        assert_eq!(ANDROID_HARDWARE_KEYCODES, expected);
        for (name, code) in expected {
            assert_eq!(android_hardware_keycode(name).unwrap_or_default(), code, "{name}");
        }
    }

    #[test]
    fn modifier_and_metastate_tables_match_expected() {
        assert_eq!(ANDROID_MODIFIER_KEYCODES,
            [("ctrl", 113), ("control", 113), ("shift", 59), ("alt", 57), ("meta", 117)]);
        assert_eq!(ANDROID_MODIFIER_METASTATES,
            [(113, 12288), (59, 65), (57, 18), (117, 196608)]);
    }

    #[test]
    fn ios_unicode_table_matches_expected() {
        let expected = [
            ("enter", "\u{e007}"), ("return", "\u{e006}"), ("tab", "\u{e004}"),
            ("space", "\u{e00d}"), ("backspace", "\u{e003}"), ("delete", "\u{e017}"),
            ("escape", "\u{e00c}"), ("up", "\u{e013}"), ("down", "\u{e015}"),
            ("left", "\u{e012}"), ("right", "\u{e014}"),
        ];
        assert_eq!(IOS_UNICODE_KEYS, expected);
        for (name, ch) in expected {
            assert_eq!(ios_unicode_key(name).unwrap_or_default(), ch, "{name}");
        }
    }

    #[test]
    fn lookups_are_case_and_whitespace_insensitive() {
        assert_eq!(android_keycode(" ENTER ").unwrap_or_default(), 66);
        assert_eq!(android_keycode("Enter").unwrap_or_default(), 66);
        assert_eq!(android_keycode("UP").unwrap_or_default(), 19);
        assert_eq!(android_keycode("Tab").unwrap_or_default(), 61);
        assert_eq!(android_hardware_keycode("Home").unwrap_or_default(), 3);
        assert_eq!(ios_unicode_key("Return").unwrap_or_default(), "\u{e006}");
        assert_eq!(ios_unicode_key(" TAB ").unwrap_or_default(), "\u{e004}");
    }

    #[test]
    fn empty_name_lookup_raises_sorted_keys_error() {
        let err = android_keycode("").unwrap_err();
        assert_eq!(err.class, "ValueError");
        assert_eq!(
            err.message,
            "Unknown key name: ''. Supported keys: ['backspace', 'delete', 'down', 'enter', \
             'esc', 'escape', 'left', 'return', 'right', 'space', 'tab', 'up']"
        );
    }

    #[test]
    fn unknown_lookups_raise_the_three_distinct_messages() {
        let err = android_keycode("noop").unwrap_err();
        assert_eq!(
            err.message,
            "Unknown key name: 'noop'. Supported keys: ['backspace', 'delete', 'down', 'enter', \
             'esc', 'escape', 'left', 'return', 'right', 'space', 'tab', 'up']"
        );
        let err = android_hardware_keycode("noop").unwrap_err();
        assert_eq!(
            err.message,
            "Unknown key name: 'noop'. Supported keys: ['app_switch', 'back', 'call', 'camera', \
             'end_call', 'home', 'menu', 'power', 'volume_down', 'volume_up']"
        );
        let err = ios_unicode_key("noop").unwrap_err();
        assert_eq!(
            err.message,
            "Unknown iOS key name: 'noop'. Supported keys: ['backspace', 'delete', 'down', \
             'enter', 'escape', 'left', 'return', 'right', 'space', 'tab', 'up']"
        );
    }

    #[test]
    fn metastate_or_combinations_match_expected() {
        let big = py_json::big::Big::from_i64;
        assert_eq!(android_metastate(&[big(113)]).unwrap_or_default(), 12288);
        assert_eq!(android_metastate(&[big(59)]).unwrap_or_default(), 65);
        assert_eq!(android_metastate(&[big(57)]).unwrap_or_default(), 18);
        assert_eq!(android_metastate(&[big(117)]).unwrap_or_default(), 196608);
        assert_eq!(android_metastate(&[big(113), big(59)]).unwrap_or_default(), 12353);
        assert_eq!(android_metastate(&[big(59), big(57)]).unwrap_or_default(), 83);
        // No dedup; OR is idempotent.
        assert_eq!(android_metastate(&[big(113), big(113)]).unwrap_or_default(), 12288);
        assert_eq!(android_metastate(&[big(59), big(113)]).unwrap_or_default(), 12353);
        assert_eq!(android_metastate(&[]).unwrap_or_default(), 0);
        let err = android_metastate(&[big(999)]).unwrap_err();
        assert_eq!(err.message, "Unknown modifier keycode: 999");
    }

    #[test]
    fn single_char_boundaries_match_expected() {
        assert_eq!(single_char_keycode("a").unwrap_or_default(), 29);
        assert_eq!(single_char_keycode("z").unwrap_or_default(), 54);
        assert_eq!(single_char_keycode("A").unwrap_or_default(), 29);
        assert_eq!(single_char_keycode("Z").unwrap_or_default(), 54);
        assert_eq!(single_char_keycode("0").unwrap_or_default(), 7);
        assert_eq!(single_char_keycode("9").unwrap_or_default(), 16);
        assert_eq!(single_char_keycode("5").unwrap_or_default(), 12);
    }

    #[test]
    fn single_char_errors_match_expected() {
        let err = single_char_keycode("").unwrap_err();
        assert_eq!(err.class, "ValueError");
        assert_eq!(err.message, "Expected a single character, got ''");
        let err = single_char_keycode("ab").unwrap_err();
        assert_eq!(err.message, "Expected a single character, got 'ab'");
        let err = single_char_keycode("é").unwrap_err();
        assert_eq!(err.message, "Unsupported character for key sequence: 'é'");
        let err = single_char_keycode(" ").unwrap_err();
        assert_eq!(err.message, "Unsupported character for key sequence: ' '");
        let err = single_char_keycode("ß").unwrap_err();
        assert_eq!(err.message, "Unsupported character for key sequence: 'ß'");
    }

    /// `"a" <= lowered <= "z"` range check, then `ord()` raises TypeError.
    #[test]
    fn single_char_turkish_i_raises_ord_type_error() {
        let err = single_char_keycode("İ").unwrap_err();
        assert_eq!(err.class, "TypeError");
        assert_eq!(err.message, "ord() expected a character, but string of length 2 found");
    }

    #[test]
    fn expand_sequences_match_expected() {
        let expand = |s: &str| expand_key_sequence(s).unwrap_or_default();
        assert_eq!(expand("Control+A,Enter"), vec![(vec![113], 29), (vec![], 66)]);
        assert_eq!(expand("ctrl+shift+s"), vec![(vec![113, 59], 47)]);
        assert_eq!(expand("a"), vec![(vec![], 29)]);
        assert_eq!(expand("5"), vec![(vec![], 12)]);
        assert_eq!(expand("shift+5"), vec![(vec![59], 12)]);
        assert_eq!(expand("ctrl+ctrl+a"), vec![(vec![113, 113], 29)]);
        assert_eq!(expand("meta+x"), vec![(vec![117], 52)]);
        // Empty `+`-parts are dropped.
        assert_eq!(expand("ctrl++a"), vec![(vec![113], 29)]);
        assert_eq!(expand("+a"), vec![(vec![], 29)]);
        assert_eq!(expand(" ctrl + a "), vec![(vec![113], 29)]);
        assert_eq!(expand("ALT+9"), vec![(vec![57], 16)]);
    }

    #[test]
    fn expand_errors_match_expected() {
        let err = expand_key_sequence("").unwrap_err();
        assert_eq!(err.class, "ValueError");
        assert_eq!(err.message, "Key sequence must not be empty");
        let err = expand_key_sequence("   ").unwrap_err();
        assert_eq!(err.message, "Key sequence must not be empty");
        let err = expand_key_sequence(",Enter").unwrap_err();
        assert_eq!(err.message, "Empty segment in key sequence: ',Enter'");
        let err = expand_key_sequence("Enter,").unwrap_err();
        assert_eq!(err.message, "Empty segment in key sequence: 'Enter,'");
        let err = expand_key_sequence("+++").unwrap_err();
        assert_eq!(err.message, "Empty segment in key sequence: '+++'");
        let err = expand_key_sequence("win+a").unwrap_err();
        assert_eq!(
            err.message,
            "Unknown modifier name: 'win'. Supported modifiers: \
             ['alt', 'control', 'ctrl', 'meta', 'shift']"
        );
        // Modifier repr keeps the ORIGINAL (stripped) spelling.
        let err = expand_key_sequence(" WIN +a").unwrap_err();
        assert_eq!(
            err.message,
            "Unknown modifier name: 'WIN'. Supported modifiers: \
             ['alt', 'control', 'ctrl', 'meta', 'shift']"
        );
        let err = expand_key_sequence("enter2").unwrap_err();
        assert_eq!(
            err.message,
            "Unknown key name: 'enter2'. Supported keys: ['backspace', 'delete', 'down', 'enter', \
             'esc', 'escape', 'left', 'return', 'right', 'space', 'tab', 'up'] or a single letter/digit"
        );
        let err = expand_key_sequence("alt+F1").unwrap_err();
        assert_eq!(
            err.message,
            "Unknown key name: 'F1'. Supported keys: ['backspace', 'delete', 'down', 'enter', \
             'esc', 'escape', 'left', 'return', 'right', 'space', 'tab', 'up'] or a single letter/digit"
        );
        // ord() TypeError through the single-char fallback.
        let err = expand_key_sequence("ctrl+İ").unwrap_err();
        assert_eq!(err.class, "TypeError");
        assert_eq!(err.message, "ord() expected a character, but string of length 2 found");
    }
}
