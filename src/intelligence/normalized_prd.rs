#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/intelligence/normalized_prd.py`.
//!
//! Upstream defines two pydantic v2 models:
//!
//! - `PRDRequirement` — `id: str`, `title: str`, `description: str`,
//!   `acceptance_criteria: list[str] = []`, `source: str = ""`.
//! - `NormalizedPRD` — `project_name: str = "Unnamed Project"`,
//!   `summary: str = ""`, `requirements: list[PRDRequirement] = []`,
//!   `source_metadata: dict[str, Any] = {}`.
//!
//! Pydantic v2 semantics reproduced 1:1 by [`NormalizedPRD::validate`]:
//! - missing fields raise `ValidationError` (except fields with defaults),
//! - `None` / numbers / bools are NOT coerced into `str` fields (pydantic v2
//!   rejects them; `coerce_numbers_to_str` is off upstream),
//! - extra keys are ignored (`model_config.extra` defaults to `"ignore"`),
//! - `model_dump` emits fields in declaration order, which is preserved by
//!   `serde_json`'s `preserve_order` feature.
//!
//! `prd_to_json` / `prd_from_json` round-trip through a JSON file exactly like
//! upstream (`model_dump_json(indent=2)` on write, `model_validate_json` on
//! read).

use serde_json::{Map, Value};

use crate::intelligence::pycompat;
use crate::intelligence::{
    loc_with, pd_dict_type, pd_list_type, pd_missing, pd_model_type, pd_string_type,
    HerculesError, PydanticError,
};

/// A single, testable product requirement extracted from a PRD source.
#[derive(Debug, Clone, PartialEq)]
pub struct PRDRequirement {
    pub id: String,
    pub title: String,
    pub description: String,
    pub acceptance_criteria: Vec<String>,
    pub source: String,
}

impl PRDRequirement {
    /// pydantic model validation, collecting ALL errors into `errors` with
    /// `loc` as the dotted-location prefix (pydantic validates every field in
    /// definition order and reports every failure, like
    /// `NormalizedPRD.model_validate` on nested items).
    pub fn validate_into(
        v: &Value,
        loc: &[String],
        errors: &mut Vec<PydanticError>,
    ) -> Option<PRDRequirement> {
        let obj = match v {
            Value::Object(map) => map,
            other => {
                errors.push(pd_model_type(loc.to_vec(), other, "PRDRequirement"));
                return None;
            }
        };
        let parent = Value::Object(obj.clone());
        let mut id = None;
        let mut title = None;
        let mut description = None;
        match obj.get("id") {
            None => errors.push(pd_missing(loc_with(loc, "id"), &parent)),
            Some(Value::String(s)) => id = Some(s.clone()),
            Some(other) => errors.push(pd_string_type(loc_with(loc, "id"), other)),
        }
        match obj.get("title") {
            None => errors.push(pd_missing(loc_with(loc, "title"), &parent)),
            Some(Value::String(s)) => title = Some(s.clone()),
            Some(other) => errors.push(pd_string_type(loc_with(loc, "title"), other)),
        }
        match obj.get("description") {
            None => errors.push(pd_missing(loc_with(loc, "description"), &parent)),
            Some(Value::String(s)) => description = Some(s.clone()),
            Some(other) => errors.push(pd_string_type(loc_with(loc, "description"), other)),
        }
        let acceptance_criteria = match obj.get("acceptance_criteria") {
            None => Vec::new(),
            Some(Value::Array(items)) => {
                let mut out = Vec::with_capacity(items.len());
                for (index, item) in items.iter().enumerate() {
                    match item {
                        Value::String(s) => out.push(s.clone()),
                        other => errors.push(pd_string_type(
                            loc_with(loc, &format!("acceptance_criteria.{}", index)),
                            other,
                        )),
                    }
                }
                out
            }
            Some(other) => {
                errors.push(pd_list_type(loc_with(loc, "acceptance_criteria"), other));
                Vec::new()
            }
        };
        let source = match obj.get("source") {
            None => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(other) => {
                errors.push(pd_string_type(loc_with(loc, "source"), other));
                String::new()
            }
        };
        match (id, title, description) {
            (Some(id), Some(title), Some(description)) => Some(PRDRequirement {
                id,
                title,
                description,
                acceptance_criteria,
                source,
            }),
            _ => None,
        }
    }

