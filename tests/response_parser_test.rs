
use oxidized_hercules::utils::response_parser::parse_response;
use serde_json::{json, Value};

fn parse(msg: &str) -> Value {
    parse_response(msg)
}

#[test]
fn empty_and_blank_messages_return_empty_dict() {
    assert_eq!(parse(""), json!({}));
    assert_eq!(parse("   "), json!({}));
}

#[test]
fn plain_json_object_parses() {
    assert_eq!(parse("{\"plan\": \"a\", \"next_step\": \"b\"}"), json!({"plan":"a","next_step":"b"}));
}

#[test]
fn json_code_fence_with_prose_parses() {
    let message = "Sure, here is the plan:\n```json\n{\"plan\": \"do x\", \"next_step\": \"click\", \"terminate\": \"no\"}\n```";
    let parsed = parse(message);
    assert_eq!(parsed["plan"], json!("do x"));
    assert_eq!(parsed["next_step"], json!("click"));
    assert_eq!(parsed["terminate"], json!("no"));
}

#[test]
fn last_complete_object_wins() {
    let parsed = parse("{\"plan\": \"first\", \"next_step\": \"a\"} {\"plan\": \"second\", \"next_step\": \"b\"}");
    assert_eq!(parsed["plan"], json!("second"));
    assert_eq!(parsed["next_step"], json!("b"));
}

#[test]
fn braces_inside_string_values_do_not_break_candidate_scan() {
    // The scan is string-aware: a "}" inside a string value no longer closes
    // the candidate early (the old depth-only scan produced broken candidates).
    let parsed = parse("{\"plan\": \"show } brace\", \"next_step\": \"y\", \"terminate\": \"no\"}");
    assert_eq!(parsed["plan"], json!("show } brace"));
    assert_eq!(parsed["next_step"], json!("y"));
}

#[test]
fn non_json_message_without_keys_returns_empty_dict() {
    assert_eq!(parse("just chat, no json and no planner keys here"), json!({}));
}

#[test]
fn malformed_prefix_then_valid_object_parses() {
    let parsed = parse("garbage { not json at all then {\"plan\": \"ok\", \"next_step\": \"go\"}");
    assert_eq!(parsed["plan"], json!("ok"));
}
