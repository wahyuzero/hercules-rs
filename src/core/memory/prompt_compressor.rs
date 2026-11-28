#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/core/memory/prompt_compressor.py`.
//!
//! Upstream is a no-op placeholder: `add_text_compressor(agent)` receives a
//! LangGraph agent object and returns without touching anything ("Placeholder
//! for optionnal prompt compression"). The port keeps the same shape — the
//! agent parameter is dropped because there is nothing to attach it to and
//! the body never reads it.

/// Upstream `add_text_compressor(agent: Any) -> None` — intentional no-op.
pub fn add_text_compressor() {}

#[cfg(test)]
mod tests {
    #[test]
    fn placeholder_is_a_noop() {
        // Upstream docstring: "Placeholder for optionnal prompt compression".
        // Calling it must do nothing and return unit (upstream None).
        super::add_text_compressor();
    }
}