    /// pydantic model validation (`PRDRequirement(**data)` semantics).
    pub fn validate(v: &Value) -> Result<PRDRequirement, HerculesError> {
        let mut errors: Vec<PydanticError> = Vec::new();
        match Self::validate_into(v, &[], &mut errors) {
            Some(req) if errors.is_empty() => Ok(req),
            _ => Err(HerculesError::pydantic_validation_error(
                "PRDRequirement", errors,
            )),
        }
    }

    /// `model_dump()` — field order: id, title, description,
    /// acceptance_criteria, source.
    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("id".to_string(), Value::String(self.id.clone()));
        out.insert("title".to_string(), Value::String(self.title.clone()));
        out.insert("description".to_string(), Value::String(self.description.clone()));
        out.insert(
            "acceptance_criteria".to_string(),
            Value::Array(
                self.acceptance_criteria
                    .iter()
                    .map(|c| Value::String(c.clone()))
                    .collect(),
            ),
        );
        out.insert("source".to_string(), Value::String(self.source.clone()));
        Value::Object(out)
    }
}

/// Structured representation of a full PRD document.
#[derive(Debug, Clone, PartialEq)]
pub struct NormalizedPRD {
    pub project_name: String,
    pub summary: String,
    pub requirements: Vec<PRDRequirement>,
    pub source_metadata: Map<String, Value>,
}

impl NormalizedPRD {
    /// pydantic model validation (`NormalizedPRD(**data)` semantics): every
    /// field is validated in definition order and ALL errors are collected
    /// (pydantic does not fail fast), then rendered via
    /// [`HerculesError::pydantic_validation_error`].
    pub fn validate(v: &Value) -> Result<NormalizedPRD, HerculesError> {
        let obj = match v {
            Value::Object(map) => map,
            other => {
                // Root-level error: empty loc (no dotted path line).
                return Err(HerculesError::pydantic_validation_error(
                    "NormalizedPRD",
                    vec![pd_model_type(Vec::new(), other, "NormalizedPRD")],
                ));
            }
        };
        let mut errors: Vec<PydanticError> = Vec::new();

        let project_name = match obj.get("project_name") {
            None => "Unnamed Project".to_string(),
            Some(Value::String(s)) => s.clone(),
            Some(other) => {
                errors.push(pd_string_type(vec!["project_name".to_string()], other));
                // Placeholder: the final result is discarded when errors exist.
                "Unnamed Project".to_string()
            }
        };
        let summary = match obj.get("summary") {
            None => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(other) => {
                errors.push(pd_string_type(vec!["summary".to_string()], other));
                String::new()
            }
        };
        let mut requirements: Vec<PRDRequirement> = Vec::new();
        match obj.get("requirements") {
            None => {}
            Some(Value::Array(items)) => {
                for (index, item) in items.iter().enumerate() {
                    let loc = vec![
                        "requirements".to_string(),
                        index.to_string(),
                    ];
                    if let Some(req) = PRDRequirement::validate_into(item, &loc, &mut errors) {
                        requirements.push(req);
                    }
                }
            }
            Some(other) => {
                errors.push(pd_list_type(vec!["requirements".to_string()], other));
            }
        }
        let source_metadata = match obj.get("source_metadata") {
            None => Map::new(),
            Some(Value::Object(map)) => map.clone(),
            Some(other) => {
                errors.push(pd_dict_type(vec!["source_metadata".to_string()], other));
                Map::new()
            }
        };

        if errors.is_empty() {
            Ok(NormalizedPRD {
                project_name,
                summary,
                requirements,
                source_metadata,
            })
        } else {
            Err(HerculesError::pydantic_validation_error("NormalizedPRD", errors))
        }
    }

    /// `model_dump()` — field order: project_name, summary, requirements,
    /// source_metadata.
    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("project_name".to_string(), Value::String(self.project_name.clone()));
        out.insert("summary".to_string(), Value::String(self.summary.clone()));
        out.insert(
            "requirements".to_string(),
            Value::Array(self.requirements.iter().map(PRDRequirement::to_value).collect()),
        );
        out.insert("source_metadata".to_string(), Value::Object(self.source_metadata.clone()));
        Value::Object(out)
    }
}

/// Normalize and serialize a PRD object for `prd-normalize` (field order:
/// `project_name`, `summary`, `requirements`, `source_metadata`).
pub fn prd_validate(v: &Value) -> Result<Value, HerculesError> {
    Ok(NormalizedPRD::validate(v)?.to_value())
}

