
use oxidized_hercules::cli_scripts::helpers;

#[test]
fn jsonfmt_python_shapes() {
    let v: serde_json::Value = serde_json::json!({"b": 1, "a": 2});
    assert_eq!(helpers::dump_indent(&v, true, true), "{\n  \"a\": 2,\n  \"b\": 1\n}");
    assert_eq!(
        helpers::dump_default(&serde_json::json!({"k": "ü", "n": [1, 2]})),
        "{\"k\": \"\\u00fc\", \"n\": [1, 2]}"
    );
}

#[test]
fn cdp_url_construction_matches_urllib_quote() {
    let caps = serde_json::json!({"os": "osx", "client.playwrightVersion": "1.50.0"});
    let raw = helpers::dump_default(&caps);
    assert_eq!(raw, "{\"os\": \"osx\", \"client.playwrightVersion\": \"1.50.0\"}");
    let quoted = helpers::cdp_quote(&raw);
    assert!(quoted.starts_with("%7B%22os%22%3A%20%22osx%22"));
    assert!(quoted.ends_with("%7D"));
    assert!(helpers::cdp_quote("a/b~c_d.e-f") == "a/b~c_d.e-f");
}

#[test]
fn lint_findings_match_upstream_order() {
    let text = "Feature: Bad\n\n  Scenario: Dup title\n    * do stuff\n  Scenario: Dup title\n    * more stuff\n\n  Scenario Outline:\n    When x\n\n  @blocked:data\n  Scenario: Tagged\n    Given y\n";
    assert_eq!(
        helpers::lint_render("feats/bad.feature", text).join("\n"),
        "\
feats/bad.feature:3: warning: no Given/When/Then step found (heuristic warning only)
feats/bad.feature:5: warning: no Given/When/Then step found (heuristic warning only)
feats/bad.feature:8: error: scenario has no title
feats/bad.feature:11: error: '@blocked:<category>' tag without a '# blocked: <reason>' line below it
feats/bad.feature: error: duplicate scenario title (2 occurrences): 'Dup title'"
    );
}

#[test]
fn tos_yaml_dump_matches_pyyaml() {
    let v: serde_json::Value = serde_json::json!({"swagger": "2.0", "paths": {"/api/o": {"get": {}}}});
    assert_eq!(helpers::yaml_dump(&v), "swagger: '2.0'\npaths:\n  /api/o:\n    get: {}\n");
    let seq: serde_json::Value = serde_json::json!({"z": [1, 2], "e": [], "m": {}});
    assert_eq!(helpers::yaml_dump(&seq), "z:\n- 1\n- 2\ne: []\nm: {}\n");
}

#[test]
fn tos_trim_drops_unreferenced_keeps_transitive() {
    let spec: serde_json::Value = serde_json::json!({
        "swagger": "2.0",
        "paths": {"/a": {"get": {"responses": {"200": {"schema": {"$ref": "#/definitions/Pet"}}}}}, "/b": {}},
        "definitions": {"Pet": {"p": {"$ref": "#/definitions/Owner"}}, "Owner": {"type": "object"}, "Unused": {}}
    });
    let (trimmed, count) = helpers::tos_trim(&spec, &["/a".to_string()], &[]).expect("trim succeeds");
    assert_eq!(count, 2);
    let defs = trimmed.get("definitions").expect("definitions").as_object().unwrap();
    assert!(defs.contains_key("Pet") && defs.contains_key("Owner") && !defs.contains_key("Unused"));
    assert_eq!(trimmed.get("paths").unwrap().as_object().unwrap().len(), 1);
    assert!(helpers::tos_trim(&spec, &[], &[]).is_err());
    assert!(helpers::tos_trim(&spec, &["/nope".to_string()], &[]).is_err());
}

#[test]
fn llm_split_and_clean() {
    let (feats, data) = helpers::llm_split(
        "Feature: Login Feature\n```gherkin\n    Scenario: Login happy\n        Given site\n```\nFeature: Logout Feature\n    Scenario: Logout\n```\n@@@@\n```plaintext\nPARAM_USER: myUser\n```\n",
    );
    assert_eq!(feats.len(), 2);
    assert_eq!(data, "PARAM_USER: myUser");
    assert_eq!(feats[0], "Feature: Login Feature\n\n    Scenario: Login happy\n        Given site\n");
}
