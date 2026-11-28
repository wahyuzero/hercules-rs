
#![forbid(unsafe_code)]

use oxidized_hercules::intelligence::pycompat::{py_splitlines, py_trim};
use oxidized_hercules::utils::gherkin_generator::{
    clean_gherkin_output, generate_gherkin_from_description,
};
use oxidized_hercules::utils::test_builder::{GherkinLlm, TestBuilderError};

struct CannedLlm {
    canned: String,
    prompt_echo: bool,
}

impl GherkinLlm for CannedLlm {
    fn ainvoke(&self, prompt: &str) -> Result<String, TestBuilderError> {
        if self.prompt_echo {
            Ok(prompt.to_string())
        } else {
            Ok(self.canned.clone())
        }
    }
}

/// One fence shape must survive verbatim after the cleaning round trip.
fn assert_clean(raw: &str, expected: &str) {
    assert_eq!(clean_gherkin_output(raw), expected, "raw = {raw:?}");
}

#[test]
fn junit_case_fence_tag_and_plain_fence() {
    assert_clean("```gherkin\nFeature: X\n  Scenario: S\n```", "Feature: X\n  Scenario: S");
    assert_clean("Here is your feature:\n```\nFeature: X\n```", "Feature: X");
}

#[test]
fn junit_case_passthrough_and_empty() {
    assert_clean("Feature: X\n  Scenario: S\n", "Feature: X\n  Scenario: S");
    assert_clean("", "");
}

#[test]
fn junit_case_unclosed_and_uppercase_tag() {
    assert_clean("```gherkin\nFeature: X", "Feature: X");
    assert_clean("```GHERKIN\nFeature: X\n```", "Feature: X");
}

#[test]
fn junit_case_unicode_crlf_byte_identical() {
    let raw = "Feature: Ünïcode ✓\r\n  Scenario: 日本語";
    assert_clean(raw, raw);
}

#[test]
fn junit_case_after_closing_fence_dropped() {
    assert_clean("```gherkin\nFeature: A\n```trailing garbage```", "Feature: A");
}

#[test]
fn junit_case_empty_fence() {
    assert_clean("```\n```", "");
}

#[test]
fn junit_case_index_cut_uses_unstripped_line() {
    assert_clean(
        "before\n  Feature: dup\nafter\n  Feature: dup\nafter2",
        "Feature: dup\nafter\n  Feature: dup\nafter2",
    );
}

#[test]
fn junit_case_ws_fence_inline_fence_indent_cut() {
    assert_clean("```gherkin   \nFeature: W\n```", "Feature: W");
    assert_clean(" preamble\n    Feature: Indented\n  body", "Feature: Indented\n  body");
    assert_clean("text ```gherkin\nFeature: M\n``` tail", "Feature: M");
}

#[test]
fn pycompat_splitlines_trim_support_the_cut() {
    let lines = py_splitlines("a\r\nb\rc\x0dd");
    assert_eq!(lines, vec!["a", "b", "c", "d"]);
    assert_eq!(py_trim("  Feature: X  "), "Feature: X");
}

#[test]
fn gendesc_pipeline_canned_feature_is_cleaned() {
    let feature = generate_gherkin_from_description(
        "Test login flow",
        &CannedLlm {
            canned: "Here is your feature:\n```gherkin\nFeature: Checkout\n```".to_string(),
            prompt_echo: false,
        },
    )
    .unwrap();
    assert_eq!(feature, "Feature: Checkout");
}

#[test]
fn gendesc_pipeline_prompt_echo_checks_the_prompt() {
    let out = generate_gherkin_from_description(
        "Test login flow",
        &CannedLlm {
            canned: String::new(),
            prompt_echo: true,
        },
    )
    .unwrap();
    assert!(out.starts_with("Convert the following into a clean Gherkin feature file."));
    assert!(out.contains("\n    Test login flow\n    OUTPUT:"));
    assert!(out.ends_with("ONLY a valid .feature file"));
    assert!(!out.contains("'Test login flow'"));
}

#[test]
fn gendesc_pipeline_llm_failure_propagates() {
    struct RaisingLlm;
    impl GherkinLlm for RaisingLlm {
        fn ainvoke(&self, _prompt: &str) -> Result<String, TestBuilderError> {
            Err(TestBuilderError::Llm("@raise".to_string()))
        }
    }
    let err = generate_gherkin_from_description("d", &RaisingLlm).unwrap_err();
    assert!(matches!(err, TestBuilderError::Llm(ref m) if m == "@raise"));
}
