#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/core/post_process_responses.py`.
//!
//! Termination-check callbacks used by the agent loops. The telemetry
//! `add_event` call is excluded (live service) and logged instead.

use std::sync::Mutex;

use serde_json::Value;

use crate::utils::ui_messagetype::MessageType;

/// Upstream module global `last_agent_response` (set by the user-proxy
/// callback).
static LAST_AGENT_RESPONSE: Mutex<Option<String>> = Mutex::new(None);

/// The last agent response captured by the user-proxy termination check.
pub fn last_agent_response() -> Option<String> {
    LAST_AGENT_RESPONSE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

fn set_last_agent_response(value: Option<String>) {
    *LAST_AGENT_RESPONSE.lock().unwrap_or_else(|p| p.into_inner()) = value;
}

/// Legacy callback for user-proxy termination checks, matching Python container
/// truthiness and exception behavior on invalid message shapes.
pub fn final_reply_callback_user_proxy(messages: &[Value]) -> Result<(bool, Option<String>), PostProcessError> {
    // `messages[-1]` on an empty list raises IndexError upstream.
    let last_message = match messages.last() {
        Some(m) => m,
        None => {
            return Err(PostProcessError {
                class: "IndexError",
                message: "list index out of range".to_string(),
            });
        }
    };
    crate::log_debug!("Post Process Message (User Proxy):%s {}", py_message_repr(last_message));
    // `last_message.get("content")` — only dicts have `.get`; every other
    // message shape (None, int, float, str, list, bool) raises AttributeError.
    let content = match last_message.as_object() {
        Some(map) => map.get("content").cloned().unwrap_or(Value::Null),
        None => {
            return Err(PostProcessError {
                class: "AttributeError",
                message: format!(
                    "'{}' object has no attribute 'get'",
                    crate::config::py_type_name(last_message)
                ),
            });
        }
    };
    if crate::config::py_truthy(&content) {
        // `"##TERMINATE##" in last_message["content"]` — Python membership
        // semantics per container kind (dict checks keys, list compares items).
        let contains_terminate = match &content {
            Value::String(text) => text.contains("##TERMINATE##"),
            Value::Object(map) => map.contains_key("##TERMINATE##"),
            Value::Array(items) => items.iter().any(|it| it.as_str() == Some("##TERMINATE##")),
            other => {
                // `in` on a scalar (int/float/bool) raises TypeError upstream
                return Err(PostProcessError {
                    class: "TypeError",
                    message: format!(
                        "argument of type '{}' is not a container or iterable",
                        crate::config::py_type_name(other)
                    ),
                });
            }
        };
        if contains_terminate {
            // `last_message["content"].replace("##TERMINATE##", "")` — the
            // assignment (and the module-global store) happens after `.replace`
            // raises, so non-str content never touches the global.
            let response = match &content {
                Value::String(text) => {
                    let stripped = text.replace("##TERMINATE##", "").trim().to_string();
                    // Upstream assigns the module global before the truthiness
                    // check, so the stripped (possibly empty) string is stored
                    // even when termination is not signalled.
                    set_last_agent_response(Some(stripped.clone()));
                    stripped
                }
                _ => {
                    return Err(PostProcessError {
                        class: "AttributeError",
                        message: format!(
                            "'{}' object has no attribute 'replace'",
                            crate::config::py_type_name(&content)
                        ),
                    });
                }
            };
            if !response.is_empty() {
                crate::log_debug!("*****Final Reply*****");
                crate::log_debug!("Final Response:%s {}", response);
                crate::log_debug!("*********************");
                return Ok((true, None));
            }
        }
    }
    Ok((false, None))
}

/// Python `str(dict)`-ish rendering used in the debug log line (compact JSON;
/// documented approximation of the dict repr).
fn py_message_repr(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// Planner-agent termination callback: emits a STEP telemetry event (logged
/// only in this port — telemetry excluded) and never terminates.
#[allow(clippy::too_many_arguments)]
pub fn final_reply_callback_planner_agent(
    message: &str,
    message_type: MessageType,
    stake_id: &str,
    helper_name: &str,
    is_assert: bool,
    is_passed: bool,
    assert_summary: &str,
    is_terminated: bool,
    is_completed: bool,
    final_response: &str,
) -> Result<(bool, Option<String>), PostProcessError> {
    let _ = (
        message,
        stake_id,
        helper_name,
        is_assert,
        is_passed,
        assert_summary,
        is_terminated,
        is_completed,
        final_response,
    );
    crate::log_info!("[telemetry:STEP] {}", message_type.value());
    Ok((false, None))
}

/// Test hook to reset the module-global last response between scenarios.
#[cfg(test)]
pub(crate) fn reset_last_agent_response_for_tests() {
    set_last_agent_response(None);
}

#[derive(Debug, Clone)]
pub struct PostProcessError {
    pub class: &'static str,
    pub message: String,
}

impl PostProcessError {
    pub fn class(&self) -> &'static str {
        self.class
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for PostProcessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

impl std::error::Error for PostProcessError {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Serialize tests: they share the module-global last response.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn user_proxy_detects_terminate() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        reset_last_agent_response_for_tests();
        let messages = vec![json!({"content": "all good ##TERMINATE##"}), json!({"content": "done ##TERMINATE## now"})];
        let (terminated, extra) = final_reply_callback_user_proxy(&messages).unwrap();
        assert!(terminated);
        assert!(extra.is_none());
        // Python .strip() only trims the ends: "done " + " now" keeps the
        // internal double space.
        assert_eq!(last_agent_response().as_deref(), Some("done  now"));
    }

    #[test]
    fn user_proxy_no_terminate_keeps_going() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        reset_last_agent_response_for_tests();
        let messages = vec![json!({"content": "keep working"})];
        let (terminated, extra) = final_reply_callback_user_proxy(&messages).unwrap();
        assert!(!terminated);
        assert!(extra.is_none());
        assert!(last_agent_response().is_none());
    }

    #[test]
    fn user_proxy_empty_body_does_not_terminate() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        // "##TERMINATE##" with nothing after strip -> falsy -> not terminated.
        let messages = vec![json!({"content": "##TERMINATE##"})];
        let (terminated, _) = final_reply_callback_user_proxy(&messages).unwrap();
        assert!(!terminated);
    }

    #[test]
    fn user_proxy_error_paths() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        // Empty message list -> IndexError.
        let err = final_reply_callback_user_proxy(&[]).unwrap_err();
        assert_eq!(err.class, "IndexError");
        // Non-string content -> TypeError on the `in` check.
        let messages = vec![json!({"content": 42})];
        let err = final_reply_callback_user_proxy(&messages).unwrap_err();
        assert_eq!(err.class, "TypeError");
    }

    #[test]
    fn user_proxy_dict_cases() {
        use crate::core::post_process_responses::final_reply_callback_user_proxy as cb;
        let _g = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        reset_last_agent_response_for_tests();

        let cases: Vec<(&str, Value, Result<bool, (&str, &str)>)> = vec![
            ("dict-content", json!([{"content": {"a": 1}}]), Ok(false)),
            (
                "terminate-list-content",
                json!([{"content": ["##TERMINATE##"]}]),
                Err(("AttributeError", "'list' object has no attribute 'replace'")),
            ),
            // content int -> membership on int -> TypeError (py 3.14 wording).
            (
                "int-content",
                json!([{"content": 123}]),
                Err(("TypeError", "argument of type 'int' is not a container or iterable")),
            ),
            (
                "bool-content",
                json!([{"content": true}]),
                Err(("TypeError", "argument of type 'bool' is not a container or iterable")),
            ),
            // last message null -> `.get` on NoneType -> AttributeError.
            (
                "null-message",
                json!([null]),
                Err(("AttributeError", "'NoneType' object has no attribute 'get'")),
            ),
            // empty messages -> IndexError.
            ("empty-messages", json!([]), Err(("IndexError", "list index out of range"))),
            // happy path intact: non-dict earlier element ignored, last is dict.
            ("non-dict-prefix", json!(["terminate: yes", {"content": "x"}]), Ok(false)),
            (
                "float-content",
                json!([{"content": 1.5}]),
                Err(("TypeError", "argument of type 'float' is not a container or iterable")),
            ),
            // Falsy contents never reach the membership check.
            ("zero-content", json!([{"content": 0}]), Ok(false)),
            ("false-content", json!([{"content": false}]), Ok(false)),
            ("empty-dict-content", json!([{"content": {}}]), Ok(false)),
            ("empty-list-content", json!([{"content": []}]), Ok(false)),
            ("float-zero-content", json!([{"content": 0.0}]), Ok(false)),
            (
                "dict-key-terminate",
                json!([{"content": {"##TERMINATE##": 1}}]),
                Err(("AttributeError", "'dict' object has no attribute 'replace'")),
            ),
            ("dict-val-terminate", json!([{"content": {"content": "##TERMINATE##"}}]), Ok(false)),
            (
                "list-with-terminate",
                json!([{"content": [1, 2, "##TERMINATE##"]}]),
                Err(("AttributeError", "'list' object has no attribute 'replace'")),
            ),
            ("list-no-terminate", json!([{"content": [1, 2, 3]}]), Ok(false)),
            ("plain-string", json!([{"content": "plain string"}]), Ok(false)),
            // Non-dict last message -> AttributeError on `.get`.
            ("int-message", json!([5]), Err(("AttributeError", "'int' object has no attribute 'get'"))),
            ("str-message", json!(["string"]), Err(("AttributeError", "'str' object has no attribute 'get'"))),
            ("list-message", json!([[1, 2]]), Err(("AttributeError", "'list' object has no attribute 'get'"))),
            ("float-message", json!([1.5]), Err(("AttributeError", "'float' object has no attribute 'get'"))),
            ("bool-true-message", json!([true]), Err(("AttributeError", "'bool' object has no attribute 'get'"))),
            ("bool-false-message", json!([false]), Err(("AttributeError", "'bool' object has no attribute 'get'"))),
        ];
        for (name, msgs, expected) in cases {
            let list: &[Value] = msgs.as_array().expect("fixture must decode to a list");
            match expected {
                Ok(term) => {
                    let got = cb(list).unwrap_or_else(|e| panic!("[{name}] unexpected Err: {e}"));
                    assert_eq!(got, (term, None), "[{name}] tuple mismatch");
                }
                Err((class, msg)) => {
                    let err = cb(list).unwrap_err();
                    assert_eq!((err.class, err.message.as_str()), (class, msg), "[{name}] error mismatch");
                }
            }
        }
    }

    #[test]
    fn user_proxy_number_edges() {
        use crate::core::post_process_responses::final_reply_callback_user_proxy as cb;
        use crate::utils::py_json::{self, NumKind};
        use serde_json::Number;
        let _g = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        reset_last_agent_response_for_tests();

        let nan = py_json::number_from_raw("NaN".to_string());
        let inf = py_json::number_from_raw("Infinity".to_string());
        let big = py_json::number_from_raw("100000000000000000000000".to_string());
        assert_eq!(py_json::number_kind(&nan), NumKind::Special);

        // Helper: {"content": <number>} as an Object Value (raw-literal numbers
        // cannot go through the `json!` macro — its serializer re-validates the
        // token and rejects the NaN/Infinity markers).
        fn content_of(n: Number) -> Vec<Value> {
            let mut map = serde_json::Map::new();
            map.insert("content".to_string(), Value::Number(n));
            vec![Value::Object(map)]
        }

        // content NaN -> truthy float -> TypeError 'float' (Python 3.14 wording).
        let msgs = content_of(nan);
        let err = cb(&msgs).unwrap_err();
        assert_eq!(
            (err.class, err.message.as_str()),
            ("TypeError", "argument of type 'float' is not a container or iterable"),
        );

        // message NaN / -Infinity -> `.get` on float -> AttributeError.
        let msgs = vec![Value::Number(inf.clone())];
        let err = cb(&msgs).unwrap_err();
        assert_eq!((err.class, err.message.as_str()), ("AttributeError", "'float' object has no attribute 'get'"));

        // bigint message -> AttributeError 'int'.
        let msgs = vec![Value::Number(big)];
        let err = cb(&msgs).unwrap_err();
        assert_eq!((err.class, err.message.as_str()), ("AttributeError", "'int' object has no attribute 'get'"));

        let zero_float = py_json::number_from_raw("0.0".to_string());
        let msgs = content_of(zero_float);
        assert_eq!(cb(&msgs).unwrap(), (false, None));

        // Last-element-only ordering: earlier elements never inspected.
        let msgs = vec![json!({"content": "all done"}), json!({"content": 123})];
        let err = cb(&msgs).unwrap_err();
        assert_eq!(
            (err.class, err.message.as_str()),
            ("TypeError", "argument of type 'int' is not a container or iterable"),
        );

        // Nested list content: membership compares items, not sublists.
        let msgs = vec![json!({"content": [["##TERMINATE##"]]})];
        assert_eq!(cb(&msgs).unwrap(), (false, None));
    }

    #[test]
    fn planner_agent_never_terminates() {
        let (terminated, extra) =
            final_reply_callback_planner_agent("step text", MessageType::Step, "s1", "helper", false, false, "", false, false, "").unwrap();
        assert!(!terminated);
        assert!(extra.is_none());
    }
}
