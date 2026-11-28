#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/utils/test_builder.py` (guided test builder).
//!
//! Documented adaptations:
//! - Upstream is async and calls `await llm.ainvoke(prompt)` (LangChain).
//!   Here the LLM is a synchronous `GherkinLlm` trait; the adapter resolves
//!   `result.content` upstream-style by returning the text directly.
//! - `input()` is implemented as a synchronous stdin read with the prompt
//!   flushed to stdout (same visible behavior as Python's `input`).
//! - Upstream `exit()` on the quit choice raises `SystemExit`; this port
//!   returns `GuidedModeOutcome::Quit` so callers decide process exit.
//! - `tempfile.NamedTemporaryFile` is reimplemented mkstemp-style
//!   (`O_EXCL` create loop with a random suffix in the platform temp dir).
//! - The gherkin prompt builder is exposed as `build_gherkin_prompt` (the
//!   deterministic part of upstream `generate_gherkin`).

use std::collections::hash_map::RandomState;
use std::fmt;
use std::hash::{BuildHasher, Hasher};
use std::io::{Read, Write};

use serde_json::{Map, Value};

/// Error type for the test-builder module. Upstream surfaces `OSError`
/// (file I/O), `EOFError` (stdin EOF) and LLM failures; LLM errors are
/// transport-dependent and arrive as strings here.
#[derive(Debug)]
pub enum TestBuilderError {
    /// Python `OSError` from file operations.
    Io(std::io::Error),
    /// Python `EOFError` from `input()` at end of stream.
    Eof,
    /// LLM invocation failure (upstream: whatever `llm.ainvoke` raises).
    Llm(String),
    /// UnicodeDecodeError analog when re-reading the edited feature file.
    UnicodeDecode(std::str::Utf8Error),
}

impl fmt::Display for TestBuilderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TestBuilderError::Io(e) => write!(f, "OSError: {}", e),
            TestBuilderError::Eof => write!(f, "EOFError: reading from stdin"),
            TestBuilderError::Llm(msg) => write!(f, "LlmError: {}", msg),
            TestBuilderError::UnicodeDecode(e) => write!(f, "UnicodeDecodeError: {}", e),
        }
    }
}

impl std::error::Error for TestBuilderError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            TestBuilderError::Io(e) => Some(e),
            TestBuilderError::UnicodeDecode(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for TestBuilderError {
    fn from(e: std::io::Error) -> Self {
        TestBuilderError::Io(e)
    }
}

/// The LLM dependency of `generate_gherkin`, abstracted synchronously.
/// Implementations must return the assistant text (upstream
/// `result.content if hasattr(result, "content") else str(result)`).
pub trait GherkinLlm {
    fn ainvoke(&self, prompt: &str) -> Result<String, TestBuilderError>;
}

/// Outcome of `run_guided_mode`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuidedModeOutcome {
    /// A `.feature` file path ready to run (upstream `return feature_path`).
    FeaturePath(String),
    /// The user quit (upstream `exit()` → `SystemExit`).
    Quit,
}

/// `collect_requirements(test_description=None)` — returns
/// `{"description": ...}`; without a description it shows the banner and
/// reads the description from stdin.
pub fn collect_requirements(
    test_description: Option<&str>,
) -> Result<Map<String, Value>, TestBuilderError> {
    match test_description {
        Some(desc) => {
            let mut m = Map::new();
            m.insert("description".to_string(), Value::from(desc));
            Ok(m)
        }
        None => {
            println!("\nTestZeus Guided Builder\n");
            let answer = py_input("Describe your test parameters: ")?;
            let mut m = Map::new();
            m.insert("description".to_string(), Value::from(answer));
            Ok(m)
        }
    }
}

