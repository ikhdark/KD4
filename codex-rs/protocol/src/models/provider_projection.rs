//! Serializes a response item as the provider should see it.

use serde::Serialize;
use serde::ser::SerializeMap;
use serde::ser::Serializer;

use super::ReasoningItemContent;
use super::ResponseItem;

impl ResponseItem {
    /// Serialize the same provider bytes as a metadata-cleared clone, borrowing the
    /// model-visible fields. Keep field order and omission rules aligned with
    /// `ResponseItem` because prepared-history fingerprints include those bytes.
    pub fn serialize_without_internal_chat_message_metadata_passthrough<S>(
        &self,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.serialize_for_provider(serializer, /*include_metadata*/ false)
    }

    fn serialize_for_provider<S: Serializer>(
        &self,
        serializer: S,
        include_metadata: bool,
    ) -> Result<S::Ok, S::Error> {
        let omit_metadata =
            !include_metadata && self.internal_chat_message_metadata_passthrough().is_some();
        let omit_content =
            matches!(self, Self::Reasoning { content, .. } if omit_provider_content(content));
        if !omit_metadata && !omit_content {
            return self.serialize(serializer);
        }

        macro_rules! serialize_item {
            ($tag:literal, $($field:ident $(if $include:expr)?),* $(,)?) => {{
                let mut item = serializer.serialize_map(None)?;
                item.serialize_entry("type", $tag)?;
                $(
                    $(if $include)? {
                        item.serialize_entry(stringify!($field), $field)?;
                    }
                )*
                item.end()
            }};
        }
        // Explicit field patterns make additions to metadata-bearing variants
        // require updating this normalized representation as well.
        match self {
            Self::Message { id, role, content, phase,
                internal_chat_message_metadata_passthrough: _,
            } => serialize_item!(
                "message", id if id.is_some(), role, content, phase if phase.is_some(),
            ),
            Self::AgentMessage { id, author, recipient, content,
                internal_chat_message_metadata_passthrough: _,
            } => serialize_item!(
                "agent_message", id if id.is_some(), author, recipient, content,
            ),
            Self::Reasoning { id, summary, content, encrypted_content,
                internal_chat_message_metadata_passthrough,
            } => serialize_item!(
                "reasoning", id if id.is_some(), summary,
                content if !omit_content, encrypted_content,
                internal_chat_message_metadata_passthrough
                    if include_metadata && internal_chat_message_metadata_passthrough.is_some(),
            ),
            Self::FunctionCall { id, name, namespace, arguments, call_id,
                internal_chat_message_metadata_passthrough: _,
            } => serialize_item!(
                "function_call", id if id.is_some(), name, namespace if namespace.is_some(),
                arguments, call_id,
            ),
            Self::ToolSearchCall { id, call_id, status, execution, arguments,
                internal_chat_message_metadata_passthrough: _,
            } => serialize_item!(
                "tool_search_call", id if id.is_some(), call_id,
                status if status.is_some(), execution, arguments,
            ),
            Self::FunctionCallOutput { id, call_id, output,
                internal_chat_message_metadata_passthrough: _,
            } => serialize_item!(
                "function_call_output", id if id.is_some(), call_id, output,
            ),
            Self::CustomToolCall { id, status, call_id, name, namespace, input,
                internal_chat_message_metadata_passthrough: _,
            } => serialize_item!(
                "custom_tool_call", id if id.is_some(), status if status.is_some(),
                call_id, name, namespace if namespace.is_some(), input,
            ),
            Self::CustomToolCallOutput { id, call_id, name, output,
                internal_chat_message_metadata_passthrough: _,
            } => serialize_item!(
                "custom_tool_call_output", id if id.is_some(), call_id,
                name if name.is_some(), output,
            ),
            Self::ToolSearchOutput {
                id, call_id, status, execution, tools, omitted_result_count,
                internal_chat_message_metadata_passthrough: _,
            } => serialize_item!(
                "tool_search_output", id if id.is_some(), call_id, status,
                execution, tools, omitted_result_count if omitted_result_count.is_some(),
            ),
            Self::ImageGenerationCall { id, status, revised_prompt, result, error,
                internal_chat_message_metadata_passthrough: _,
            } => serialize_item!(
                "image_generation_call", id if id.is_some(), status,
                revised_prompt if revised_prompt.is_some(), result if result.is_some(),
                error if error.is_some(),
            ),
            Self::Compaction { id, encrypted_content,
                internal_chat_message_metadata_passthrough: _,
            } => serialize_item!(
                "compaction", id if id.is_some(), encrypted_content,
            ),
            Self::ConfigurationUpdate { .. }
            | Self::AdditionalTools { .. }
            | Self::CompactionTrigger { .. }
            | Self::Other => self.serialize(serializer),
        }
    }
}

/// Provider-only projection. Keep legacy text-only reasoning out of model
/// requests while retaining the accepted items for local history and replay.
pub struct ProviderItem<'a>(pub &'a ResponseItem);

impl Serialize for ProviderItem<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize_for_provider(serializer, /*include_metadata*/ true)
    }
}

fn omit_provider_content(content: &Option<Vec<ReasoningItemContent>>) -> bool {
    match content {
        Some(content) => !content
            .iter()
            .any(|c| matches!(c, ReasoningItemContent::ReasoningText { .. })),
        None => false,
    }
}
