//! Owns decoding a status tag from a tool receipt.

use serde_json::Value as JsonValue;

// Decode only actual wire strings. Missing, malformed and future statuses
// never establish an affirmative owner fact.
pub(super) fn receipt_status<'a, T: serde::Deserialize<'a>>(value: &'a JsonValue) -> Option<T> {
    value.as_str()?;
    T::deserialize(value).ok()
}

pub(super) fn no_effects(receipt: &JsonValue) -> bool {
    receipt_status(&receipt["effects"]) == Some(codex_protocol::tool_failure::ToolEffectsState::None)
}
