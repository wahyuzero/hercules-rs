#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/intelligence/test_plan.py`.
//!
//! Upstream turns a [`NormalizedPRD`](crate::intelligence::NormalizedPRD) into
//! a structured [`TestPlan`] via an LLM, then compiles the plan to a Gherkin
//! feature file without any LLM involvement.
//!
//! Porting notes:
//! - The pydantic models (`PlanStep`, `TestCase`, `TestPlan`) are ported with
//!   full pydantic v2 validation semantics: `Literal["action", "assertion"]`
//!   for step types, `Literal` categories/priorities, `min_length=1` on
//!   `steps` (empty -> `ValidationError`), extra keys ignored, defaults kept.
//! - `plan_to_json` / `plan_from_json` round-trip via a JSON file exactly like
//!   upstream (`model_dump_json(indent=2)` / `model_validate_json`).
//! - `_normalize_case` (LLM-output normalization) is ported 1:1, including the
//!   skip/coerce log lines.
//! - `generate_test_plan` is the LLM-dependent path. The live default LLM
//!   (`testzeus_hercules.utils.litellm_helper.get_litellm_chat_model`) is a
//!   live-service dependency and is NOT ported; the function takes the LLM as
//!   a [`PlannerLlm`] trait parameter instead (upstream `await llm.ainvoke(...)`
//!   becomes a synchronous `ainvoke(&str) -> Result<String, _>` call — the
//!   upstream orchestration itself awaits prompts sequentially, so the
//!   control flow is otherwise 1:1). See [`planner_default_llm_note`].
//! - `compile_plan_to_gherkin` is fully deterministic and ported 1:1
//!   (character-based length semantics via `pycompat`).

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};

use crate::intelligence::normalized_prd::NormalizedPRD;
use crate::intelligence::prd_parser::parse_json_array;
use crate::intelligence::pycompat;
use crate::intelligence::{
    loc_with, pd_dict_type, pd_list_type, pd_literal, pd_missing, pd_model_type, pd_string_type,
    pd_too_short, HerculesError, PydanticError,
};

pub const VALID_CATEGORIES: [&str; 5] = ["functional", "error_handling", "security", "ui_ux", "performance"];
pub const VALID_PRIORITIES: [&str; 3] = ["high", "medium", "low"];

/// A single step inside a test case: either an action or an assertion.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanStep {
    /// Upstream field name is `type` (`Literal["action", "assertion"]`).
    pub step_type: String,
    pub description: String,
}

impl PlanStep {
    /// pydantic model validation, collecting ALL errors into `errors` with
    /// `loc` as the dotted-location prefix (pydantic validates every field in
    /// definition order; Literal failures are `literal_error` for any
    /// non-matching input type).
    pub fn validate_into(
        v: &Value,
        loc: &[String],
        errors: &mut Vec<PydanticError>,
    ) -> Option<PlanStep> {
        let obj = match v {
            Value::Object(map) => map,
            other => {
                errors.push(pd_model_type(loc.to_vec(), other, "PlanStep"));
                return None;
            }
        };
        let parent = Value::Object(obj.clone());
        let step_type = match obj.get("type") {
            None => {
                errors.push(pd_missing(loc_with(loc, "type"), &parent));
                None
            }
            Some(Value::String(s)) if s == "action" || s == "assertion" => Some(s.clone()),
            Some(other) => {
                errors.push(pd_literal(loc_with(loc, "type"), other, &["action", "assertion"]));
                None
            }
        };
        let description = match obj.get("description") {
            None => {
                errors.push(pd_missing(loc_with(loc, "description"), &parent));
                None
            }
            Some(Value::String(s)) => Some(s.clone()),
            Some(other) => {
                errors.push(pd_string_type(loc_with(loc, "description"), other));
                None
            }
        };
        match (step_type, description) {
            (Some(step_type), Some(description)) => Some(PlanStep {
                step_type,
                description,
            }),
            _ => None,
        }
    }

    /// pydantic model validation (`PlanStep(**data)` semantics).
    pub fn validate(v: &Value) -> Result<PlanStep, HerculesError> {
        let mut errors: Vec<PydanticError> = Vec::new();
        match Self::validate_into(v, &[], &mut errors) {
            Some(step) if errors.is_empty() => Ok(step),
            _ => Err(HerculesError::pydantic_validation_error("PlanStep", errors)),
        }
    }

    /// `model_dump()` — field order: type, description.
    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("type".to_string(), Value::String(self.step_type.clone()));
        out.insert("description".to_string(), Value::String(self.description.clone()));
        Value::Object(out)
    }
}

/// One test case of a test plan.
#[derive(Debug, Clone, PartialEq)]
pub struct TestCase {
    pub id: String,
    pub title: String,
    pub description: String,
    pub category: String,
    pub priority: String,
    pub tags: Vec<String>,
    pub steps: Vec<PlanStep>,
    pub data_refs: Vec<String>,
    pub requirement_ids: Vec<String>,
}

