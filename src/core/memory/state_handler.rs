#![forbid(unsafe_code)]

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

use serde_json::{json, Map, Value};

/// Upstream `_state_string` — `defaultdict(str)` keyed by test id.
fn state_string() -> &'static Mutex<HashMap<String, String>> {
    static CELL: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Upstream `_state_dict` — `defaultdict(deque)` keyed by test id.
fn state_dict() -> &'static Mutex<HashMap<String, VecDeque<String>>> {
    static CELL: OnceLock<Mutex<HashMap<String, VecDeque<String>>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Upstream `get_global_conf().get_default_test_id()` — the state key.
fn current_test_id() -> String {
    let conf = crate::config::get_global_conf();
    let guard = conf.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.get_default_test_id().to_string()
}

/// Upstream `Dict[str, Union[str, None]]` return: `{"message": ...}`.
fn message_value(message: &str) -> Value {
    let mut map = Map::new();
    map.insert("message".to_string(), json!(message));
    Value::Object(map)
}

/// Upstream error path: `return {"error": str(e)}` (never raises).
fn error_value(message: String) -> Value {
    let mut map = Map::new();
    map.insert("error".to_string(), json!(message));
    Value::Object(map)
}

/// `", ".join(deque)` — Python str join over the run-context entries.
fn run_deque_text(deque: &VecDeque<String>) -> String {
    deque.iter().cloned().collect::<Vec<_>>().join(", ")
}

/// Upstream `store_data(text)` — conf-keyed wrapper.
pub fn store_data(text: &str) -> Value {
    store_data_for_test_id(&current_test_id(), text)
}

/// Parametric core of [`store_data`]: `_state_string[test_id] += text`.
pub fn store_data_for_test_id(test_id: &str, text: &str) -> Value {
    match store_data_inner(test_id, text) {
        Ok(()) => message_value("Text appended successfully."),
        Err(err) => error_value(err),
    }
}

fn store_data_inner(test_id: &str, text: &str) -> Result<(), String> {
    let mut map = state_string().lock().unwrap_or_else(|p| p.into_inner());
    let entry = map.entry(test_id.to_string()).or_default(); // defaultdict(str)
    entry.push_str(text);
    crate::log_info!(
        "Appended text to state. New state length: {}",
        entry.chars().count()
    );
    Ok(())
}

/// Upstream `store_run_data(text)` — conf-keyed wrapper.
pub fn store_run_data(text: &str) -> Value {
    store_run_data_for_test_id(&current_test_id(), text)
}

/// Parametric core of [`store_run_data`]: append, evict while `len > 2`
/// (popleft), then join `", "` for the log line (the return value is the
/// fixed message dict either way).
pub fn store_run_data_for_test_id(test_id: &str, text: &str) -> Value {
    match store_run_data_inner(test_id, text) {
        Ok(()) => message_value("Context Added successfully."),
        Err(err) => error_value(err),
    }
}

fn store_run_data_inner(test_id: &str, text: &str) -> Result<(), String> {
    let mut map = state_dict().lock().unwrap_or_else(|p| p.into_inner());
    let deque = map.entry(test_id.to_string()).or_default(); // defaultdict(deque)
    deque.push_back(text.to_string());
    while deque.len() > 2 {
        deque.pop_front();
    }
    let processed_text = run_deque_text(deque);
    crate::log_info!(
        "Added to context. New state length: {}",
        processed_text.chars().count()
    );
    Ok(())
}

/// Upstream `get_stored_data()` — conf-keyed wrapper.
pub fn get_stored_data() -> Value {
    get_stored_data_for_test_id(&current_test_id())
}

/// Parametric core of [`get_stored_data`]: the raw stored string (a fresh
/// key reads back `""` and inserts the empty entry, like `defaultdict`).
pub fn get_stored_data_for_test_id(test_id: &str) -> Value {
    match get_stored_data_inner(test_id) {
        Ok(s) => Value::String(s),
        Err(err) => error_value(err),
    }
}

fn get_stored_data_inner(test_id: &str) -> Result<String, String> {
    let mut map = state_string().lock().unwrap_or_else(|p| p.into_inner());
    let entry = map.entry(test_id.to_string()).or_default();
    crate::log_info!(
        "Retrieving current state. State length: {}",
        entry.chars().count()
    );
    Ok(entry.clone())
}

/// Upstream `get_run_data()` — conf-keyed wrapper.
pub fn get_run_data() -> Value {
    get_run_data_for_test_id(&current_test_id())
}

/// Parametric core of [`get_run_data`]: `", ".join(_state_dict[test_id])`
/// (a fresh key joins an empty deque to `""`).
pub fn get_run_data_for_test_id(test_id: &str) -> Value {
    match get_run_data_inner(test_id) {
        Ok(s) => Value::String(s),
        Err(err) => error_value(err),
    }
}

fn get_run_data_inner(test_id: &str) -> Result<String, String> {
    let mut map = state_dict().lock().unwrap_or_else(|p| p.into_inner());
    let deque = map.entry(test_id.to_string()).or_default();
    let processed_text = run_deque_text(deque);
    crate::log_info!(
        "Retrieving current context. State length: {}",
        processed_text.chars().count()
    );
    Ok(processed_text)
}

