#![forbid(unsafe_code)]

use crate::intelligence::HerculesError;
use serde_json::Value;
use serde_json::Value::{Array, Bool, Null, Number, Object, String as JStr};

/// `is_agent_stuck_in_loop(messages)`.
pub fn is_agent_stuck_in_loop(messages: &[Value]) -> Result<bool, HerculesError> {
    let number_of_turns_to_check_for_loops: usize = 6;
    if messages.len() > number_of_turns_to_check_for_loops {
        let last_six_items = &messages[messages.len() - number_of_turns_to_check_for_loops..];
        crate::log_debug!(
            "More than {} messages in the conversation. Checking for loops..",
            number_of_turns_to_check_for_loops
        );
        let mut tool_calls: Vec<&Value> = Vec::new();
        for item in last_six_items {
            if is_role(item, "assistant")? {
                tool_calls.push(item);
            }
        }

        // Check if function attributes are the same for tool items
        if !tool_calls.is_empty() {
            // item.get("tool_calls", [{}])[0].get("function")
            let tool_functions: Vec<Value> = tool_calls
                .iter()
                .map(|item| tool_call_function(item))
                .collect::<Result<Vec<_>, HerculesError>>()?;
            crate::log_debug!(
                "Last {} tool calls: {}",
                number_of_turns_to_check_for_loops / 2,
                tool_functions
                    .iter()
                    .map(|f| crate::utils::model_utils::python_display(f))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            let first = &tool_functions[0];
            if tool_functions.iter().all(|func| py_eq(func, first)) {
                crate::log_debug!(
                    "Last {} tool calls are identical. Checking Tool responses..",
                    number_of_turns_to_check_for_loops / 2
                );
                // Check if content attributes are the same for assistant items
                let mut tool_responses: Vec<&Value> = Vec::new();
                for item in last_six_items {
                    if is_role(item, "tool")? {
                        tool_responses.push(item);
                    }
                }

                if !tool_responses.is_empty() {
                    // assistant_contents = [item.get("content") for item in tool_responses]
                    let assistant_contents: Vec<Value> = tool_responses
                        .iter()
                        .map(|item| {
                            py_get(item, "content")
                                .map(|v| v.cloned().unwrap_or(Value::Null))
                        })
                        .collect::<Result<Vec<_>, HerculesError>>()?;
                    let first_content = &assistant_contents[0];
                    if assistant_contents.iter().all(|c| py_eq(c, first_content)) {
                        crate::log_debug!(
                            "Last {} tool responses are identical. Terminating",
                            number_of_turns_to_check_for_loops / 2
                        );
                        crate::log_info!(
                            "Terminating nav executor since a loop was detected..."
                        );
                        return Ok(true);
                    }
                }
            }
        }
    }

    Ok(false)
}

fn py_get<'a>(item: &'a Value, key: &str) -> Result<Option<&'a Value>, HerculesError> {
    match item.as_object() {
        Some(obj) => Ok(obj.get(key)),
        None => Err(HerculesError::attribute_error(format!(
            "'{}' object has no attribute 'get'",
            py_value_type_name(item)
        ))),
    }
}

/// `item.get("role") == role` with Python `==` semantics.
fn is_role(item: &Value, role: &str) -> Result<bool, HerculesError> {
    let role_val = py_get(item, "role")?;
    Ok(role_val.map(|v| py_eq(v, &Value::String(role.to_string()))).unwrap_or(false))
}