/// Build the prompt for `generate_gherkin`, interpolating `requirements`
/// using Python `str()` conversion semantics.
pub fn build_gherkin_prompt(requirements: &Map<String, Value>) -> String {
    let input_value: Value = match requirements.get("description") {
        Some(v) => v.clone(),
        None => Value::Object(requirements.clone()),
    };
    format!(
        "\n    Convert the following into a clean Gherkin feature file.\n    Rules:\n    - 1 Feature only\n    - 1 Scenario only\n    - Use Given / When / Then properly\n    - Do NOT hallucinate data or steps\n    - Keep it minimal and deterministic\n    INPUT:\n    {}\n    OUTPUT:\n    ONLY a valid .feature file\n    ",
        crate::intelligence::pycompat::py_str(&input_value)
    )
}

/// Upstream `generate_gherkin(requirements, llm)`.
pub fn generate_gherkin(
    requirements: &Map<String, Value>,
    llm: &dyn GherkinLlm,
) -> Result<String, TestBuilderError> {
    let prompt = build_gherkin_prompt(requirements);
    llm.ainvoke(&prompt)
}

/// `save_temp_feature(feature)` — write the feature text to a new temp file
/// with a `.feature` suffix and return its path (mkstemp-style `O_EXCL` loop).
pub fn save_temp_feature(feature: &str) -> Result<String, TestBuilderError> {
    let dir = std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
    let dir = if dir.is_empty() { "/tmp".to_string() } else { dir };
    for _ in 0..100 {
        // Random 8-char suffix like Python's tempfile (`tmpXXXXXXXX`).
        let rnd = random_u64();
        let suffix: String = (0..8)
            .map(|i| {
                let nib = ((rnd >> (i * 4)) & 0xF) as usize;
                b"abcdefghijklmnopqrstuvwxyz0123456789"[nib] as char
            })
            .collect();
        let path = format!("{}/tmp{}.feature", dir.trim_end_matches('/'), suffix);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut f) => {
                f.write_all(feature.as_bytes())?;
                // mode="w" text mode; content flushed on close by Drop.
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(TestBuilderError::Io(e)),
        }
    }
    Err(TestBuilderError::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "no unique temporary feature file could be created",
    )))
}

/// `run_guided_mode(llm, test_description=None)`.
pub fn run_guided_mode(
    llm: &dyn GherkinLlm,
    test_description: Option<&str>,
) -> Result<GuidedModeOutcome, TestBuilderError> {
    let req = collect_requirements(test_description)?;
    println!("\nGenerating feature...\n");
    let mut feature = generate_gherkin(&req, llm)?;
    let feature_path = save_temp_feature(&feature)?;
    println!("\n{}", "=".repeat(50));
    println!("{}", feature);
    println!("{}", "=".repeat(50));
    if test_description.is_some() {
        println!("\nRunning generated test...\n");
        return Ok(GuidedModeOutcome::FeaturePath(feature_path));
    }
    loop {
        let choice = py_input("\n[r]un  [e]dit  [g]enerate again  [q]uit: ")?
            .to_lowercase();
        if choice == "r" {
            return Ok(GuidedModeOutcome::FeaturePath(feature_path));
        } else if choice == "e" {
            let editor = std::env::var("EDITOR").unwrap_or_else(|_| "nano".to_string());
            let status = std::process::Command::new(&editor).arg(&feature_path).status()?;
            let _ = status;
            let mut f = std::fs::File::open(&feature_path)?;
            let mut bytes = Vec::new();
            f.read_to_end(&mut bytes)?;
            feature = String::from_utf8(bytes)
                .map_err(|e| TestBuilderError::UnicodeDecode(e.utf8_error()))?;
            println!("\n{}", "=".repeat(50));
            println!("{}", feature);
            println!("{}", "=".repeat(50));
        } else if choice == "g" {
            feature = generate_gherkin(&req, llm)?;
            println!("\n{}", "=".repeat(50));
            println!("{}", feature);
            println!("{}", "=".repeat(50));
        } else if choice == "q" {
            // Upstream: exit() → SystemExit. Port returns a Quit outcome.
            return Ok(GuidedModeOutcome::Quit);
        } else {
            println!("Invalid choice");
        }
    }
}

