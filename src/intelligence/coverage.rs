#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/intelligence/coverage.py`.
//!
//! Requirement coverage computation and filtering for
//! [`TestPlan`](crate::intelligence::TestPlan) objects.
//!
//! 1:1 semantics:
//! - test case ids are matched case-insensitively via `str.casefold()`
//!   (`tc001` counts as `TC001`); reported ids are normalized to the canonical
//!   case id,
//! - dangling references in malformed plans do not over-report (only ids that
//!   resolve to actual test cases count),
//! - `coverage_percent` is `round(covered/total*100, 2)` (Python half-to-even
//!   rounding on the exact binary value) and the JSON int `0` when there are
//!   no requirements,
//! - `_coerce_test_ids` accepts a list/tuple or a single whitespace-separated
//!   string (`"TC001 TC002"`); anything else yields no ids.

use serde_json::{Map, Value};

use crate::intelligence::pycompat;
use crate::intelligence::test_plan::TestPlan;
use crate::intelligence::HerculesError;

/// Port of `_coerce_test_ids`: coerce a requirement's `test_ids` entry into a
/// list of id strings.
pub fn coerce_test_ids(raw: &Value) -> Vec<String> {
    match raw {
        Value::String(s) => pycompat::py_split_ws(s).into_iter().map(str::to_string).collect(),
        Value::Array(items) => items.iter().map(pycompat::py_str).collect(),
        _ => Vec::new(),
    }
}

/// Port of `coverage_matrix(plan)` operating on a validated plan.
pub fn coverage_matrix_plan(plan: &TestPlan) -> Value {
    // Later test cases win a casefold collision (Python dict comprehension).
    let mut canonical_id_by_casefold: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for case in &plan.test_cases {
        canonical_id_by_casefold.insert(pycompat::py_casefold(&case.id), case.id.clone());
    }

    let mut rows: Vec<Value> = Vec::new();
    for requirement in &plan.requirements {
        // Only ids that resolve to actual test cases count towards coverage —
        // dangling references in malformed plans must not over-report.
        let mut test_ids: Vec<String> = Vec::new();
        let raw_ids = requirement
            .as_object()
            .and_then(|obj| obj.get("test_ids"))
            .cloned()
            .unwrap_or(Value::Null);
        for test_id in coerce_test_ids(&raw_ids) {
            let canonical = canonical_id_by_casefold.get(&pycompat::py_casefold(&test_id)).cloned();
            if let Some(canonical) = canonical {
                if !test_ids.contains(&canonical) {
                    test_ids.push(canonical);
                }
            }
        }
        let obj = requirement.as_object().cloned().unwrap_or_default();
        let row_id = match obj.get("id") {
            Some(v) if pycompat::py_truthy(v) => pycompat::py_str(v),
            _ => String::new(),
        };
        let row_description = match obj.get("description") {
            Some(v) if pycompat::py_truthy(v) => pycompat::py_str(v),
            _ => String::new(),
        };
        let mut row = Map::new();
        row.insert("id".to_string(), Value::String(row_id));
        row.insert("description".to_string(), Value::String(row_description));
        row.insert(
            "test_ids".to_string(),
            Value::Array(test_ids.iter().map(|t| Value::String(t.clone())).collect()),
        );
        row.insert("covered".to_string(), Value::Bool(!test_ids.is_empty()));
        rows.push(Value::Object(row));
    }

    let total = rows.len();
    let covered = rows
        .iter()
        .filter(|row| row.get("covered").and_then(Value::as_bool).unwrap_or(false))
        .count();
    let percent: Value = if total == 0 {
        Value::from(0i64)
    } else {
        // float render; round(x, 2) results are always finite.
        Value::Number(crate::utils::py_json::number_from_f64_py(pycompat::python_round(
            (covered as f64 / total as f64) * 100.0,
            2,
        )))
    };

    let mut totals = Map::new();
    totals.insert("requirements_total".to_string(), Value::from(total as i64));
    totals.insert("requirements_covered".to_string(), Value::from(covered as i64));
    totals.insert("coverage_percent".to_string(), percent);

    let mut out = Map::new();
    out.insert("requirements".to_string(), Value::Array(rows));
    out.insert("totals".to_string(), Value::Object(totals));
    Value::Object(out)
}