impl TestCase {
    /// pydantic model validation, collecting ALL errors into `errors` with
    /// `loc` as the dotted-location prefix (field order: id, title,
    /// description, category, priority, tags, steps, data_refs,
    /// requirement_ids; `steps` min_length=1 -> `too_short`).
    pub fn validate_into(
        v: &Value,
        loc: &[String],
        errors: &mut Vec<PydanticError>,
    ) -> Option<TestCase> {
        let obj = match v {
            Value::Object(map) => map,
            other => {
                errors.push(pd_model_type(loc.to_vec(), other, "TestCase"));
                return None;
            }
        };
        let parent = Value::Object(obj.clone());

        let string_list_field = |key: &str, errors: &mut Vec<PydanticError>| -> Vec<String> {
            match obj.get(key) {
                None => Vec::new(),
                Some(Value::Array(items)) => {
                    let mut out = Vec::with_capacity(items.len());
                    for (index, item) in items.iter().enumerate() {
                        match item {
                            Value::String(s) => out.push(s.clone()),
                            other => errors.push(pd_string_type(
                                loc_with(loc, &format!("{}.{}", key, index)),
                                other,
                            )),
                        }
                    }
                    out
                }
                Some(other) => {
                    errors.push(pd_list_type(loc_with(loc, key), other));
                    Vec::new()
                }
            }
        };

        let id = match obj.get("id") {
            None => {
                errors.push(pd_missing(loc_with(loc, "id"), &parent));
                None
            }
            Some(Value::String(s)) => Some(s.clone()),
            Some(other) => {
                errors.push(pd_string_type(loc_with(loc, "id"), other));
                None
            }
        };
        let title = match obj.get("title") {
            None => {
                errors.push(pd_missing(loc_with(loc, "title"), &parent));
                None
            }
            Some(Value::String(s)) => Some(s.clone()),
            Some(other) => {
                errors.push(pd_string_type(loc_with(loc, "title"), other));
                None
            }
        };
        let description = match obj.get("description") {
            None => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(other) => {
                errors.push(pd_string_type(loc_with(loc, "description"), other));
                String::new()
            }
        };
        let category = match obj.get("category") {
            None => "functional".to_string(),
            Some(Value::String(s)) if VALID_CATEGORIES.contains(&s.as_str()) => s.clone(),
            Some(other) => {
                errors.push(pd_literal(loc_with(loc, "category"), other, &VALID_CATEGORIES));
                "functional".to_string()
            }
        };
        let priority = match obj.get("priority") {
            None => "medium".to_string(),
            Some(Value::String(s)) if VALID_PRIORITIES.contains(&s.as_str()) => s.clone(),
            Some(other) => {
                errors.push(pd_literal(loc_with(loc, "priority"), other, &VALID_PRIORITIES));
                "medium".to_string()
            }
        };
        let tags = string_list_field("tags", errors);
        let steps = match obj.get("steps") {
            None => {
                errors.push(pd_missing(loc_with(loc, "steps"), &parent));
                None
            }
            Some(Value::Array(items)) => {
                if items.is_empty() {
                    errors.push(pd_too_short(
                        loc_with(loc, "steps"),
                        &Value::Array(items.clone()),
                        1,
                        0,
                    ));
                    None
                } else {
                    let mut out = Vec::with_capacity(items.len());
                    let mut all_valid = true;
                    for (index, item) in items.iter().enumerate() {
                        match PlanStep::validate_into(
                            item,
                            &loc_with(loc, &format!("steps.{}", index)),
                            errors,
                        ) {
                            Some(step) => out.push(step),
                            None => all_valid = false,
                        }
                    }
                    if all_valid {
                        Some(out)
                    } else {
                        None
                    }
                }
            }
            Some(other) => {
                errors.push(pd_list_type(loc_with(loc, "steps"), other));
                None
            }
        };
        let data_refs = string_list_field("data_refs", errors);
        let requirement_ids = string_list_field("requirement_ids", errors);

        match (id, title, steps) {
            (Some(id), Some(title), Some(steps)) => Some(TestCase {
                id,
                title,
                description,
                category,
                priority,
                tags,
                steps,
                data_refs,
                requirement_ids,
            }),
            _ => None,
        }
    }

    /// pydantic model validation (`TestCase(**data)` semantics).
    pub fn validate(v: &Value) -> Result<TestCase, HerculesError> {
        let mut errors: Vec<PydanticError> = Vec::new();
        match Self::validate_into(v, &[], &mut errors) {
            Some(case) if errors.is_empty() => Ok(case),
            _ => Err(HerculesError::pydantic_validation_error("TestCase", errors)),
        }
    }

    /// Build a `TestCase` from a dict produced by [`normalize_case`] (already
    /// normalized; used by `generate_test_plan` with `id="PENDING"`).
    fn from_normalized(case_data: &Value) -> TestCase {
        let obj = case_data.as_object().cloned().unwrap_or_default();
        let string_list = |key: &str| -> Vec<String> {
            obj.get(key)
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(|i| i.as_str().map(str::to_string)).collect())
                .unwrap_or_default()
        };
        TestCase {
            id: "PENDING".to_string(),
            title: obj.get("title").and_then(Value::as_str).unwrap_or_default().to_string(),
            description: obj.get("description").and_then(Value::as_str).unwrap_or_default().to_string(),
            category: obj.get("category").and_then(Value::as_str).unwrap_or("functional").to_string(),
            priority: obj.get("priority").and_then(Value::as_str).unwrap_or("medium").to_string(),
            tags: string_list("tags"),
            steps: obj
                .get("steps")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .map(|s| PlanStep {
                            step_type: s
                                .get("type")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            description: s
                                .get("description")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                        })
                        .collect()
                })
                .unwrap_or_default(),
            data_refs: string_list("data_refs"),
            requirement_ids: string_list("requirement_ids"),
        }
    }

    /// `model_dump()` — field order: id, title, description, category,
    /// priority, tags, steps, data_refs, requirement_ids.
    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("id".to_string(), Value::String(self.id.clone()));
        out.insert("title".to_string(), Value::String(self.title.clone()));
        out.insert("description".to_string(), Value::String(self.description.clone()));
        out.insert("category".to_string(), Value::String(self.category.clone()));
        out.insert("priority".to_string(), Value::String(self.priority.clone()));
        out.insert(
            "tags".to_string(),
            Value::Array(self.tags.iter().map(|t| Value::String(t.clone())).collect()),
        );
        out.insert(
            "steps".to_string(),
            Value::Array(self.steps.iter().map(PlanStep::to_value).collect()),
        );
        out.insert(
            "data_refs".to_string(),
            Value::Array(self.data_refs.iter().map(|t| Value::String(t.clone())).collect()),
        );
        out.insert(
            "requirement_ids".to_string(),
            Value::Array(self.requirement_ids.iter().map(|t| Value::String(t.clone())).collect()),
        );
        Value::Object(out)
    }
}

