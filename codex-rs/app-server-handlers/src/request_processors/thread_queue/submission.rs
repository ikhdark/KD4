//! Owns what counts as a valid queued prompt.

use codex_app_server_protocol_types::QueuedSubmission;

use super::super::JSONRPCErrorError;
use super::super::Result;
use super::super::V2UserInput;
use super::super::invalid_params;

pub(super) fn validate_queue_submission_id(id: &str) -> Result<(), JSONRPCErrorError> {
    if id.is_empty() {
        return Err(invalid_params("queued submission id must not be empty"));
    }
    Ok(())
}

pub(super) fn validate_queue_text_spans(input: &[V2UserInput]) -> Result<(), JSONRPCErrorError> {
    for (index, item) in input.iter().enumerate() {
        if let V2UserInput::Text { text, text_elements } = item
            && let Some(span) = text_elements.iter().position(|element| {
                let range = &element.byte_range;
                text.get(range.start..range.end).is_none()
            })
        {
            return Err(invalid_params(format!(
                "queued input[{index}].text_elements[{span}] must be an ordered UTF-8 byte range within text"
            )));
        }
    }
    Ok(())
}

// Keep legacy persisted input for retry identity, but never emit or render a
// broken marker. Dropping it preserves the literal text and other markers.
pub(super) fn retain_valid_text_spans(input: &mut [V2UserInput]) {
    for item in input {
        if let V2UserInput::Text { text, text_elements } = item {
            text_elements.retain(|element| {
                let range = &element.byte_range;
                text.get(range.start..range.end).is_some()
            });
        }
    }
}

pub(super) fn queue_response_submission(mut submission: QueuedSubmission) -> QueuedSubmission {
    retain_valid_text_spans(&mut submission.input);
    submission
}

pub(super) fn validate_queue_submission_content(input: &[V2UserInput]) -> Result<(), JSONRPCErrorError> {
    if input
        .iter()
        .all(|item| matches!(item, V2UserInput::Text { text, .. } if text.is_empty()))
    {
        return Err(invalid_params("queued input must contain content"));
    }
    Ok(())
}
