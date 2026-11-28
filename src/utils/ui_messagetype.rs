#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/utils/ui_messagetype.py`.
//!
//! UI message type enum — 1:1 with the upstream values (the discriminants are
//! the wire strings, note `DONE = "transaction_done"`).

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MessageType {
    Plan,
    Step,
    Action,
    Answer,
    Question,
    Info,
    Final,
    Done,
    Error,
    MaxTurnsReached,
}

impl MessageType {
    /// The upstream `.value` string.
    pub fn value(self) -> &'static str {
        match self {
            MessageType::Plan => "plan",
            MessageType::Step => "step",
            MessageType::Action => "action",
            MessageType::Answer => "answer",
            MessageType::Question => "question",
            MessageType::Info => "info",
            MessageType::Final => "final",
            MessageType::Done => "transaction_done",
            MessageType::Error => "error",
            MessageType::MaxTurnsReached => "max_turns_reached",
        }
    }

    /// All variants in upstream declaration order.
    pub fn all() -> &'static [MessageType] {
        &[
            MessageType::Plan,
            MessageType::Step,
            MessageType::Action,
            MessageType::Answer,
            MessageType::Question,
            MessageType::Info,
            MessageType::Final,
            MessageType::Done,
            MessageType::Error,
            MessageType::MaxTurnsReached,
        ]
    }
}

impl fmt::Display for MessageType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.value())
    }
}

/// Python-style `MessageType(value)` lookup; unknown values return `None`
/// (upstream raises `ValueError` — callers convert to `Err`).
pub fn from_value(v: &str) -> Option<MessageType> {
    MessageType::all()
        .iter()
        .copied()
        .find(|m| m.value() == v)
}
