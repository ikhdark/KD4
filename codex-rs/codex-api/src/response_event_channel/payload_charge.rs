//! Owns the logical byte charge of a response event.

use std::io::Write;

use serde::Serialize;

use crate::ResponseEvent;

pub(super) fn payload_bytes<E>(event: &Result<ResponseEvent, E>) -> usize {
    event
        .as_ref()
        .map_or(0, ResponseEvent::queued_payload_bytes)
}

// Count encoded payload without allocating another copy of large output items.
// JSON escaping/envelopes conservatively charge more than their string contents.
fn encoded_bytes(value: &impl Serialize) -> usize {
    struct Counter(usize);
    impl Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Counter(0);
    if serde_json::to_writer(&mut count, value).is_err() {
        return usize::MAX;
    }
    count.0
}

impl ResponseEvent {
    /// Logical queued payload, not allocation capacity or process memory.
    pub fn queued_payload_bytes(&self) -> usize {
        match self {
            Self::OutputTextDelta(text) | Self::ServerModel(text) => text.len(),
            Self::ToolCallInputDelta {
                item_id,
                call_id,
                delta,
            } => item_id
                .len()
                .saturating_add(call_id.as_ref().map_or(0, String::len))
                .saturating_add(delta.len()),
            Self::ReasoningSummaryDelta { delta, .. }
            | Self::ReasoningContentDelta { delta, .. } => delta.len(),
            Self::ReasoningSummaryDone { item_id, text, .. } => {
                item_id.len().saturating_add(text.len())
            }
            Self::OutputItemAdded(item) | Self::OutputItemDone(item) => {
                response_item_payload_bytes(item)
            }
            Self::Completed {
                response_id,
                token_usage,
                ..
            } => response_id.len().saturating_add(encoded_bytes(token_usage)),
            Self::ModelVerifications(value) => encoded_bytes(value),
            Self::TurnModerationMetadata(value) => encoded_bytes(value),
            Self::RateLimits(value) => encoded_bytes(value),
            Self::SafetyBuffering(value) => value
                .use_cases
                .iter()
                .chain(&value.reasons)
                .map(String::len)
                .chain(value.faster_model.iter().map(String::len))
                .fold(0_usize, usize::saturating_add),
            Self::Created { response_id } => response_id.as_ref().map_or(0, String::len),
            Self::ServerReasoningIncluded(_)
            | Self::ReasoningSummaryPartAdded { .. } => 0,
        }
    }
}

/// Serialized logical charge plus otherwise-hidden retained reasoning content.
pub fn response_item_payload_bytes(item: &codex_protocol::models::ResponseItem) -> usize {
    let retained_content = match item {
        codex_protocol::models::ResponseItem::Reasoning { content: Some(parts), .. }
            if !parts.iter().any(|part| matches!(part,
                codex_protocol::models::ReasoningItemContent::ReasoningText { .. })) => encoded_bytes(parts),
        _ => 0,
    };
    encoded_bytes(item).saturating_add(retained_content)
}