/// Python `input(prompt)`: write the prompt to stdout, flush, read one line,
/// strip the trailing newline. EOF (no bytes read) is `EOFError`.
fn py_input(prompt: &str) -> Result<String, TestBuilderError> {
    let mut stdout = std::io::stdout();
    stdout.write_all(prompt.as_bytes())?;
    stdout.flush()?;
    let mut line = String::new();
    let n = std::io::stdin().read_line(&mut line)?;
    if n == 0 {
        return Err(TestBuilderError::Eof);
    }
    while line.ends_with('\n') || line.ends_with('\r') {
        line.pop();
    }
    Ok(line)
}

/// Best-effort random u64 for temp names (urandom with a hash-based fallback).
fn random_u64() -> u64 {
    use std::fs::File;
    let mut buf = [0u8; 8];
    if let Ok(mut f) = File::open("/dev/urandom") {
        if f.read_exact(&mut buf).is_ok() {
            return u64::from_le_bytes(buf);
        }
    }
    // Fallback: mix address-space randomness with time and pid.
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0),
    );
    hasher.write_u64(std::process::id() as u64);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct FixedLlm(&'static str);

    impl GherkinLlm for FixedLlm {
        fn ainvoke(&self, _prompt: &str) -> Result<String, TestBuilderError> {
            Ok(self.0.to_string())
        }
    }

    struct FailingLlm;

    impl GherkinLlm for FailingLlm {
        fn ainvoke(&self, _prompt: &str) -> Result<String, TestBuilderError> {
            Err(TestBuilderError::Llm("upstream 500".to_string()))
        }
    }

    #[test]
    fn collect_requirements_uses_description_when_given() {
        let req = collect_requirements(Some("test login flow")).unwrap();
        assert_eq!(req.get("description"), Some(&json!("test login flow")));
        assert_eq!(req.len(), 1);
    }

    #[test]
    fn gherkin_prompt_embeds_description() {
        let mut req = Map::new();
        req.insert("description".to_string(), json!("checkout works"));
        let prompt = build_gherkin_prompt(&req);
        assert!(prompt.starts_with('\n'));
        assert!(prompt.contains("Convert the following into a clean Gherkin feature file."));
        assert!(prompt.contains("checkout works"));
        assert!(prompt.ends_with("ONLY a valid .feature file\n    "));
    }

    #[test]
    fn gherkin_prompt_interpolates_description_raw() {
        // f-string str() semantics: a string description lands WITHOUT repr
        let mut req = Map::new();
        req.insert("description".to_string(), json!("Test login flow"));
        let prompt = build_gherkin_prompt(&req);
        assert!(prompt.contains("\n    Test login flow\n    OUTPUT:"));
        assert!(!prompt.contains("'Test login flow'"));
    }

    #[test]
    fn gherkin_prompt_falls_back_to_dict_repr() {
        // No "description" key → the whole dict is interpolated (Python str(dict)).
        let mut req = Map::new();
        req.insert("target".to_string(), json!("example.com"));
        let prompt = build_gherkin_prompt(&req);
        assert!(prompt.contains("{'target': 'example.com'}"));
    }

    #[test]
    fn generate_gherkin_returns_llm_content() {
        let mut req = Map::new();
        req.insert("description".to_string(), json!("d"));
        let feature = generate_gherkin(&req, &FixedLlm("Feature: ok")).unwrap();
        assert_eq!(feature, "Feature: ok");

        let err = generate_gherkin(&req, &FailingLlm).unwrap_err();
        assert!(matches!(err, TestBuilderError::Llm(_)));
        assert!(err.to_string().starts_with("LlmError: "));
    }

    #[test]
    fn save_temp_feature_creates_unique_files() {
        let p1 = save_temp_feature("Feature: a").unwrap();
        let p2 = save_temp_feature("Feature: b").unwrap();
        assert!(p1.ends_with(".feature"));
        assert_ne!(p1, p2);
        assert_eq!(std::fs::read_to_string(&p1).unwrap(), "Feature: a");
        assert_eq!(std::fs::read_to_string(&p2).unwrap(), "Feature: b");
        std::fs::remove_file(&p1).ok();
        std::fs::remove_file(&p2).ok();
    }
}