/// Validate `v` via `TestPlan::validate` then compute `coverage_matrix`.
pub fn coverage_matrix(v: &Value) -> Result<Value, HerculesError> {
    Ok(coverage_matrix_plan(&TestPlan::validate(v)?))
}

/// `_escape_markdown_cell`: escape pipes so a cell cannot break the table.
fn escape_markdown_cell(text: &str) -> String {
    text.replace('|', "\\|")
}

/// Port of `format_coverage_markdown`: render the coverage matrix as a small
/// Markdown report.
pub fn format_coverage_markdown(plan: &TestPlan) -> String {
    let matrix = coverage_matrix_plan(plan);
    let totals = matrix.get("totals").and_then(Value::as_object).cloned().unwrap_or_default();

    let mut lines = vec![
        "## Coverage".to_string(),
        String::new(),
        "| Requirement | Description | Test Cases | Covered |".to_string(),
        "| --- | --- | --- | --- |".to_string(),
    ];
    for row in matrix
        .get("requirements")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        let obj = row.as_object().cloned().unwrap_or_default();
        let ids: Vec<String> = obj
            .get("test_ids")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(|t| t.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        let test_ids = if ids.is_empty() {
            "-".to_string()
        } else {
            ids.join(", ")
        };
        let covered = if obj.get("covered").and_then(Value::as_bool).unwrap_or(false) {
            "Yes"
        } else {
            "No"
        };
        let row_id = obj.get("id").and_then(Value::as_str).unwrap_or("");
        let row_description = obj.get("description").and_then(Value::as_str).unwrap_or("");
        lines.push(format!(
            "| {} | {} | {} | {} |",
            escape_markdown_cell(row_id),
            escape_markdown_cell(row_description),
            test_ids,
            covered
        ));
    }

    lines.push(String::new());
    let percent_value = totals.get("coverage_percent").cloned().unwrap_or(Value::from(0i64));
    let percent_f = percent_value.as_f64().unwrap_or(0.0);
    let covered_n = totals
        .get("requirements_covered")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let total_n = totals
        .get("requirements_total")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    lines.push(format!(
        "**{}% of requirements covered ({}/{})**",
        pycompat::format_g(percent_f),
        covered_n,
        total_n
    ));
    format!("{}\n", lines.join("\n"))
}