/// Upstream `clear_runtime_state()` — drop both process-global stores.
pub fn clear_runtime_state() {
    state_string()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clear();
    state_dict()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, OnceLock};

    fn msg_text(v: &Value) -> String {
        v.get("message").and_then(Value::as_str).unwrap_or_default().to_string()
    }

    /// Serializes the tests: the stores are process-global and
    /// `clear_runtime_state` drops every key (cargo runs tests in parallel).
    fn state_lock() -> &'static Mutex<()> {
        static CELL: OnceLock<Mutex<()>> = OnceLock::new();
        CELL.get_or_init(|| Mutex::new(()))
    }

    #[test]
    fn store_data_returns_fixed_message_dict() {
        let _seq = state_lock().lock().unwrap_or_else(|p| p.into_inner());
        let v = store_data_for_test_id("sh-msg-1", "hello");
        assert_eq!(msg_text(&v), "Text appended successfully.");
        assert_eq!(py_json_dump_shape(&v), r#"{"message":"Text appended successfully."}"#);
    }

    #[test]
    fn store_run_data_returns_fixed_message_dict() {
        let _seq = state_lock().lock().unwrap_or_else(|p| p.into_inner());
        let v = store_run_data_for_test_id("sh-msg-2", "ctx");
        assert_eq!(msg_text(&v), "Context Added successfully.");
        assert_eq!(py_json_dump_shape(&v), r#"{"message":"Context Added successfully."}"#);
    }

    /// serde_json rendering of the upstream dict (single insertion-ordered key).
    fn py_json_dump_shape(v: &Value) -> String {
        crate::utils::py_json::dump(v)
    }

    #[test]
    fn fresh_key_reads_back_empty_string() {
        let _seq = state_lock().lock().unwrap_or_else(|p| p.into_inner());
        // defaultdict(str): a missing key reads back "".
        assert_eq!(
            get_stored_data_for_test_id("sh-fresh-stored").as_str().unwrap_or_default(),
            ""
        );
        assert_eq!(
            get_run_data_for_test_id("sh-fresh-run").as_str().unwrap_or_default(),
            ""
        );
    }

    #[test]
    fn store_data_appends_across_calls() {
        let _seq = state_lock().lock().unwrap_or_else(|p| p.into_inner());
        let id = "sh-append-1";
        store_data_for_test_id(id, "alpha");
        store_data_for_test_id(id, "beta");
        store_data_for_test_id(id, "");
        assert_eq!(get_stored_data_for_test_id(id).as_str().unwrap_or_default(), "alphabeta");
    }

    #[test]
    fn store_run_data_joins_with_comma_space() {
        let _seq = state_lock().lock().unwrap_or_else(|p| p.into_inner());
        let id = "sh-run-join-1";
        store_run_data_for_test_id(id, "a");
        store_run_data_for_test_id(id, "b");
        assert_eq!(get_run_data_for_test_id(id).as_str().unwrap_or_default(), "a, b");
    }

    #[test]
    fn store_run_data_evicts_beyond_two() {
        let _seq = state_lock().lock().unwrap_or_else(|p| p.into_inner());
        // deque max 2: popleft while len > 2.
        let id = "sh-run-evict-1";
        for text in ["one", "two", "three", "four", "five"] {
            store_run_data_for_test_id(id, text);
        }
        assert_eq!(get_run_data_for_test_id(id).as_str().unwrap_or_default(), "four, five");
    }

    #[test]
    fn store_run_data_keeps_empty_entries_in_join() {
        let _seq = state_lock().lock().unwrap_or_else(|p| p.into_inner());
        let id = "sh-run-empty-1";
        store_run_data_for_test_id(id, "");
        store_run_data_for_test_id(id, "b");
        assert_eq!(get_run_data_for_test_id(id).as_str().unwrap_or_default(), ", b");
    }

    #[test]
    fn store_run_data_eviction_loop_terminates_bulk_appends() {
        let _seq = state_lock().lock().unwrap_or_else(|p| p.into_inner());
        let id = "sh-run-bulk-1";
        for i in 0..10_000 {
            store_run_data_for_test_id(id, &format!("t{}", i));
        }
        assert_eq!(get_run_data_for_test_id(id).as_str().unwrap_or_default(), "t9998, t9999");
    }

    #[test]
    fn keys_are_isolated_by_test_id() {
        let _seq = state_lock().lock().unwrap_or_else(|p| p.into_inner());
        store_data_for_test_id("sh-iso-a", "A");
        store_data_for_test_id("sh-iso-b", "B");
        assert_eq!(get_stored_data_for_test_id("sh-iso-a").as_str().unwrap_or_default(), "A");
        assert_eq!(get_stored_data_for_test_id("sh-iso-b").as_str().unwrap_or_default(), "B");
    }

    #[test]
    fn clear_runtime_state_drops_every_key() {
        let _seq = state_lock().lock().unwrap_or_else(|p| p.into_inner());
        store_data_for_test_id("sh-clear-1", "s");
        store_run_data_for_test_id("sh-clear-1", "r");
        clear_runtime_state();
        assert_eq!(get_stored_data_for_test_id("sh-clear-1").as_str().unwrap_or_default(), "");
        assert_eq!(get_run_data_for_test_id("sh-clear-1").as_str().unwrap_or_default(), "");
    }
}