/// `item.get("tool_calls", [{}])[0].get("function")` with the upstream error
/// surface per shape. The `[{}]` default applies ONLY when the key is absent
/// (Python `dict.get` default semantics — a present-but-falsy value is used
/// verbatim and typically raises).
fn tool_call_function(item: &Value) -> Result<Value, HerculesError> {
    let obj = item
        .as_object()
        .expect("assistant item validated as dict by the role filter");
    let calls = match obj.get("tool_calls") {
        Some(v) => v,
        None => return Ok(Value::Null), // default [{}][0].get("function") -> None
    };
    match calls {
        Array(items) => {
            let first = match items.first() {
                Some(v) => v,
                None => {
                    return Err(HerculesError::new("IndexError", "list index out of range"));
                }
            };
            match first.as_object() {
                Some(m) => Ok(m.get("function").cloned().unwrap_or(Value::Null)),
                None => Err(HerculesError::attribute_error(format!(
                    "'{}' object has no attribute 'get'",
                    py_value_type_name(first)
                ))),
            }
        }
        Object(_) => Err(HerculesError::new("KeyError", "0")),
        Null => Err(HerculesError::new(
            "TypeError",
            "'NoneType' object is not subscriptable",
        )),
        JStr(s) => {
            // `s[0]` succeeds for a non-empty string (the first CHAR is then
            // `.get`-ed, which always raises for str); `""[0]` is an
            // IndexError of its own.
            if s.is_empty() {
                Err(HerculesError::new("IndexError", "string index out of range"))
            } else {
                Err(HerculesError::attribute_error(
                    "'str' object has no attribute 'get'",
                ))
            }
        }
        Bool(_) => Err(HerculesError::new(
            "TypeError",
            "'bool' object is not subscriptable",
        )),
        Number(n) => Err(HerculesError::new(
            "TypeError",
            format!(
                "'{}' object is not subscriptable",
                crate::utils::py_json::number_type_name(n)
            ),
        )),
    }
}

/// Python `type()` name of a JSON value (`int`/`float` decided by the stored
/// token, so the `NaN`/`Infinity` markers classify as `float`).
fn py_value_type_name(v: &Value) -> &'static str {
    match v {
        Number(n) => crate::utils::py_json::number_type_name(n),
        _ => crate::intelligence::pycompat::py_type_name(v),
    }
}

/// Python `==` between two JSON-decoded values: deep equality where numbers
/// bridge across int/float/bool by numeric value (`1 == 1.0 == True`, `0 ==
/// 0.0 == False`, `-0.0 == 0.0`), strings never equal numbers, dicts compare
/// order-insensitively by key/value, lists pairwise, `nan != nan`.
pub(crate) fn py_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Null, Null) => true,
        (Bool(x), Bool(y)) => x == y,
        (Bool(x), Number(n)) | (Number(n), Bool(x)) => num_eq_bool(n, *x),
        (Number(x), Number(y)) => num_eq(x, y),
        (JStr(x), JStr(y)) => x == y,
        (Array(x), Array(y)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(u, v)| py_eq(u, v))
        }
        (Object(x), Object(y)) => {
            x.len() == y.len()
                && x.iter().all(|(k, v)| y.get(k).map(|w| py_eq(v, w)).unwrap_or(false))
        }
        _ => false,
    }
}

/// Python `bool == number` (bool is an int subclass: `True == 1 == 1.0`).
fn num_eq_bool(n: &serde_json::Number, b: bool) -> bool {
    let as_int = if b { "1" } else { "0" };
    match crate::utils::py_json::number_kind(n) {
        crate::utils::py_json::NumKind::Int => int_eq_digits(crate::utils::py_json::int_digits(n), Some(as_int)),
        _ => match crate::utils::py_json::number_f64_py(n) {
            // NaN never equals anything; -0.0 == 0.0.
            Some(f) => f == if b { 1.0 } else { 0.0 },
            None => false,
        },
    }
}

/// Python `number == number` across the stored token kinds.
fn num_eq(x: &serde_json::Number, y: &serde_json::Number) -> bool {
    use crate::utils::py_json::{number_f64_py, number_kind, NumKind};
    match (number_kind(x), number_kind(y)) {
        (NumKind::Int, NumKind::Int) => {
            int_eq_digits(crate::utils::py_json::int_digits(x), crate::utils::py_json::int_digits(y))
        }
        (NumKind::Int, _) => int_eq_f64(x, y),
        (_, NumKind::Int) => int_eq_f64(y, x),
        _ => match (number_f64_py(x), number_f64_py(y)) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        },
    }
}