/// `prd_to_json(prd, path)` — validate then write `model_dump_json(indent=2)`
/// (pydantic pretty-printing, UTF-8, no trailing newline) to `path`.
pub fn prd_to_json(prd: &Value, path: &str) -> Result<(), HerculesError> {
    let dumped = prd_validate(prd)?;
    let text = pycompat::py_json_dumps(&dumped, Some(2), false, false);
    std::fs::write(path, text).map_err(|err| {
        HerculesError::new(
            "OSError",
            format!("could not write PRD JSON file {}: {}", path, err),
        )
    })
}

/// `prd_from_json(path)` — read a JSON file produced by [`prd_to_json`] and
/// validate it (`model_validate_json`), returning the dumped model.
pub fn prd_from_json(path: &str) -> Result<Value, HerculesError> {
    let text = std::fs::read_to_string(path).map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => {
            HerculesError::file_not_found(format!("[Errno 2] No such file or directory: '{}'", path))
        }
        _ => HerculesError::new("OSError", format!("could not read {}: {}", path, err)),
    })?;
    let parsed: Value = crate::utils::py_json::parse(&text).map_err(|_| {
        HerculesError::new("JSONDecodeError", format!("{}: invalid json", path))
    })?;
    prd_validate(&parsed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_defaults_and_field_order() {
        let v = json!({"requirements": [
            {"id": "REQ-001", "title": "Login", "description": "Users log in"}
        ]});
        let dumped = prd_validate(&v).unwrap();
        let keys: Vec<&String> = dumped.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["project_name", "summary", "requirements", "source_metadata"]);
        assert_eq!(dumped["project_name"], "Unnamed Project");
        assert_eq!(dumped["summary"], "");
        assert_eq!(dumped["source_metadata"], json!({}));
        let req_keys: Vec<&String> = dumped["requirements"][0].as_object().unwrap().keys().collect();
        assert_eq!(
            req_keys,
            ["id", "title", "description", "acceptance_criteria", "source"]
        );
        assert_eq!(dumped["requirements"][0]["acceptance_criteria"], json!([]));
        assert_eq!(dumped["requirements"][0]["source"], "");
        assert_eq!(
            pycompat::compact(&dumped),
            r#"{"project_name":"Unnamed Project","summary":"","requirements":[{"id":"REQ-001","title":"Login","description":"Users log in","acceptance_criteria":[],"source":""}],"source_metadata":{}}"#
        );
    }

    #[test]
    fn test_missing_required_field_is_validation_error() {
        // A requirement without `description` fails validation (nested).
        let v = json!({"requirements": [{"id": "REQ-1", "title": "Only title"}]});
        let err = prd_validate(&v).unwrap_err();
        assert_eq!(err.class(), "ValidationError");
        assert!(err.message().contains("description"));

        // Top-level unknown fields alone validate fine (extras are ignored).
        assert!(prd_validate(&json!({"id": "x", "title": "y"})).is_ok());
    }

    #[test]
    fn test_non_string_rejected_not_coerced() {
        // pydantic v2 does not coerce ints into str fields.
        let v = json!({"requirements": [{"id": 7, "title": "t", "description": "d"}]});
        let err = prd_validate(&v).unwrap_err();
        assert_eq!(err.class(), "ValidationError");
        assert!(err.message().contains("valid string"));

        // None is not a valid list either.
        let v2 = json!({"requirements": [{"id": "a", "title": "t", "description": "d", "acceptance_criteria": Value::Null}]});
        assert_eq!(prd_validate(&v2).unwrap_err().class(), "ValidationError");

        // Nested requirement errors keep the index prefix.
        let v3 = json!({"requirements": [{"title": "t", "description": "d"}]});
        let err3 = prd_validate(&v3).unwrap_err();
        assert_eq!(err3.class(), "ValidationError");
        assert!(err3.message().contains("requirements.0"));

        // Non-object roots are model_type errors.
        assert_eq!(prd_validate(&json!([1, 2])).unwrap_err().class(), "ValidationError");
    }

    #[test]
    fn test_extra_keys_ignored_and_metadata_passthrough() {
        let v = json!({
            "project_name": "P",
            "summary": "S",
            "extra": "dropped",
            "requirements": [{"id": "1", "title": "t", "description": "d", "junk": true}],
            "source_metadata": {"version": "1", "url": "http://x/y"}
        });
        let dumped = prd_validate(&v).unwrap();
        assert!(dumped.get("extra").is_none());
        assert!(dumped["requirements"][0].get("junk").is_none());
        assert_eq!(dumped["source_metadata"]["version"], "1");
        // source_metadata key order is preserved from the input.
        let meta_keys: Vec<&String> = dumped["source_metadata"].as_object().unwrap().keys().collect();
        assert_eq!(meta_keys, ["version", "url"]);
    }

    #[test]
    fn test_pydantic_error_format_exact() {
        // byte-identical to pydantic 2.14.2 str(exc).
        let v = json!({"requirements": [{"id": 123}]});
        let err = prd_validate(&v).unwrap_err();
        assert_eq!(err.class(), "ValidationError");
        let expected = "3 validation errors for NormalizedPRD\n\
requirements.0.id\n  Input should be a valid string [type=string_type, input_value=123, input_type=int]\n    For further information visit https://errors.pydantic.dev/2.14/v/string_type\n\
requirements.0.title\n  Field required [type=missing, input_value={'id': 123}, input_type=dict]\n    For further information visit https://errors.pydantic.dev/2.14/v/missing\n\
requirements.0.description\n  Field required [type=missing, input_value={'id': 123}, input_type=dict]\n    For further information visit https://errors.pydantic.dev/2.14/v/missing";
        assert_eq!(err.message(), expected);

        let collapsed: String = err
            .message()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            collapsed,
            "3 validation errors for NormalizedPRD requirements.0.id Input should be a valid string [type=string_type, input_value=123, input_type=int] For further information visit https://errors.pydantic.dev/2.14/v/string_type requirements.0.title Field required [type=missing, input_value={'id': 123}, input_type=dict] For further information visit https://errors.pydantic.dev/2.14/v/missing requirements.0.description Field required [type=missing, input_value={'id': 123}, input_type=dict] For further information visit https://errors.pydantic.dev/2.14/v/missing"
        );
    }

    #[test]
    fn test_pydantic_input_repr_truncation_and_types() {
        // pydantic-core input_value truncation: repr > 52 chars becomes
        // repr[:25] + "..." + repr[-24:]; repr <= 52 chars passes through.
        let long = "z".repeat(400);
        let err = prd_validate(&json!({"source_metadata": long})).unwrap_err();
        let expected_head = format!("input_value='{}...{}'", "z".repeat(24), "z".repeat(23));
        assert!(err.message().contains(&expected_head), "{}", err.message());
        assert!(err.message().contains("input_type=str"));

        // A 50-char string repr (52 chars) is NOT truncated.
        let short = "z".repeat(50);
        let err2 = prd_validate(&json!({"source_metadata": short})).unwrap_err();
        assert!(err2.message().contains(&format!("input_value='{}'", "z".repeat(50))));
        assert!(!err2.message().contains("..."));

        // bool/float/None/dict/list input reprs and type names.
        let err3 = prd_validate(&json!({"requirements": [{"id": {"a": [1, "two"], "b": null, "c": true}, "title": "t", "description": 1.5}]})).unwrap_err();
        assert!(err3
            .message()
            .contains("input_value={'a': [1, 'two'], 'b': None, 'c': True}, input_type=dict"));
        assert!(err3.message().contains("input_value=1.5, input_type=float"));

        let err4 = prd_validate(&json!({"requirements": [{"id": true, "title": "t", "description": "d"}]})).unwrap_err();
        assert!(err4.message().contains("input_value=True, input_type=bool"));

        let err5 = prd_validate(&json!({"requirements": [{"id": "a", "title": "t", "description": "d", "acceptance_criteria": null}]})).unwrap_err();
        assert!(err5
            .message()
            .contains("requirements.0.acceptance_criteria\n  Input should be a valid list [type=list_type, input_value=None, input_type=NoneType]"));
    }

    #[test]
    fn test_file_roundtrip() {
        let dir = std::env::temp_dir().join("hercules_prd_test_roundtrip");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("prd.json");
        let v = json!({"project_name": "Demo", "requirements": [
            {"id": "REQ-001", "title": "T", "description": "D", "acceptance_criteria": ["a1"]}
        ]});
        prd_to_json(&v, path.to_str().unwrap()).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.starts_with("{\n  \"project_name\": \"Demo\","));
        let back = prd_from_json(path.to_str().unwrap()).unwrap();
        assert_eq!(pycompat::compact(&back), pycompat::compact(&prd_validate(&v).unwrap()));
        let _ = std::fs::remove_file(&path);

        // Missing file -> FileNotFoundError.
        let err = prd_from_json("/tmp/definitely_missing_prd_file.json").unwrap_err();
        assert_eq!(err.class(), "FileNotFoundError");
    }
}
