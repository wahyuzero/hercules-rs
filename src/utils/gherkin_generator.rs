#![forbid(unsafe_code)]

use crate::intelligence::pycompat::{py_splitlines, py_trim};
use crate::utils::test_builder::{collect_requirements, generate_gherkin, GherkinLlm, TestBuilderError};

pub fn clean_gherkin_output(raw: &str) -> String {
    let mut text = py_trim(raw).to_string();
    if text.contains("```") {
        let fence_re = regex::Regex::new(r"(?is)```(?:gherkin|feature)?[\s\x1c-\x1f]*\n?(.*?)```");
        if let Ok(re) = fence_re {
            if let Some(caps) = re.captures(&text) {
                if let Some(group) = caps.get(1) {
                    text = py_trim(group.as_str()).to_string();
                }
            }
        }
    }
    for line in py_splitlines(&text) {
        if py_trim(&line).starts_with("Feature:") {
            if let Some(idx) = text.find(line.as_str()) {
                return py_trim(&text[idx..]).to_string();
            }
        }
    }
    text
}

/// Upstream `print_feature_block(feature)` — bordered stdout banner.
pub fn print_feature_block(feature: &str) {
    println!("\n{}", "=".repeat(50));
    println!("{}", feature);
    println!("{}", "=".repeat(50));
}

/// Upstream `generate_gherkin_from_description(description)` with the LLM
/// injected: `collect_requirements` → `generate_gherkin` (the prompt is the
/// deterministic `build_gherkin_prompt`) → `clean_gherkin_output(str(raw))`.
pub fn generate_gherkin_from_description(
    description: &str,
    llm: &dyn GherkinLlm,
) -> Result<String, TestBuilderError> {
    let requirements = collect_requirements(Some(description))?;
    let raw = generate_gherkin(&requirements, llm)?;
    Ok(clean_gherkin_output(&raw))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FixedLlm(&'static str);

    impl GherkinLlm for FixedLlm {
        fn ainvoke(&self, _prompt: &str) -> Result<String, TestBuilderError> {
            Ok(self.0.to_string())
        }
    }

    struct RaisingLlm(&'static str);

    impl GherkinLlm for RaisingLlm {
        fn ainvoke(&self, _prompt: &str) -> Result<String, TestBuilderError> {
            Err(TestBuilderError::Llm(self.0.to_string()))
        }
    }

    #[test]
    fn fence_with_tag_is_stripped() {
        let out = clean_gherkin_output("```gherkin\nFeature: X\n  Scenario: S\n```");
        assert_eq!(out, "Feature: X\n  Scenario: S");
    }

    #[test]
    fn plain_fence_and_preamble_is_cut() {
        let out = clean_gherkin_output("Here is your feature:\n```\nFeature: X\n```");
        assert_eq!(out, "Feature: X");
    }

    #[test]
    fn bare_feature_passes_through() {
        assert_eq!(clean_gherkin_output("Feature: X\n  Scenario: S\n"), "Feature: X\n  Scenario: S");
        assert_eq!(clean_gherkin_output(""), "");
    }

    #[test]
    fn unclosed_fence_keeps_preamble_path() {
        assert_eq!(clean_gherkin_output("```gherkin\nFeature: X"), "Feature: X");
    }

    #[test]
    fn fence_tag_is_case_insensitive() {
        assert_eq!(clean_gherkin_output("```GHERKIN\nFeature: X\n```"), "Feature: X");
    }

    #[test]
    fn unicode_and_crlf_pass_byte_identically() {
        let raw = "Feature: Ünïcode ✓\r\n  Scenario: 日本語";
        assert_eq!(clean_gherkin_output(raw), raw);
    }

    #[test]
    fn text_after_closing_fence_is_dropped() {
        let out = clean_gherkin_output("```gherkin\nFeature: A\n```trailing garbage```");
        assert_eq!(out, "Feature: A");
    }

    #[test]
    fn empty_fence_yields_empty_string() {
        assert_eq!(clean_gherkin_output("```\n```"), "");
    }

    #[test]
    fn index_cut_uses_unstripped_line() {
        let raw = "before\n  Feature: dup\nafter\n  Feature: dup\nafter2";
        assert_eq!(clean_gherkin_output(raw), "Feature: dup\nafter\n  Feature: dup\nafter2");
    }

    #[test]
    fn fence_tag_line_may_carry_trailing_ws() {
        assert_eq!(clean_gherkin_output("```gherkin   \nFeature: W\n```"), "Feature: W");
    }

    #[test]
    fn indented_feature_line_cuts_at_the_line() {
        let raw = " preamble\n    Feature: Indented\n  body";
        assert_eq!(clean_gherkin_output(raw), "Feature: Indented\n  body");
    }

    #[test]
    fn inline_fence_matches_anywhere() {
        let out = clean_gherkin_output("text ```gherkin\nFeature: M\n``` tail");
        assert_eq!(out, "Feature: M");
    }

    #[test]
    fn gendesc_pipeline_cleans_llm_text() {
        let feature = generate_gherkin_from_description(
            "Test login flow",
            &FixedLlm("```gherkin\nFeature: Login\n```"),
        )
        .unwrap();
        assert_eq!(feature, "Feature: Login");
    }

    #[test]
    fn gendesc_plain_string_content_round_trips() {
        // Upstream normalize: `result.content if hasattr(result, "content")
        // else str(result)` — a bare str response lands as itself.
        let out = generate_gherkin_from_description("d", &FixedLlm("Feature: Bare")).unwrap();
        assert_eq!(out, "Feature: Bare");
    }

    #[test]
    fn gendesc_prompt_echo_survives_clean() {
        let out = generate_gherkin_from_description("Test login flow", &FixedLlm("\n    Convert the following into a clean Gherkin feature file.\n    INPUT:\n    Test login flow\n    ")).unwrap();
        assert_eq!(out, "Convert the following into a clean Gherkin feature file.\n    INPUT:\n    Test login flow");
    }

    #[test]
    fn gendesc_llm_failure_propagates_message() {
        let err = generate_gherkin_from_description("d", &RaisingLlm("@raise")).unwrap_err();
        assert!(matches!(err, TestBuilderError::Llm(msg) if msg == "@raise"));
    }
}