/// Exact Python `int == float` for a stored int token and a stored float
/// token: false unless the float is finite, integral-valued, and equal to the
/// integer exactly (bigint comparison, so `10**20 == 1e20` is true while
/// `10**30 == 1e30` is false, like CPython).
fn int_eq_f64(int_n: &serde_json::Number, float_n: &serde_json::Number) -> bool {
    use crate::utils::py_json::big::Big;
    use crate::utils::py_json::{int_digits, number_f64_py};
    let f = match number_f64_py(float_n) {
        Some(f) if f.is_finite() => f,
        _ => return false, // NaN never equals; ±inf never equals an int
    };
    if f.fract() != 0.0 {
        return false; // a non-integral float never equals an integer
    }
    let f_exact = match Big::from_f64_trunc(f) {
        Some(b) => b,
        None => return false,
    };
    let i = match Big::parse_signed_digits(int_digits(int_n).unwrap_or("0")) {
        Some(b) => b,
        None => return false,
    };
    f_exact.to_decimal_string() == i.to_decimal_string()
}

/// Exact equality of two stored int tokens (bigint-normalized, so `-0 == 0`,
/// `+7 == 7`, `007 == 7`).
fn int_eq_digits(a: Option<&str>, b: Option<&str>) -> bool {
    use crate::utils::py_json::big::Big;
    let a = Big::parse_signed_digits(a.unwrap_or("0"));
    let b = Big::parse_signed_digits(b.unwrap_or("0"));
    match (a, b) {
        (Some(a), Some(b)) => a.to_decimal_string() == b.to_decimal_string(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn msg(role: &str, extra: Value) -> Value {
        let mut m = serde_json::Map::new();
        m.insert("role".to_string(), json!(role));
        if let Value::Object(extra) = extra {
            for (k, v) in extra {
                m.insert(k, v);
            }
        }
        Value::Object(m)
    }

    fn assistant_call(fn_name: &str) -> Value {
        msg(
            "assistant",
            json!({"tool_calls": [{"function": {"name": fn_name}}]}),
        )
    }

    fn run(messages: &[Value]) -> bool {
        is_agent_stuck_in_loop(messages).unwrap()
    }

    #[test]
    fn detects_identical_calls_and_responses() {
        let messages = vec![
            msg("user", json!({})),
            msg("assistant", json!({})),
            assistant_call("click"),
            msg("tool", json!({"content": "clicked"})),
            assistant_call("click"),
            msg("tool", json!({"content": "clicked"})),
            assistant_call("click"),
            msg("tool", json!({"content": "clicked"})),
        ];
        assert!(run(&messages));
    }

    #[test]
    fn different_tool_responses_break_the_loop() {
        let messages = vec![
            assistant_call("click"),
            msg("tool", json!({"content": "clicked A"})),
            assistant_call("click"),
            msg("tool", json!({"content": "clicked B"})),
            assistant_call("click"),
            msg("tool", json!({"content": "clicked A"})),
        ];
        assert!(!run(&messages));
    }

    #[test]
    fn different_tool_calls_break_the_loop() {
        let messages = vec![
            assistant_call("click"),
            msg("tool", json!({"content": "same"})),
            assistant_call("type"),
            msg("tool", json!({"content": "same"})),
            assistant_call("click"),
            msg("tool", json!({"content": "same"})),
        ];
        assert!(!run(&messages));
    }

    #[test]
    fn short_conversations_are_never_loops() {
        let messages = vec![
            assistant_call("click"),
            msg("tool", json!({"content": "same"})),
        ];
        assert!(!run(&messages));
        assert!(!run(&[]));
    }

    #[test]
    fn only_last_six_messages_considered() {
        // Loop inside the last six, even with older distinct messages.
        let mut messages = vec![assistant_call("old1"), msg("tool", json!({"content": "x"}))];
        messages.extend(vec![
            assistant_call("click"),
            msg("tool", json!({"content": "clicked"})),
            assistant_call("click"),
            msg("tool", json!({"content": "clicked"})),
            assistant_call("click"),
            msg("tool", json!({"content": "clicked"})),
        ]);
        assert!(run(&messages));
    }


    #[test]
    fn py_eq_numeric_hash_bridging() {
        // 1 == 1.0 == True; 0 == 0.0 == False; -0.0 == 0.0; str never num.
        assert!(py_eq(&json!(1), &json!(1.0)));
        assert!(py_eq(&json!(1.0), &json!(true)));
        assert!(py_eq(&json!(true), &json!(1)));
        assert!(py_eq(&json!(0), &json!(0.0)));
        assert!(py_eq(&json!(false), &json!(0.0)));
        assert!(py_eq(&json!(-0.0), &json!(0)));
        assert!(!py_eq(&json!(1), &json!("1")));
        assert!(!py_eq(&json!(true), &json!("true")));
        assert!(!py_eq(&json!(null), &json!(false)));
        assert!(!py_eq(&json!(null), &json!(0)));
        let nan = Value::Number(crate::utils::py_json::number_from_raw("NaN".to_string()));
        assert!(!py_eq(&nan, &nan));
        assert!(!py_eq(&nan, &json!(1)));
        assert!(py_eq(&json!({"a": 1}), &json!({"a": 1.0})));
        assert!(py_eq(&json!({"a": true}), &json!({"a": 1.0})));
        assert!(py_eq(&json!([1, {"b": false}]), &json!([1.0, {"b": 0}])));
        assert!(py_eq(&json!({"a": 1, "b": 2}), &json!({"b": 2, "a": 1})));
        assert!(!py_eq(&json!([1, 2]), &json!([2, 1])));
        assert!(!py_eq(&json!([1, 2]), &json!([1, 2, 3])));
        // 10**20 == 1e20 exactly, 10**30 != 1e30 (bigint semantics)
        let big20 = Value::Number(crate::utils::py_json::number_from_raw(
            "100000000000000000000".to_string(),
        ));
        assert!(py_eq(&big20, &json!(1e20)));
        let big30 = Value::Number(crate::utils::py_json::number_from_raw(
            "1000000000000000000000000000000".to_string(),
        ));
        assert!(!py_eq(&big30, &json!(1e30)));
    }

    #[test]
    fn content_numeric_bridging_detects_loop() {
        let messages = vec![
            assistant_call("click"),
            msg("tool", json!({"content": 1})),
            assistant_call("click"),
            msg("tool", json!({"content": 1.0})),
            assistant_call("click"),
            msg("tool", json!({"content": 1})),
            msg("user", json!({})),
        ];
        assert!(run(&messages));
        let messages = vec![
            assistant_call("click"),
            msg("tool", json!({"content": true})),
            assistant_call("click"),
            msg("tool", json!({"content": 1})),
            assistant_call("click"),
            msg("tool", json!({"content": true})),
            msg("user", json!({})),
        ];
        assert!(run(&messages));
        let messages = vec![
            assistant_call("click"),
            msg("tool", json!({"content": 0})),
            assistant_call("click"),
            msg("tool", json!({"content": 0.0})),
            assistant_call("click"),
            msg("tool", json!({"content": 0})),
            msg("user", json!({})),
        ];
        assert!(run(&messages));
        let messages = vec![
            assistant_call("click"),
            msg("tool", json!({"content": 1})),
            assistant_call("click"),
            msg("tool", json!({"content": "1"})),
            assistant_call("click"),
            msg("tool", json!({"content": 1})),
            msg("user", json!({})),
        ];
        assert!(!run(&messages));
        let nan_content = || {
            let mut m = serde_json::Map::new();
            m.insert("role".to_string(), json!("tool"));
            m.insert(
                "content".to_string(),
                Value::Number(crate::utils::py_json::number_from_raw("NaN".to_string())),
            );
            Value::Object(m)
        };
        let messages = vec![
            assistant_call("click"),
            nan_content(),
            assistant_call("click"),
            nan_content(),
            assistant_call("click"),
            nan_content(),
            msg("user", json!({})),
        ];
        assert!(!run(&messages));
    }

    #[test]
    fn function_value_numeric_bridging() {
        let messages = vec![
            msg("assistant", json!({"tool_calls": [{"function": 1}]})),
            msg("tool", json!({"content": "x"})),
            msg("assistant", json!({"tool_calls": [{"function": 1.0}]})),
            msg("tool", json!({"content": "x"})),
            msg("assistant", json!({"tool_calls": [{"function": true}]})),
            msg("tool", json!({"content": "x"})),
            msg("user", json!({})),
        ];
        assert!(run(&messages));
        let messages = vec![
            msg("assistant", json!({"tool_calls": [{"function": 1}]})),
            msg("tool", json!({"content": "x"})),
            msg("assistant", json!({"tool_calls": [{"function": 2}]})),
            msg("tool", json!({"content": "x"})),
            msg("assistant", json!({"tool_calls": [{"function": 1}]})),
            msg("tool", json!({"content": "x"})),
            msg("user", json!({})),
        ];
        assert!(!run(&messages));
        let messages = vec![
            msg("assistant", json!({"tool_calls": [{"f": 1}]})),
            msg("tool", json!({"content": "x"})),
            msg("assistant", json!({"tool_calls": [{"f": 1}]})),
            msg("tool", json!({"content": "x"})),
            msg("assistant", json!({"tool_calls": [{"f": 1}]})),
            msg("tool", json!({"content": "x"})),
            msg("user", json!({})),
        ];
        assert!(run(&messages));
        let messages = vec![
            msg("assistant", json!({})),
            msg("tool", json!({"content": "x"})),
            msg("assistant", json!({})),
            msg("tool", json!({"content": "x"})),
            msg("assistant", json!({})),
            msg("tool", json!({"content": "x"})),
            msg("user", json!({})),
        ];
        assert!(run(&messages));
    }

    #[test]
    fn non_dict_message_raises_attribute_error() {
        for (junk, type_name) in [
            (json!("str"), "str"),
            (json!(5), "int"),
            (json!(null), "NoneType"),
            (json!([1]), "list"),
            (json!(1.5), "float"),
            (json!(true), "bool"),
        ] {
            let messages = vec![
                assistant_call("click"),
                msg("tool", json!({"content": "x"})),
                assistant_call("click"),
                msg("tool", json!({"content": "x"})),
                assistant_call("click"),
                msg("tool", json!({"content": "x"})),
                junk,
            ];
            let err = is_agent_stuck_in_loop(&messages).unwrap_err();
            assert_eq!(err.class(), "AttributeError", "{type_name}");
            assert_eq!(
                err.message(),
                format!("'{}' object has no attribute 'get'", type_name),
                "{type_name}"
            );
        }
        let messages = vec![
            json!("junk"),
            assistant_call("click"),
            msg("tool", json!({"content": "x"})),
            assistant_call("click"),
            msg("tool", json!({"content": "x"})),
            assistant_call("click"),
            msg("tool", json!({"content": "x"})),
        ];
        assert!(run(&messages));
    }

    #[test]
    fn tool_calls_shapes_raise_like_python() {
        let messages = tc_all(json!([]));
        let err = is_agent_stuck_in_loop(&messages).unwrap_err();
        assert_eq!(err.class(), "IndexError");
        assert_eq!(err.message(), "list index out of range");
        let messages = tc_all(json!("abc"));
        let err = is_agent_stuck_in_loop(&messages).unwrap_err();
        assert_eq!(err.class(), "AttributeError");
        assert_eq!(err.message(), "'str' object has no attribute 'get'");
        let messages = tc_all(json!(""));
        let err = is_agent_stuck_in_loop(&messages).unwrap_err();
        assert_eq!(err.class(), "IndexError");
        assert_eq!(err.message(), "string index out of range");
        let messages = tc_all(json!({}));
        let err = is_agent_stuck_in_loop(&messages).unwrap_err();
        assert_eq!(err.class(), "KeyError");
        assert_eq!(err.message(), "0");
        let messages = tc_all(json!(null));
        let err = is_agent_stuck_in_loop(&messages).unwrap_err();
        assert_eq!(err.class(), "TypeError");
        assert_eq!(err.message(), "'NoneType' object is not subscriptable");
        for (tc, type_name) in [
            (json!(5), "int"),
            (json!(false), "bool"),
            (json!(2.5), "float"),
        ] {
            let messages = tc_all(tc);
            let err = is_agent_stuck_in_loop(&messages).unwrap_err();
            assert_eq!(err.class(), "TypeError", "{type_name}");
            assert_eq!(
                err.message(),
                format!("'{}' object is not subscriptable", type_name),
                "{type_name}"
            );
        }
        for (elem, type_name) in [
            (json!(5), "int"),
            (json!(null), "NoneType"),
            (json!(""), "str"),
        ] {
            let messages = tc_all(json!([elem]));
            let err = is_agent_stuck_in_loop(&messages).unwrap_err();
            assert_eq!(err.class(), "AttributeError", "{type_name}");
            assert_eq!(
                err.message(),
                format!("'{}' object has no attribute 'get'", type_name),
                "{type_name}"
            );
        }
        let messages = vec![
            msg("assistant", json!({"tool_calls": [{}]})),
            msg("tool", json!({"content": "x"})),
            msg("assistant", json!({"tool_calls": [{}]})),
            msg("tool", json!({"content": "x"})),
            msg("assistant", json!({"tool_calls": [{}]})),
            msg("tool", json!({"content": "x"})),
            msg("user", json!({})),
        ];
        assert!(run(&messages));
    }

    fn tc_all(tool_calls: Value) -> Vec<Value> {
        vec![
            msg("assistant", json!({"tool_calls": tool_calls})),
            msg("tool", json!({"content": "x"})),
            msg("assistant", json!({"tool_calls": tool_calls})),
            msg("tool", json!({"content": "x"})),
            msg("assistant", json!({"tool_calls": tool_calls})),
            msg("tool", json!({"content": "x"})),
            msg("user", json!({})),
        ]
    }

    #[test]
    fn error_order_and_window_rules() {
        let messages = vec![
            assistant_call("click"),
            msg("tool", json!({"content": "x"})),
            msg("assistant", json!({"tool_calls": null})),
            msg("tool", json!({"content": "x"})),
            assistant_call("click"),
            msg("tool", json!({"content": "x"})),
            msg("user", json!({})),
        ];
        let err = is_agent_stuck_in_loop(&messages).unwrap_err();
        assert_eq!(err.class(), "TypeError");
        let messages = vec![
            json!("str"),
            msg("tool", json!({"content": "x"})),
            msg("assistant", json!({"tool_calls": null})),
            msg("tool", json!({"content": "x"})),
            assistant_call("click"),
            msg("tool", json!({"content": "x"})),
            msg("user", json!({})),
        ];
        let err = is_agent_stuck_in_loop(&messages).unwrap_err();
        assert_eq!(err.class(), "TypeError");
        let messages = vec![
            assistant_call("click"),
            msg("tool", json!({"content": "x"})),
            msg("assistant", json!({"role": 5})),
            msg("tool", json!({"content": "x"})),
            assistant_call("click"),
            msg("tool", json!({"content": "x"})),
            msg("user", json!({})),
        ];
        assert!(run(&messages));
        let messages = vec![
            assistant_call("click"),
            msg("tool", json!({})),
            assistant_call("click"),
            msg("tool", json!({})),
            assistant_call("click"),
            msg("tool", json!({})),
            msg("user", json!({})),
        ];
        assert!(run(&messages));
        let messages = vec![
            assistant_call("click"),
            msg("tool", json!({"content": null})),
            assistant_call("click"),
            msg("tool", json!({"content": {}})),
            assistant_call("click"),
            msg("tool", json!({"content": null})),
            msg("user", json!({})),
        ];
        assert!(!run(&messages));
    }

    #[test]
    fn runner_guard_messages_must_be_a_list() {
        let msgs = json!({"role": "assistant"});
        assert!(!msgs.is_array());
    }
}
