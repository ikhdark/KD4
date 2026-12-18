use codex_api::ResponseEvent;
use codex_protocol::models::ResponseItem;

use crate::output_text::has_assistant_output_text;

/// Nonempty decoded content observed by the turn consumer, not a provider token
/// timestamp. Tool headers and opaque compaction checkpoints are not content.
pub fn response_event_records_model_content(event: &ResponseEvent) -> bool {
    match event {
        ResponseEvent::OutputTextDelta(text)
        | ResponseEvent::ReasoningSummaryDelta { delta: text, .. }
        | ResponseEvent::ReasoningContentDelta { delta: text, .. }
        | ResponseEvent::ReasoningSummaryDone { text, .. }
        | ResponseEvent::ToolCallInputDelta { delta: text, .. } => !text.is_empty(),
        ResponseEvent::OutputItemAdded(item) => response_item_records_visible_output(item),
        ResponseEvent::OutputItemDone(item) => {
            response_item_records_visible_output(item)
                || match item {
                    ResponseItem::FunctionCall { arguments, .. } => !arguments.is_empty(),
                    ResponseItem::CustomToolCall { input, .. } => !input.is_empty(),
                    ResponseItem::ToolSearchCall { arguments, .. } => {
                        !arguments.is_null()
                            && arguments.as_str().is_none_or(|text| !text.is_empty())
                    }
                    _ => false,
                }
        }
        _ => false,
    }
}

pub fn response_event_records_model_output(event: &ResponseEvent) -> bool {
    match event {
        ResponseEvent::OutputItemDone(item) | ResponseEvent::OutputItemAdded(item) => {
            response_item_records_model_output(item)
        }
        ResponseEvent::OutputTextDelta(text)
        | ResponseEvent::ReasoningSummaryDelta { delta: text, .. }
        | ResponseEvent::ReasoningContentDelta { delta: text, .. }
        | ResponseEvent::ReasoningSummaryDone { text, .. }
        | ResponseEvent::ToolCallInputDelta { delta: text, .. } => !text.is_empty(),
        ResponseEvent::Created { .. }
        | ResponseEvent::ServerModel(_)
        | ResponseEvent::ModelVerifications(_)
        | ResponseEvent::TurnModerationMetadata(_)
        | ResponseEvent::SafetyBuffering(_)
        | ResponseEvent::ServerReasoningIncluded(_)
        | ResponseEvent::Completed { .. }
        | ResponseEvent::ReasoningSummaryPartAdded { .. }
        | ResponseEvent::RateLimits(_) => false,
    }
}

/// Records the point at which the model has produced an executable tool call
/// or begun a user-facing answer. Reasoning deltas and partial tool arguments
/// intentionally do not satisfy this milestone.
pub fn response_event_records_actionable_output(event: &ResponseEvent) -> bool {
    match event {
        ResponseEvent::OutputItemDone(item) => response_item_records_actionable_output(item),
        ResponseEvent::OutputTextDelta(text) => !text.is_empty(),
        ResponseEvent::OutputItemAdded(_)
        | ResponseEvent::ReasoningSummaryDelta { .. }
        | ResponseEvent::ReasoningContentDelta { .. }
        | ResponseEvent::ToolCallInputDelta { .. }
        | ResponseEvent::ReasoningSummaryDone { .. }
        | ResponseEvent::Created { .. }
        | ResponseEvent::ServerModel(_)
        | ResponseEvent::ModelVerifications(_)
        | ResponseEvent::TurnModerationMetadata(_)
        | ResponseEvent::SafetyBuffering(_)
        | ResponseEvent::ServerReasoningIncluded(_)
        | ResponseEvent::Completed { .. }
        | ResponseEvent::ReasoningSummaryPartAdded { .. }
        | ResponseEvent::RateLimits(_) => false,
    }
}

pub fn response_event_records_visible_output(event: &ResponseEvent) -> bool {
    match event {
        ResponseEvent::OutputItemDone(item) | ResponseEvent::OutputItemAdded(item) => {
            response_item_records_visible_output(item)
        }
        ResponseEvent::OutputTextDelta(text)
        | ResponseEvent::ReasoningSummaryDelta { delta: text, .. }
        | ResponseEvent::ReasoningContentDelta { delta: text, .. } => !text.is_empty(),
        ResponseEvent::Created { .. }
        | ResponseEvent::ServerModel(_)
        | ResponseEvent::ModelVerifications(_)
        | ResponseEvent::TurnModerationMetadata(_)
        | ResponseEvent::SafetyBuffering(_)
        | ResponseEvent::ServerReasoningIncluded(_)
        | ResponseEvent::ToolCallInputDelta { .. }
        | ResponseEvent::Completed { .. }
        | ResponseEvent::ReasoningSummaryDone { .. }
        | ResponseEvent::ReasoningSummaryPartAdded { .. }
        | ResponseEvent::RateLimits(_) => false,
    }
}

fn response_item_records_model_output(item: &ResponseItem) -> bool {
    response_item_records_visible_output(item)
        || matches!(
            item,
            ResponseItem::FunctionCall { .. }
                | ResponseItem::CustomToolCall { .. }
                | ResponseItem::ToolSearchCall { .. }
                | ResponseItem::ImageGenerationCall { .. }
                | ResponseItem::Compaction { .. }
        )
}

fn response_item_records_actionable_output(item: &ResponseItem) -> bool {
    match item {
        ResponseItem::FunctionCall { .. }
        | ResponseItem::CustomToolCall { .. }
        | ResponseItem::ImageGenerationCall { .. } => true,
        // Hosted web search and server-side tool search finish inside the provider and
        // give the client neither an executable call nor answer text (see ToolRouter).
        ResponseItem::ToolSearchCall { execution, .. } => execution == "client",
        ResponseItem::Message { .. } => {
            has_assistant_output_text(item)
        }
        _ => false,
    }
}

fn response_item_records_visible_output(item: &ResponseItem) -> bool {
    match item {
        ResponseItem::Message { .. } => {
            has_assistant_output_text(item)
        }
        ResponseItem::Reasoning {
            summary, content, ..
        } => {
            summary.iter().any(|entry| match entry {
                codex_protocol::models::ReasoningItemReasoningSummary::SummaryText { text } => {
                    !text.is_empty()
                }
            }) || content.as_ref().is_some_and(|entries| {
                entries.iter().any(|entry| match entry {
                    codex_protocol::models::ReasoningItemContent::ReasoningText { text }
                    | codex_protocol::models::ReasoningItemContent::Text { text } => {
                        !text.is_empty()
                    }
                })
            })
        }
        ResponseItem::AgentMessage { .. }
        | ResponseItem::FunctionCall { .. }
        | ResponseItem::CustomToolCall { .. }
        | ResponseItem::ToolSearchCall { .. }
        | ResponseItem::ImageGenerationCall { .. }
        | ResponseItem::Compaction { .. }
        | ResponseItem::CompactionTrigger { .. }
        | ResponseItem::ConfigurationUpdate { .. }
        | ResponseItem::AdditionalTools { .. }
        | ResponseItem::FunctionCallOutput { .. }
        | ResponseItem::CustomToolCallOutput { .. }
        | ResponseItem::ToolSearchOutput { .. }
        | ResponseItem::Other => false,
    }
}