/// A complete test plan with metadata, requirement mapping and test cases.
#[derive(Debug, Clone, PartialEq)]
pub struct TestPlan {
    pub meta: Map<String, Value>,
    pub requirements: Vec<Value>,
    pub test_cases: Vec<TestCase>,
}

impl TestPlan {
    /// pydantic model validation (`TestPlan(**data)` semantics): all errors
    /// collected in field-definition order (`meta`, `requirements`,
    /// `test_cases`), rendered via
    /// [`HerculesError::pydantic_validation_error`].
    pub fn validate(v: &Value) -> Result<TestPlan, HerculesError> {
        let obj = match v {
            Value::Object(map) => map,
            other => {
                // Root-level error: empty loc (no dotted path line).
                return Err(HerculesError::pydantic_validation_error(
                    "TestPlan",
                    vec![pd_model_type(Vec::new(), other, "TestPlan")],
                ));
            }
        };
        let mut errors: Vec<PydanticError> = Vec::new();

        let meta = match obj.get("meta") {
            None => Map::new(),
            Some(Value::Object(map)) => map.clone(),
            Some(other) => {
                errors.push(pd_dict_type(vec!["meta".to_string()], other));
                Map::new()
            }
        };
        let mut requirements: Vec<Value> = Vec::new();
        match obj.get("requirements") {
            None => {}
            Some(Value::Array(items)) => {
                for (index, item) in items.iter().enumerate() {
                    match item {
                        Value::Object(_) => requirements.push(item.clone()),
                        other => errors.push(pd_dict_type(
                            loc_with(&["requirements".to_string()], &index.to_string()),
                            other,
                        )),
                    }
                }
            }
            Some(other) => {
                errors.push(pd_list_type(vec!["requirements".to_string()], other));
            }
        }
        let mut test_cases: Vec<TestCase> = Vec::new();
        match obj.get("test_cases") {
            None => {}
            Some(Value::Array(items)) => {
                for (index, item) in items.iter().enumerate() {
                    let loc = loc_with(&["test_cases".to_string()], &index.to_string());
                    if let Some(tc) = TestCase::validate_into(item, &loc, &mut errors) {
                        test_cases.push(tc);
                    }
                }
            }
            Some(other) => {
                errors.push(pd_list_type(vec!["test_cases".to_string()], other));
            }
        }

        if errors.is_empty() {
            Ok(TestPlan {
                meta,
                requirements,
                test_cases,
            })
        } else {
            Err(HerculesError::pydantic_validation_error("TestPlan", errors))
        }
    }

    /// `model_dump()` — field order: meta, requirements, test_cases.
    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("meta".to_string(), Value::Object(self.meta.clone()));
        out.insert("requirements".to_string(), Value::Array(self.requirements.clone()));
        out.insert(
            "test_cases".to_string(),
            Value::Array(self.test_cases.iter().map(TestCase::to_value).collect()),
        );
        Value::Object(out)
    }
}

/// Validate and serialize a test plan object for `plan-normalize`.
pub fn plan_validate(v: &Value) -> Result<Value, HerculesError> {
    Ok(TestPlan::validate(v)?.to_value())
}

/// `plan_to_json(plan, path)` — validate then write `model_dump_json(indent=2)`.
pub fn plan_to_json(plan: &Value, path: &str) -> Result<(), HerculesError> {
    let dumped = plan_validate(plan)?;
    let text = pycompat::py_json_dumps(&dumped, Some(2), false, false);
    std::fs::write(path, text).map_err(|err| {
        HerculesError::new("OSError", format!("could not write plan JSON file {}: {}", path, err))
    })
}

/// `plan_from_json(path)` — read a JSON file produced by [`plan_to_json`] and
/// validate it (`model_validate_json`), returning the dumped model.
pub fn plan_from_json(path: &str) -> Result<Value, HerculesError> {
    let text = std::fs::read_to_string(path).map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => {
            HerculesError::file_not_found(format!("[Errno 2] No such file or directory: '{}'", path))
        }
        _ => HerculesError::new("OSError", format!("could not read {}: {}", path, err)),
    })?;
    let parsed: Value = crate::utils::py_json::parse(&text).map_err(|_| {
        HerculesError::new("JSONDecodeError", format!("{}: invalid json", path))
    })?;
    plan_validate(&parsed)
}

// ---------------------------------------------------------------------------
// LLM-pluggable plan generation
// ---------------------------------------------------------------------------

/// The upstream default LLM (`_default_llm` -> `get_litellm_chat_model("planner_agent")`)
/// is a live-service dependency that is transport-excluded from this port.
/// Callers inject an LLM via the [`PlannerLlm`] trait; this note documents the
/// deviation in one place.
pub fn planner_default_llm_note() -> &'static str {
    "generate_test_plan requires an injected PlannerLlm; the upstream default \
     (litellm get_litellm_chat_model(\"planner_agent\")) is a live-service \
     dependency excluded from this port (upstream _default_llm)."
}

/// Upstream `_default_llm()` replacement hook: the live LiteLLM chat model.
/// Always fails here with the documented exclusion note.
pub fn planner_default_llm() -> Result<(), HerculesError> {
    Err(HerculesError::new("ImportError", planner_default_llm_note()))
}

pub trait PlannerLlm {
    fn ainvoke(&self, prompt: &str) -> Result<String, HerculesError>;
}