/// Port of `filter_plan_by_test_ids`: return a subset copy of `plan`
/// restricted to `test_ids` (a list or whitespace-separated string). Ids are
/// matched case-insensitively like `coverage_matrix`; requirement `test_ids`
/// keep their original spelling (not canonicalized).
pub fn filter_plan_by_test_ids(plan: &TestPlan, test_ids: &Value) -> TestPlan {
    let wanted: std::collections::HashSet<String> = coerce_test_ids(test_ids)
        .iter()
        .map(|t| pycompat::py_casefold(t))
        .collect();

    let kept_cases: Vec<crate::intelligence::test_plan::TestCase> = plan
        .test_cases
        .iter()
        .filter(|case| wanted.contains(&pycompat::py_casefold(&case.id)))
        .cloned()
        .collect();

    let mut kept_requirements: Vec<Value> = Vec::new();
    for requirement in &plan.requirements {
        let raw_ids = requirement
            .as_object()
            .and_then(|obj| obj.get("test_ids"))
            .cloned()
            .unwrap_or(Value::Null);
        let kept_ids: Vec<Value> = coerce_test_ids(&raw_ids)
            .into_iter()
            .filter(|test_id| wanted.contains(&pycompat::py_casefold(test_id)))
            .map(Value::String)
            .collect();
        if kept_ids.is_empty() {
            continue;
        }
        let mut entry = requirement.as_object().cloned().unwrap_or_default();
        entry.insert("test_ids".to_string(), Value::Array(kept_ids));
        kept_requirements.push(Value::Object(entry));
    }

    TestPlan {
        meta: plan.meta.clone(),
        requirements: kept_requirements,
        test_cases: kept_cases,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn plan_fixture() -> TestPlan {
        TestPlan::validate(&json!({
            "meta": {},
            "requirements": [
                {"id": "REQ-001", "description": "d1", "test_ids": ["TC001", "TC999"]},
                {"id": "REQ-002", "description": "d2", "test_ids": "tc002"},
                {"id": "REQ-003", "description": "d3"}
            ],
            "test_cases": [
                {"id": "TC001", "title": "a", "steps": [{"type": "action", "description": "x"}]},
                {"id": "TC002", "title": "b", "steps": [{"type": "action", "description": "x"}]},
                {"id": "TC003", "title": "c", "steps": [{"type": "action", "description": "x"}]}
            ]
        }))
        .unwrap()
    }

    #[test]
    fn test_coverage_matrix_matching_and_dangling_refs() {
        let matrix = coverage_matrix(&plan_fixture().to_value()).unwrap();
        let rows = matrix["requirements"].as_array().unwrap();
        // TC999 is dangling and must not count.
        assert_eq!(rows[0]["test_ids"], json!(["TC001"]));
        // "tc002" matches case-insensitively and reports the canonical id.
        assert_eq!(rows[1]["test_ids"], json!(["TC002"]));
        assert_eq!(rows[1]["covered"], json!(true));
        assert_eq!(rows[2]["test_ids"], json!([]));
        assert_eq!(rows[2]["covered"], json!(false));
        let totals = &matrix["totals"];
        assert_eq!(
            *totals,
            json!({"requirements_total": 3, "requirements_covered": 2, "coverage_percent": 66.67})
        );
    }

    #[test]
    fn test_empty_plan_percent_is_json_int_zero() {
        let plan = TestPlan::validate(&json!({"meta": {}, "requirements": [], "test_cases": []})).unwrap();
        let matrix = coverage_matrix_plan(&plan);
        assert_eq!(matrix["totals"], json!({"requirements_total": 0, "requirements_covered": 0, "coverage_percent": 0}));
        // Distinguish int 0 from float 0.0 in serialization.
        assert_eq!(pycompat::compact(&matrix["totals"]["coverage_percent"]), "0");

        // Full coverage yields float 100.0.
        let plan2 = TestPlan::validate(&json!({
            "requirements": [{"id": "R", "test_ids": ["tc1"]}],
            "test_cases": [{"id": "TC1", "title": "t", "steps": [{"type": "action", "description": "x"}]}]
        }))
        .unwrap();
        let matrix2 = coverage_matrix_plan(&plan2);
        assert_eq!(matrix2["totals"]["coverage_percent"], json!(100.0));
        assert_eq!(pycompat::compact(&matrix2["totals"]["coverage_percent"]), "100.0");
    }

    #[test]
    fn test_plan_validation_error_propagates() {
        let err = coverage_matrix(&json!({"requirements": [], "test_cases": "nope"})).unwrap_err();
        assert_eq!(err.class(), "ValidationError");
    }

    #[test]
    fn test_coerce_test_ids_variants() {
        assert_eq!(coerce_test_ids(&json!("  TC001   TC002 ")), vec!["TC001", "TC002"]);
        assert_eq!(coerce_test_ids(&json!(["TC001", 2, null])), vec!["TC001", "2", "None"]);
        assert!(coerce_test_ids(&json!(42)).is_empty());
        assert!(coerce_test_ids(&json!(null)).is_empty());
    }

    #[test]
    fn test_markdown_and_filter() {
        let plan = plan_fixture();
        let md = format_coverage_markdown(&plan);
        assert!(md.contains("## Coverage"));
        assert!(md.contains("| REQ-001 | d1 | TC001 | Yes |"));
        assert!(md.contains("| REQ-003 | d3 | - | No |"));
        assert!(md.contains("**66.67% of requirements covered (2/3)**"));

        let filtered = filter_plan_by_test_ids(&plan, &json!("tc001 tc003"));
        let ids: Vec<&String> = filtered.test_cases.iter().map(|c| &c.id).collect();
        assert_eq!(ids, ["TC001", "TC003"]);
        // Requirement REQ-003 keeps its original empty mapping (dropped), REQ-001 keeps "TC001".
        assert_eq!(filtered.requirements.len(), 1);
        assert_eq!(filtered.requirements[0]["id"], "REQ-001");
        assert_eq!(filtered.requirements[0]["test_ids"], json!(["TC001"]));

        // A filter matching nothing keeps the meta but drops everything.
        let filtered2 = filter_plan_by_test_ids(&plan, &json!(["TCXXX"]));
        assert!(filtered2.test_cases.is_empty() && filtered2.requirements.is_empty());
    }
}
