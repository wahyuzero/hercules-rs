#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/utils/cli_helper.py`.
//!
//! Upstream asks questions over the CLI via `asyncio`:
//! `async_input` schedules `input(prompt)` in the default executor and
//! `answer_questions_over_cli` awaits it per question. This port is a
//! synchronous, documented adaptation: the prompt is written to stdout and
//! flushed (exactly what Python `input()` does), then one line is read from
//! stdin per question. The returned mapping preserves question order
//! (Python dict insertion order → `serde_json::Map` with `preserve_order`).

use std::fmt;
use std::io::Write;

use serde_json::{Map, Value};

/// Error surface of the CLI helper. Upstream `input()` raises `EOFError`
/// at end of stream and `OSError` on I/O failure.
#[derive(Debug)]
pub enum CliHelperError {
    /// Python `EOFError` (stdin closed before an answer).
    Eof,
    /// Python `OSError` from stdout/stdin I/O.
    Io(std::io::Error),
}

impl fmt::Display for CliHelperError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CliHelperError::Eof => write!(f, "EOFError: reading a line"),
            CliHelperError::Io(e) => write!(f, "OSError: {}", e),
        }
    }
}

impl std::error::Error for CliHelperError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            CliHelperError::Io(e) => Some(e),
            CliHelperError::Eof => None,
        }
    }
}

impl From<std::io::Error> for CliHelperError {
    fn from(e: std::io::Error) -> Self {
        CliHelperError::Io(e)
    }
}

/// `async_input(prompt)` — synchronous adaptation: display `prompt`, wait for
/// one line of stdin (without the trailing newline). Returns `Eof` when the
/// stream is exhausted (upstream the Future raises `EOFError`).
pub fn input(prompt: &str) -> Result<String, CliHelperError> {
    let mut stdout = std::io::stdout();
    stdout.write_all(prompt.as_bytes())?;
    stdout.flush()?;
    let mut line = String::new();
    let n = std::io::stdin().read_line(&mut line)?;
    if n == 0 {
        return Err(CliHelperError::Eof);
    }
    while line.ends_with('\n') || line.ends_with('\r') {
        line.pop();
    }
    Ok(line)
}

/// `answer_questions_over_cli(questions)` — asks each question in order and
/// collects the answers into an insertion-ordered map
/// (`{question: answer}`).
pub fn answer_questions_over_cli(
    questions: &[String],
) -> Result<Map<String, Value>, CliHelperError> {
    let mut answers: Map<String, Value> = Map::new();
    crate::log_info!("*********************************");
    for question in questions {
        let answer = input(&format!("Question: {} : ", question))?;
        answers.insert(question.clone(), Value::from(answer));
    }
    crate::log_info!("*********************************");
    Ok(answers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eof_is_a_typed_error() {
        // `input` on a closed stdin is not directly testable portably, but the
        // error type contract is exercised here.
        let err = CliHelperError::Eof;
        assert_eq!(err.to_string(), "EOFError: reading a line");
    }

    #[test]
    fn io_error_maps_to_oserror_display() {
        let err = CliHelperError::Io(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "broken pipe",
        ));
        assert!(err.to_string().starts_with("OSError: "));
    }

    #[test]
    fn answer_keys_preserve_question_order() {
        let questions = vec!["a".to_string(), "b".to_string()];
        let mut answers = Map::new();
        for q in &questions {
            answers.insert(q.clone(), Value::from("ans"));
        }
        let keys: Vec<&String> = answers.keys().collect();
        assert_eq!(keys, vec!["a", "b"]);
    }
}