fn format_requirement(requirement: &crate::intelligence::normalized_prd::PRDRequirement) -> String {
    let criteria = requirement
        .acceptance_criteria
        .iter()
        .map(|criterion| format!("  - {}", criterion))
        .collect::<Vec<_>>()
        .join("\n");
    let criteria_block = if criteria.is_empty() {
        String::new()
    } else {
        format!("\nAcceptance criteria:\n{}", criteria)
    };
    let description = if requirement.description.is_empty() {
        requirement.title.clone()
    } else {
        requirement.description.clone()
    };
    format!(
        "{} - {}\nDescription: {}{}",
        requirement.id, requirement.title, description, criteria_block
    )
}

const _SINGLE_REQUIREMENT_PROMPT: &str = r#"You are a senior QA architect designing test cases for a product requirement.

Requirement under test:
{requirement}

Return ONLY a pure JSON array (no prose, no markdown fences) of test case objects:
[
  {{
    "title": "short test case title",
    "description": "what this test case verifies",
    "category": "functional" | "error_handling" | "security" | "ui_ux" | "performance",
    "priority": "high" | "medium" | "low",
    "tags": ["frontend" and/or "backend"],
    "steps": [{{"type": "action" | "assertion", "description": "concrete UI or API step"}}],
    "data_refs": ["names of data variants this case is parameterized over, e.g. valid_user, invalid_user"]
  }}
]

Rules:
- Cover the happy path with a functional case and include at least one negative/error_handling case.
- Add security, ui_ux or performance cases only when relevant to this requirement.
- Each step must be a concrete UI action or API call that references the requirement's acceptance criteria.
- If a step asserts an outcome its type MUST be "assertion" and it MUST be the last step.
- Target {case_count} test case(s).
"#;

const _BATCHED_REQUIREMENTS_PROMPT: &str = r#"You are a senior QA architect designing test cases for a set of product requirements.

Requirements:
{requirements}

Return ONLY a pure JSON array (no prose, no markdown fences) of test case objects:
[
  {{
    "requirement_id": "the id of the requirement this case tests (e.g. REQ-001)",
    "title": "short test case title",
    "description": "what this test case verifies",
    "category": "functional" | "error_handling" | "security" | "ui_ux" | "performance",
    "priority": "high" | "medium" | "low",
    "tags": ["frontend" and/or "backend"],
    "steps": [{{"type": "action" | "assertion", "description": "concrete UI or API step"}}],
    "data_refs": ["names of data variants this case is parameterized over"]
  }}
]

Rules:
- Every test case MUST carry the "requirement_id" of the requirement it tests.
- For each requirement cover the happy path (functional) and at least one negative/error_handling case.
- Add security, ui_ux or performance cases only when they are relevant.
- Each step must be a concrete UI action or API call that references the requirement's acceptance criteria.
- If a step asserts an outcome its type MUST be "assertion" and it MUST be the last step.
- Target {case_count} test case(s) per requirement.
"#;

/// `str(x or "")` helper: falsy values (None, "", 0, [], {}) become "".
fn py_or_str(v: Option<&Value>) -> String {
    match v {
        Some(value) if pycompat::py_truthy(value) => pycompat::py_str(value),
        _ => String::new(),
    }
}

/// Port of `_normalize_case`: validate/normalize one raw LLM test case dict;
/// returns `None` (with a log) when unusable. The returned value is the
/// normalized case dict in upstream key order.
pub fn normalize_case(item: &Value, requirement_id: &str, context: &str) -> Option<Value> {
    let obj = match item.as_object() {
        Some(obj) => obj,
        None => {
            crate::log_warn!(
                "{}: skipping non-object test case entry: {}",
                context,
                pycompat::py_repr(item)
            );
            return None;
        }
    };
    let title = pycompat::py_trim(&py_or_str(obj.get("title"))).to_string();
    if title.is_empty() {
        crate::log_warn!(
            "{}: skipping test case without a title: {}",
            context,
            pycompat::py_repr(item)
        );
        return None;
    }

    let mut steps: Vec<Value> = Vec::new();
    if let Some(raw_steps) = obj.get("steps").and_then(Value::as_array) {
        for raw_step in raw_steps {
            let Some(step_obj) = raw_step.as_object() else {
                continue;
            };
            let step_type = pycompat::py_trim(&py_or_str(step_obj.get("type"))).to_lowercase();
            let description = pycompat::py_trim(&py_or_str(step_obj.get("description"))).to_string();
            if (step_type != "action" && step_type != "assertion") || description.is_empty() {
                continue;
            }
            let mut step = Map::new();
            step.insert("type".to_string(), Value::String(step_type));
            step.insert("description".to_string(), Value::String(description));
            steps.push(Value::Object(step));
        }
    }
    if steps.is_empty() {
        crate::log_warn!(
            "{}: skipping test case {} without any valid steps",
            context,
            pycompat::py_repr_str(&title)
        );
        return None;
    }

    let mut category = pycompat::py_trim(&py_or_str(obj.get("category"))).to_lowercase();
    if category.is_empty() {
        category = "functional".to_string();
    }
    if !VALID_CATEGORIES.contains(&category.as_str()) {
        crate::log_debug!(
            "{}: unknown category {} for case {}, coercing to 'functional'",
            context,
            pycompat::py_repr_str(&category),
            pycompat::py_repr_str(&title)
        );
        category = "functional".to_string();
    }
    let mut priority = pycompat::py_trim(&py_or_str(obj.get("priority"))).to_lowercase();
    if priority.is_empty() {
        priority = "medium".to_string();
    }
    if !VALID_PRIORITIES.contains(&priority.as_str()) {
        crate::log_debug!(
            "{}: unknown priority {} for case {}, coercing to 'medium'",
            context,
            pycompat::py_repr_str(&priority),
            pycompat::py_repr_str(&title)
        );
        priority = "medium".to_string();
    }
    let normalized_string_list = |key: &str| -> Vec<Value> {
        match obj.get(key).and_then(Value::as_array) {
            Some(items) => items
                .iter()
                .map(|tag| pycompat::py_trim(&pycompat::py_str(tag)).to_string())
                .filter(|t| !t.is_empty())
                .map(Value::String)
                .collect(),
            None => Vec::new(),
        }
    };
    let tags = normalized_string_list("tags");
    let data_refs = normalized_string_list("data_refs");

    let mut out = Map::new();
    out.insert("title".to_string(), Value::String(title));
    out.insert(
        "description".to_string(),
        Value::String(pycompat::py_trim(&py_or_str(obj.get("description"))).to_string()),
    );
    out.insert("category".to_string(), Value::String(category));
    out.insert("priority".to_string(), Value::String(priority));
    out.insert("tags".to_string(), Value::Array(tags));
    out.insert("steps".to_string(), Value::Array(steps));
    out.insert("data_refs".to_string(), Value::Array(data_refs));
    out.insert(
        "requirement_ids".to_string(),
        Value::Array(vec![Value::String(requirement_id.to_string())]),
    );
    Some(Value::Object(out))
}

/// Port of `generate_test_plan` (LLM injected via [`PlannerLlm`]; see the
/// module docs for the async/live-service deviation).
pub fn generate_test_plan(
    prd: &NormalizedPRD,
    llm: &dyn PlannerLlm,
    cases_per_requirement: i64,
    include_categories: Option<&[String]>,
) -> Result<TestPlan, HerculesError> {
    if prd.requirements.is_empty() {
        return Err(HerculesError::value_error(
            "Cannot generate a test plan: the PRD contains no requirements",
        ));
    }

    let case_limit = cases_per_requirement.max(1);
    let allowed_categories: Option<HashSet<String>> = match include_categories {
        Some(list) if !list.is_empty() => Some(
            list.iter()
                .map(|c| pycompat::py_trim(&c.to_lowercase()).to_string())
                .collect(),
        ),
        _ => None,
    };

    let mut raw_cases_by_requirement: HashMap<String, Vec<Value>> = prd
        .requirements
        .iter()
        .map(|r| (r.id.clone(), Vec::new()))
        .collect();
    let requirement_ids: HashSet<String> = raw_cases_by_requirement.keys().cloned().collect();

    if prd.requirements.len() <= 3 {
        let requirements_block = prd
            .requirements
            .iter()
            .map(format_requirement)
            .collect::<Vec<_>>()
            .join("\n\n");
        let prompt = pycompat::py_format(
            _BATCHED_REQUIREMENTS_PROMPT,
            &[("requirements", &requirements_block), ("case_count", &case_limit.to_string())],
        );
        crate::log_info!(
            "Generating test cases for {} requirements in a single batched prompt",
            prd.requirements.len()
        );
        let result = (|| -> Result<(), HerculesError> {
            let response = llm.ainvoke(&prompt)?;
            let items = parse_json_array(&response, "batched test case generation")?;
            for item in &items {
                if !item.is_object() {
                    crate::log_warn!(
                        "Batched test case generation: skipping non-object entry: {}",
                        pycompat::py_repr(item)
                    );
                    continue;
                }
                let requirement_id =
                    pycompat::py_trim(&py_or_str(item.get("requirement_id"))).to_string();
                if !requirement_ids.contains(&requirement_id) {
                    crate::log_warn!(
                        "Batched test case generation: skipping case with unknown requirement_id {}",
                        pycompat::py_repr_str(&requirement_id)
                    );
                    continue;
                }
                if let Some(normalized) = normalize_case(
                    item,
                    &requirement_id,
                    &format!("requirement {}", requirement_id),
                ) {
                    raw_cases_by_requirement
                        .entry(requirement_id.clone())
                        .or_default()
                        .push(normalized);
                }
            }
            Ok(())
        })();
        if let Err(exc) = result {
            crate::log_warn!(
                "Batched test case generation failed and will be skipped: {}",
                exc
            );
        }
    } else {
        for requirement in &prd.requirements {
            let requirement_block = format_requirement(requirement);
            let prompt = pycompat::py_format(
                _SINGLE_REQUIREMENT_PROMPT,
                &[("requirement", &requirement_block), ("case_count", &case_limit.to_string())],
            );
            crate::log_info!(
                "Generating test cases for requirement {} ({})",
                requirement.id,
                requirement.title
            );
            let requirement_id = requirement.id.clone();
            let result = (|| -> Result<(), HerculesError> {
                let response = llm.ainvoke(&prompt)?;
                let items = parse_json_array(
                    &response,
                    &format!("requirement {} test case generation", requirement_id),
                )?;
                for item in &items {
                    if let Some(normalized) = normalize_case(
                        item,
                        &requirement_id,
                        &format!("requirement {}", requirement_id),
                    ) {
                        raw_cases_by_requirement
                            .entry(requirement_id.clone())
                            .or_default()
                            .push(normalized);
                    }
                }
                Ok(())
            })();
            if let Err(exc) = result {
                crate::log_warn!(
                    "Skipping requirement {}: test case generation failed: {}",
                    requirement.id,
                    exc
                );
            }
        }
    }

    let mut test_cases: Vec<TestCase> = Vec::new();
    for requirement in &prd.requirements {
        let empty: Vec<Value> = Vec::new();
        for case_data in raw_cases_by_requirement.get(&requirement.id).unwrap_or(&empty) {
            let category = case_data.get("category").and_then(Value::as_str).unwrap_or("");
            if let Some(allowed) = &allowed_categories {
                if !allowed.contains(category) {
                    crate::log_debug!(
                        "Dropping case {}: category {} not in include_categories",
                        pycompat::py_repr_str(
                            case_data.get("title").and_then(Value::as_str).unwrap_or("")
                        ),
                        pycompat::py_repr_str(category)
                    );
                    continue;
                }
            }
            test_cases.push(TestCase::from_normalized(case_data));
        }
    }

    if test_cases.is_empty() {
        return Err(HerculesError::value_error(format!(
            "No test cases could be generated for project: {}",
            prd.project_name
        )));
    }

    for (index, test_case) in test_cases.iter_mut().enumerate() {
        test_case.id = format!("TC{:03}", index + 1);
    }

    let mut case_ids_by_requirement: HashMap<String, Vec<String>> = prd
        .requirements
        .iter()
        .map(|r| (r.id.clone(), Vec::new()))
        .collect();
    for test_case in &test_cases {
        for requirement_id in &test_case.requirement_ids {
            case_ids_by_requirement
                .entry(requirement_id.clone())
                .or_default()
                .push(test_case.id.clone());
        }
    }

    let requirements_mapping: Vec<Value> = prd
        .requirements
        .iter()
        .map(|requirement| {
            let mut entry = Map::new();
            entry.insert("id".to_string(), Value::String(requirement.id.clone()));
            entry.insert(
                "description".to_string(),
                Value::String(if requirement.description.is_empty() {
                    requirement.title.clone()
                } else {
                    requirement.description.clone()
                }),
            );
            entry.insert("source".to_string(), Value::String(requirement.source.clone()));
            entry.insert(
                "test_ids".to_string(),
                Value::Array(
                    case_ids_by_requirement
                        .get(&requirement.id)
                        .cloned()
                        .unwrap_or_default()
                        .into_iter()
                        .map(Value::String)
                        .collect(),
                ),
            );
            Value::Object(entry)
        })
        .collect();

    let mut meta = Map::new();
    meta.insert("project".to_string(), Value::String(prd.project_name.clone()));
    meta.insert(
        "version".to_string(),
        prd.source_metadata.get("version").cloned().unwrap_or_else(|| Value::String("1.0".to_string())),
    );
    meta.insert("generated_by".to_string(), Value::String("hercules".to_string()));

    Ok(TestPlan {
        meta,
        requirements: requirements_mapping,
        test_cases,
    })
}

// ---------------------------------------------------------------------------
// Deterministic Gherkin compilation
// ---------------------------------------------------------------------------

/// `_sanitize_line`: collapse whitespace/newlines into single spaces and
/// optionally truncate (character semantics like Python).
pub fn sanitize_line(text: &str, max_length: Option<usize>) -> String {
    let mut sanitized = pycompat::py_join_ws(text);
    if let Some(max) = max_length {
        if pycompat::py_char_len(&sanitized) > max {
            sanitized =
                pycompat::py_trim_end(&pycompat::py_slice_chars(&sanitized, 0, max)).to_string();
        }
    }
    sanitized
}

/// Port of `compile_plan_to_gherkin`: deterministically compile a
/// [`TestPlan`] into a Gherkin feature file. No LLM is involved.
pub fn compile_plan_to_gherkin(plan: &TestPlan, feature_title: Option<&str>) -> String {
    let project = match plan.meta.get("project") {
        Some(v) if pycompat::py_truthy(v) => pycompat::py_str(v),
        _ => "Unnamed Project".to_string(),
    };
    let default_title = format!("Hercules Test Plan - {}", project);
    let title_text = match feature_title {
        Some(t) if !t.is_empty() => t.to_string(),
        _ => default_title,
    };
    let title = sanitize_line(&title_text, Some(200)).replace('|', "/");
    let mut lines: Vec<String> = vec![format!("Feature: {}", title), String::new()];

    let mut seen_titles: HashMap<String, usize> = HashMap::new();
    for case in &plan.test_cases {
        let mut scenario_title = sanitize_line(&case.title, Some(120));
        if let Some(count) = seen_titles.get_mut(&scenario_title) {
            *count += 1;
            scenario_title = format!("{}_{}", scenario_title, count);
        } else {
            seen_titles.insert(scenario_title.clone(), 1);
        }

        // Sanitize refs first: only non-empty refs justify an Outline (a
        // "Scenario Outline:" without an Examples block would be invalid Gherkin).
        let refs: Vec<String> = case
            .data_refs
            .iter()
            .filter(|r| !sanitize_line(r, None).is_empty())
            .map(|r| sanitize_line(r, None).replace('|', "/"))
            .collect();
        let keyword = if refs.is_empty() { "Scenario:" } else { "Scenario Outline:" };
        let case_id = sanitize_line(&case.id, None);
        lines.push(format!("{} {} {}", keyword, case_id, scenario_title));

        let mut first_action_seen = false;
        for step in &case.steps {
            let description = sanitize_line(&step.description, None).replace('|', "/");
            if step.step_type == "assertion" {
                lines.push(format!("  Then {}", description));
            } else if !first_action_seen {
                first_action_seen = true;
                lines.push(format!("  Given {}", description));
            } else {
                lines.push(format!("  When {}", description));
            }
        }

        if !refs.is_empty() {
            lines.push(String::new());
            lines.push("  Examples:".to_string());
            lines.push(format!("    | {} |", refs.join(" | ")));
            let placeholders: Vec<String> = refs.iter().map(|r| format!("<{}>", r)).collect();
            lines.push(format!("    | {} |", placeholders.join(" | ")));
        }
        lines.push(String::new());
    }

    let joined = lines.join("\n");
    let trimmed = joined.trim_end_matches('\n');
    format!("{}\n", trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct FakeLlm {
        content: String,
    }
    impl PlannerLlm for FakeLlm {
        fn ainvoke(&self, _prompt: &str) -> Result<String, HerculesError> {
            Ok(self.content.clone())
        }
    }
    struct BrokenLlm;
    impl PlannerLlm for BrokenLlm {
        fn ainvoke(&self, _prompt: &str) -> Result<String, HerculesError> {
            Err(HerculesError::new("RuntimeError", "llm down"))
        }
    }

    fn sample_prd() -> NormalizedPRD {
        NormalizedPRD::validate(&json!({
            "project_name": "Demo",
            "summary": "S",
            "requirements": [
                {"id": "REQ-001", "title": "Login", "description": "Users log in",
                 "acceptance_criteria": ["email required"], "source": "chunk 1"}
            ]
        }))
        .unwrap()
    }

    #[test]
    fn test_plan_validate_field_order_and_defaults() {
        let v = json!({
            "meta": {"project": "Demo"},
            "requirements": [{"id": "REQ-001", "test_ids": "TC001 TC002"}],
            "test_cases": [{
                "id": "TC001", "title": "Login works",
                "steps": [{"type": "action", "description": "open"}]
            }]
        });
        let dumped = plan_validate(&v).unwrap();
        let keys: Vec<&String> = dumped.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["meta", "requirements", "test_cases"]);
        let case = &dumped["test_cases"][0];
        let case_keys: Vec<&String> = case.as_object().unwrap().keys().collect();
        assert_eq!(
            case_keys,
            ["id", "title", "description", "category", "priority", "tags", "steps", "data_refs", "requirement_ids"]
        );
        assert_eq!(case["description"], "");
        assert_eq!(case["category"], "functional");
        assert_eq!(case["priority"], "medium");
        let step_keys: Vec<&String> = case["steps"][0].as_object().unwrap().keys().collect();
        assert_eq!(step_keys, ["type", "description"]);
    }

    #[test]
    fn test_plan_validate_error_paths() {
        // Empty steps -> too_short ValidationError.
        let v = json!({"test_cases": [{"id": "1", "title": "t", "steps": []}]});
        let err = plan_validate(&v).unwrap_err();
        assert_eq!(err.class(), "ValidationError");
        assert!(err.message().contains("at least 1 item"));

        // Bad step type literal.
        let v2 = json!({"test_cases": [{"id": "1", "title": "t",
            "steps": [{"type": "verify", "description": "d"}]}]});
        let err2 = plan_validate(&v2).unwrap_err();
        assert_eq!(err2.class(), "ValidationError");
        assert!(err2.message().contains("'action' or 'assertion'"));

        // Bad category / priority literals.
        let v3 = json!({"test_cases": [{"id": "1", "title": "t", "category": "nope",
            "steps": [{"type": "action", "description": "d"}]}]});
        assert!(plan_validate(&v3).unwrap_err().message().contains("literal_error"));
        let v4 = json!({"test_cases": [{"id": "1", "title": "t", "priority": "urgent",
            "steps": [{"type": "action", "description": "d"}]}]});
        assert!(plan_validate(&v4).unwrap_err().message().contains("priority"));

        // Missing steps entirely, and a non-dict requirement row.
        let v5 = json!({"test_cases": [{"id": "1", "title": "t"}]});
        assert!(plan_validate(&v5).unwrap_err().message().contains("steps"));
        let v6 = json!({"requirements": ["not-a-dict"]});
        assert!(plan_validate(&v6).unwrap_err().message().contains("requirements.0"));
    }

    #[test]
    fn test_normalize_case_paths() {
        let good = json!({
            "title": "  Valid login  ",
            "description": "logs in",
            "category": "ERROR_HANDLING",
            "priority": "urgent",
            "tags": [" frontend ", "", 3],
            "steps": [
                {"type": "ACTION", "description": " submit "},
                "junk",
                {"type": "assertion", "description": "error shown"}
            ],
            "data_refs": ["valid_user"]
        });
        let normalized = normalize_case(&good, "REQ-001", "ctx").unwrap();
        assert_eq!(normalized["title"], "Valid login");
        assert_eq!(normalized["category"], "error_handling"); // lowercased, valid
        assert_eq!(normalized["priority"], "medium"); // 'urgent' coerced
        // str(3).strip() -> "3" is kept (Python str() coercion of numbers).
        assert_eq!(normalized["tags"], json!(["frontend", "3"]));
        assert_eq!(normalized["steps"].as_array().unwrap().len(), 2);
        assert_eq!(normalized["steps"][0]["type"], "action");
        assert_eq!(normalized["requirement_ids"], json!(["REQ-001"]));

        // Non-object entry -> None.
        assert!(normalize_case(&json!("nope"), "R", "ctx").is_none());
        // No valid steps -> None.
        let no_steps = json!({"title": "T", "steps": [{"type": "bad", "description": "x"}]});
        assert!(normalize_case(&no_steps, "R", "ctx").is_none());
        // No title -> None.
        let no_title = json!({"title": "  ", "steps": [{"type": "action", "description": "x"}]});
        assert!(normalize_case(&no_title, "R", "ctx").is_none());
    }

    #[test]
    fn test_generate_test_plan_and_error_paths() {
        let prd = sample_prd();
        // Empty PRD -> ValueError.
        let empty = NormalizedPRD::validate(&json!({})).unwrap();
        let err = generate_test_plan(&empty, &FakeLlm { content: "[]".into() }, 3, None).unwrap_err();
        assert_eq!(err.class(), "ValueError");
        assert!(err.message().contains("contains no requirements"));

        // Batched path (1 requirement <= 3): one valid case, one skipped.
        let content = "```json\n[{\"requirement_id\": \"REQ-001\", \"title\": \"Happy path\", \
            \"steps\": [{\"type\": \"action\", \"description\": \"open app\"}]}, \
            {\"requirement_id\": \"REQ-999\", \"title\": \"Unknown\", \
             \"steps\": [{\"type\": \"action\", \"description\": \"x\"}]}, \
            {\"title\": \"No steps at all\"}]\n```";
        let plan = generate_test_plan(&prd, &FakeLlm { content: content.into() }, 3, None).unwrap();
        assert_eq!(plan.test_cases.len(), 1);
        assert_eq!(plan.test_cases[0].id, "TC001");
        assert_eq!(plan.test_cases[0].requirement_ids, vec!["REQ-001"]);
        assert_eq!(plan.meta["project"], "Demo");
        assert_eq!(plan.meta["generated_by"], "hercules");
        assert_eq!(plan.requirements[0]["test_ids"], json!(["TC001"]));

        // Zero usable cases -> ValueError mentioning the project.
        let err2 = generate_test_plan(&prd, &BrokenLlm, 3, None).unwrap_err();
        assert_eq!(err2.class(), "ValueError");
        assert!(err2.message().contains("No test cases could be generated for project: Demo"));
    }

    #[test]
    fn test_pydantic_error_format_exact() {
        let v = json!({"test_cases": [{"id": "TC1", "title": "t", "steps": [{"type": "navigate", "description": "go"}]}]});
        let err = plan_validate(&v).unwrap_err();
        assert_eq!(err.class(), "ValidationError");
        assert_eq!(
            err.message(),
            "1 validation error for TestPlan\ntest_cases.0.steps.0.type\n  Input should be 'action' or 'assertion' [type=literal_error, input_value='navigate', input_type=str]\n    For further information visit https://errors.pydantic.dev/2.14/v/literal_error"
        );

        let v2 = json!({"test_cases": [{"id": "TC1", "title": "t", "steps": []}]});
        let err2 = plan_validate(&v2).unwrap_err();
        assert_eq!(
            err2.message(),
            "1 validation error for TestPlan\ntest_cases.0.steps\n  List should have at least 1 item after validation, not 0 [type=too_short, input_value=[], input_type=list]\n    For further information visit https://errors.pydantic.dev/2.14/v/too_short"
        );

        // Root not an object: empty loc -> no dotted path line at all.
        let err3 = plan_validate(&json!([1, 2])).unwrap_err();
        assert_eq!(
            err3.message(),
            "1 validation error for TestPlan\n  Input should be a valid dictionary or instance of TestPlan [type=model_type, input_value=[1, 2], input_type=list]\n    For further information visit https://errors.pydantic.dev/2.14/v/model_type"
        );

        let err4 = plan_validate(&json!({
            "meta": 3,
            "requirements": ["x"],
            "test_cases": [{"id": 1, "title": "t", "steps": []}, "junk"]
        }))
        .unwrap_err();
        assert_eq!(
            err4.message(),
            "5 validation errors for TestPlan\n\
meta\n  Input should be a valid dictionary [type=dict_type, input_value=3, input_type=int]\n    For further information visit https://errors.pydantic.dev/2.14/v/dict_type\n\
requirements.0\n  Input should be a valid dictionary [type=dict_type, input_value='x', input_type=str]\n    For further information visit https://errors.pydantic.dev/2.14/v/dict_type\n\
test_cases.0.id\n  Input should be a valid string [type=string_type, input_value=1, input_type=int]\n    For further information visit https://errors.pydantic.dev/2.14/v/string_type\n\
test_cases.0.steps\n  List should have at least 1 item after validation, not 0 [type=too_short, input_value=[], input_type=list]\n    For further information visit https://errors.pydantic.dev/2.14/v/too_short\n\
test_cases.1\n  Input should be a valid dictionary or instance of TestCase [type=model_type, input_value='junk', input_type=str]\n    For further information visit https://errors.pydantic.dev/2.14/v/model_type"
        );

        // Five-value literal message (category) and int input for priority.
        let err5 = plan_validate(&json!({"test_cases": [{"id": "1", "title": "t", "category": "nope", "steps": [{"type": "action", "description": "d"}]}]})).unwrap_err();
        assert!(err5.message().contains(
            "test_cases.0.category\n  Input should be 'functional', 'error_handling', 'security', 'ui_ux' or 'performance' [type=literal_error, input_value='nope', input_type=str]"
        ));
        let err6 = plan_validate(&json!({"test_cases": [{"id": "1", "title": "t", "priority": 5, "steps": [{"type": "action", "description": "d"}]}]})).unwrap_err();
        assert!(err6
            .message()
            .contains("test_cases.0.priority\n  Input should be 'high', 'medium' or 'low' [type=literal_error, input_value=5, input_type=int]"));
    }

    #[test]
    fn test_gherkin_compilation() {
        let plan = TestPlan::validate(&json!({
            "meta": {"project": "Cart"},
            "test_cases": [
                {"id": "TC001", "title": "Checkout", "data_refs": ["valid | user"],
                 "steps": [
                    {"type": "action", "description": "open   shop"},
                    {"type": "action", "description": "add item"},
                    {"type": "assertion", "description": "cart shows"}
                 ]},
                {"id": "TC002", "title": "Checkout", "steps": [{"type": "assertion", "description": "done"}]},
                {"id": "TC003", "title": "Empty refs", "data_refs": ["  "], "steps": [{"type": "action", "description": "x"}]}
            ]
        }))
        .unwrap();
        let gherkin = compile_plan_to_gherkin(&plan, None);
        let lines: Vec<&str> = gherkin.lines().collect();
        assert_eq!(lines[0], "Feature: Hercules Test Plan - Cart");
        assert_eq!(lines[2], "Scenario Outline: TC001 Checkout");
        assert_eq!(lines[3], "  Given open shop");
        assert_eq!(lines[4], "  When add item");
        assert_eq!(lines[5], "  Then cart shows");
        assert_eq!(lines[6], "");
        assert_eq!(lines[7], "  Examples:");
        assert_eq!(lines[8], "    | valid / user |");
        assert_eq!(lines[9], "    | <valid / user> |");
        // Duplicate title gets a numeric suffix.
        assert!(gherkin.contains("Scenario: TC002 Checkout_2\n"));
        assert!(gherkin.contains("Scenario: TC003 Empty refs\n  Given x"));
        assert!(!gherkin.contains("TC003 Empty refs\n  Examples:"));
        assert!(gherkin.ends_with('\n') && !gherkin.ends_with("\n\n"));
    }
}
