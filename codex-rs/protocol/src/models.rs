use std::io;
use std::sync::Arc;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde::ser::SerializeMap;
use serde::ser::Serializer;
use ts_rs::TS;

use crate::ResponseItemId;

mod input;
mod permission_profiles;
mod tool_output;

pub use input::{
    AgentMessageInputContent, ContentItem, DEFAULT_IMAGE_DETAIL, ImageDetail, ImageUrlKind,
    LocalImagePreparation, ResponseInputItem, VIEW_IMAGE_TOOL_NAME, classify_image_url,
    is_image_close_tag_text, is_image_open_tag_text, is_local_image_close_tag_text,
    is_local_image_open_tag_text, local_image_content_items_from_acquired_bytes,
    local_image_content_items_with_label_number, local_image_label_text,
    local_image_open_tag_text_with_path,
};
pub use permission_profiles::{
    ActivePermissionProfile, AdditionalPermissionProfile,
    BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS, BUILT_IN_PERMISSION_PROFILE_READ_ONLY,
    BUILT_IN_PERMISSION_PROFILE_WORKSPACE, FileSystemPermissions, LegacyReadWriteRoots,
    ManagedFileSystemPermissions, NetworkPermissions, PermissionProfile, SandboxEnforcement,
    SandboxPermissions,
};
pub use tool_output::{
    FunctionCallOutputBody, FunctionCallOutputContentItem, FunctionCallOutputPayload,
    function_call_output_content_items_to_text,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
/// Classifies assistant text as commentary, a partial answer, or a terminal answer.
///
/// Providers do not emit this consistently, so callers must treat `None` as
/// "phase unknown" and keep compatibility behavior for legacy models.
pub enum MessagePhase {
    /// Mid-turn assistant text (for example preamble/progress narration).
    ///
    /// Additional tool calls or assistant output may follow before turn
    /// completion.
    Commentary,
    /// Stable answer text that may be followed by more assistant output or tools.
    PartialAnswer,
    /// The assistant's terminal answer text for the current turn.
    FinalAnswer,
}

/// Internal Responses API passthrough metadata copied into underlying chat messages.
///
/// Responses API strongly types this payload. Do not modify it without first getting API
/// approval and making the corresponding Responses API change.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema, TS)]
pub struct InternalChatMessageMetadataPassthrough {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub turn_id: Option<String>,
}

impl InternalChatMessageMetadataPassthrough {
    pub(crate) fn set_turn_id_if_missing(metadata: &mut Option<Self>, turn_id: &str) {
        if turn_id.is_empty()
            || metadata
                .as_ref()
                .and_then(|metadata| metadata.turn_id.as_deref())
                .is_some_and(|turn_id| !turn_id.is_empty())
        {
            return;
        }
        metadata.get_or_insert_with(Self::default).turn_id = Some(turn_id.to_string());
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema, TS)]
pub struct ConfigurationReasoning {
    pub effort: crate::openai_models::ReasoningEffort,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResponseItem {
    #[schemars(skip)]
    #[ts(skip)]
    AdditionalTools {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<ResponseItemId>,
        role: String,
        tools: Arc<[serde_json::Value]>,
    },
    Message {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        id: Option<ResponseItemId>,
        role: String,
        content: Vec<ContentItem>,
        // Optional output-message phase (for example: "commentary", "final_answer").
        // Availability varies by provider/model, so downstream consumers must
        // preserve fallback behavior when this is absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        phase: Option<MessagePhase>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        internal_chat_message_metadata_passthrough: Option<InternalChatMessageMetadataPassthrough>,
    },
    AgentMessage {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        id: Option<ResponseItemId>,
        author: String,
        recipient: String,
        content: Vec<AgentMessageInputContent>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        internal_chat_message_metadata_passthrough: Option<InternalChatMessageMetadataPassthrough>,
    },
    Reasoning {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        id: Option<ResponseItemId>,
        summary: Vec<ReasoningItemReasoningSummary>,
        #[serde(default)]
        #[ts(optional = nullable)]
        content: Option<Vec<ReasoningItemContent>>,
        encrypted_content: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        internal_chat_message_metadata_passthrough: Option<InternalChatMessageMetadataPassthrough>,
    },
    FunctionCall {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        id: Option<ResponseItemId>,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        namespace: Option<String>,
        // The Responses API returns the function call arguments as a *string* that contains
        // JSON, not as an already‑parsed object. We keep it as a raw string here and let
        // Session::handle_function_call parse it into a Value.
        arguments: String,
        call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        internal_chat_message_metadata_passthrough: Option<InternalChatMessageMetadataPassthrough>,
    },
    ToolSearchCall {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        id: Option<ResponseItemId>,
        call_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        status: Option<String>,
        execution: String,
        arguments: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        internal_chat_message_metadata_passthrough: Option<InternalChatMessageMetadataPassthrough>,
    },
    // NOTE: The `output` field for `function_call_output` uses a dedicated payload type with
    // custom serialization. On the wire it is either:
    //   - a plain string (`content`)
    //   - an array of structured content items (`content_items`)
    // We keep this behavior centralized in `FunctionCallOutputPayload`.
    FunctionCallOutput {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        id: Option<ResponseItemId>,
        call_id: String,
        #[ts(as = "FunctionCallOutputBody")]
        #[schemars(with = "FunctionCallOutputBody")]
        output: FunctionCallOutputPayload,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        internal_chat_message_metadata_passthrough: Option<InternalChatMessageMetadataPassthrough>,
    },
    CustomToolCall {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        id: Option<ResponseItemId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        status: Option<String>,

        call_id: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        namespace: Option<String>,
        input: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        internal_chat_message_metadata_passthrough: Option<InternalChatMessageMetadataPassthrough>,
    },
    // `custom_tool_call_output.output` uses the same wire encoding as
    // `function_call_output.output` so freeform tools can return either plain
    // text or structured content items.
    CustomToolCallOutput {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        id: Option<ResponseItemId>,
        call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        name: Option<String>,
        #[ts(as = "FunctionCallOutputBody")]
        #[schemars(with = "FunctionCallOutputBody")]
        output: FunctionCallOutputPayload,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        internal_chat_message_metadata_passthrough: Option<InternalChatMessageMetadataPassthrough>,
    },
    ToolSearchOutput {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        id: Option<ResponseItemId>,
        call_id: Option<String>,
        status: String,
        execution: String,
        tools: Vec<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        omitted_result_count: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        internal_chat_message_metadata_passthrough: Option<InternalChatMessageMetadataPassthrough>,
    },
    // Emitted by the Responses API when the agent triggers image generation.
    // Example payload:
    // {
    //   "id":"ig_123",
    //   "type":"image_generation_call",
    //   "status":"completed",
    //   "revised_prompt":"A gray tabby cat hugging an otter...",
    //   "result":"..."
    // }
    ImageGenerationCall {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        id: Option<ResponseItemId>,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        revised_prompt: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        result: Option<Arc<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        error: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        internal_chat_message_metadata_passthrough: Option<InternalChatMessageMetadataPassthrough>,
    },
    Compaction {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        id: Option<ResponseItemId>,
        encrypted_content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        internal_chat_message_metadata_passthrough: Option<InternalChatMessageMetadataPassthrough>,
    },
    /// A positional input control, authored by the harness after accepted input.
    ConfigurationUpdate {
        reasoning: ConfigurationReasoning,
    },
    // Compaction triggers are request controls, not durable response items.
    CompactionTrigger {},
    #[serde(other)]
    Other,
}

impl ResponseItem {
    /// Returns whether this item is an ordinary user-role message.
    pub fn is_user_message(&self) -> bool {
        matches!(self, Self::Message { role, .. } if role == "user")
    }

    /// Returns the Responses API item ID, if present.
    pub fn id(&self) -> Option<&ResponseItemId> {
        match self {
            Self::AdditionalTools { id, .. }
            | Self::Message { id, .. }
            | Self::AgentMessage { id, .. }
            | Self::FunctionCall { id, .. }
            | Self::ToolSearchCall { id, .. }
            | Self::FunctionCallOutput { id, .. }
            | Self::CustomToolCall { id, .. }
            | Self::CustomToolCallOutput { id, .. }
            | Self::ToolSearchOutput { id, .. }
            | Self::Reasoning { id, .. }
            | Self::ImageGenerationCall { id, .. }
            | Self::Compaction { id, .. } => id.as_ref(),
            Self::ConfigurationUpdate { .. } | Self::CompactionTrigger { .. } | Self::Other => None,
        }
    }

    /// Sets or clears the Responses API item ID for variants that carry one.
    pub fn set_id(&mut self, new_id: Option<ResponseItemId>) {
        match self {
            Self::AdditionalTools { id, .. }
            | Self::Message { id, .. }
            | Self::AgentMessage { id, .. }
            | Self::FunctionCall { id, .. }
            | Self::ToolSearchCall { id, .. }
            | Self::FunctionCallOutput { id, .. }
            | Self::CustomToolCall { id, .. }
            | Self::CustomToolCallOutput { id, .. }
            | Self::ToolSearchOutput { id, .. }
            | Self::Reasoning { id, .. }
            | Self::ImageGenerationCall { id, .. }
            | Self::Compaction { id, .. } => *id = new_id,
            Self::ConfigurationUpdate { .. } | Self::CompactionTrigger { .. } | Self::Other => {}
        }
    }

    /// Returns the Responses API item ID prefix for variants that carry an ID.
    pub fn id_prefix(&self) -> Option<&'static str> {
        match self {
            Self::AdditionalTools { .. } => Some("at"),
            Self::Message { .. } => Some("msg"),
            Self::AgentMessage { .. } => Some("amsg"),
            Self::Reasoning { .. } => Some("rs"),
            Self::FunctionCall { .. } => Some("fc"),
            Self::ToolSearchCall { .. } => Some("tsc"),
            Self::FunctionCallOutput { .. } => Some("fco"),
            Self::CustomToolCall { .. } => Some("ctc"),
            Self::CustomToolCallOutput { .. } => Some("ctco"),
            Self::ToolSearchOutput { .. } => Some("tso"),
            Self::ImageGenerationCall { .. } => Some("ig"),
            Self::Compaction { .. } => Some("cmp"),
            Self::ConfigurationUpdate { .. } | Self::CompactionTrigger { .. } | Self::Other => None,
        }
    }

    /// Returns the non-empty turn ID stamped onto this item, if present.
    pub fn turn_id(&self) -> Option<&str> {
        self.internal_chat_message_metadata_passthrough()
            .and_then(|metadata| metadata.turn_id.as_deref())
            .filter(|turn_id| !turn_id.is_empty())
    }

    /// Stamps the item with `turn_id` unless it already has a non-empty turn ID.
    pub fn set_turn_id_if_missing(&mut self, turn_id: &str) {
        let Some(metadata) = self.internal_chat_message_metadata_passthrough_mut() else {
            return;
        };
        InternalChatMessageMetadataPassthrough::set_turn_id_if_missing(metadata, turn_id);
    }

    /// Removes internal chat message metadata passthrough before sending to a provider that does
    /// not accept it.
    pub fn clear_internal_chat_message_metadata_passthrough(&mut self) {
        if let Some(metadata) = self.internal_chat_message_metadata_passthrough_mut() {
            *metadata = None;
        }
    }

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
        if self.internal_chat_message_metadata_passthrough().is_none() {
            return ProviderItem(self).serialize(serializer);
        }
        macro_rules! serialize_item {
            ($tag:literal, $($field:ident $(if $include:expr)?),* $(,)?) => {{
                let mut item = serializer.serialize_map(None)?;
                item.serialize_entry("type", $tag)?;
                $(
                    if true $(&& ($include))? {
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
                internal_chat_message_metadata_passthrough: _,
            } => serialize_item!(
                "reasoning", id if id.is_some(), summary,
                content if !omit_provider_content(content), encrypted_content,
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

    pub fn internal_chat_message_metadata_passthrough(
        &self,
    ) -> Option<&InternalChatMessageMetadataPassthrough> {
        match self {
            Self::Message {
                internal_chat_message_metadata_passthrough: metadata,
                ..
            }
            | Self::AgentMessage {
                internal_chat_message_metadata_passthrough: metadata,
                ..
            }
            | Self::Reasoning {
                internal_chat_message_metadata_passthrough: metadata,
                ..
            }
            | Self::FunctionCall {
                internal_chat_message_metadata_passthrough: metadata,
                ..
            }
            | Self::ToolSearchCall {
                internal_chat_message_metadata_passthrough: metadata,
                ..
            }
            | Self::FunctionCallOutput {
                internal_chat_message_metadata_passthrough: metadata,
                ..
            }
            | Self::CustomToolCall {
                internal_chat_message_metadata_passthrough: metadata,
                ..
            }
            | Self::CustomToolCallOutput {
                internal_chat_message_metadata_passthrough: metadata,
                ..
            }
            | Self::ToolSearchOutput {
                internal_chat_message_metadata_passthrough: metadata,
                ..
            }
            | Self::ImageGenerationCall {
                internal_chat_message_metadata_passthrough: metadata,
                ..
            }
            | Self::Compaction {
                internal_chat_message_metadata_passthrough: metadata,
                ..
            } => metadata.as_ref(),
            Self::ConfigurationUpdate { .. }
            | Self::CompactionTrigger { .. }
            | Self::AdditionalTools { .. }
            | Self::Other => None,
        }
    }

    fn internal_chat_message_metadata_passthrough_mut(
        &mut self,
    ) -> Option<&mut Option<InternalChatMessageMetadataPassthrough>> {
        match self {
            Self::Message {
                internal_chat_message_metadata_passthrough: metadata,
                ..
            }
            | Self::AgentMessage {
                internal_chat_message_metadata_passthrough: metadata,
                ..
            }
            | Self::Reasoning {
                internal_chat_message_metadata_passthrough: metadata,
                ..
            }
            | Self::FunctionCall {
                internal_chat_message_metadata_passthrough: metadata,
                ..
            }
            | Self::ToolSearchCall {
                internal_chat_message_metadata_passthrough: metadata,
                ..
            }
            | Self::FunctionCallOutput {
                internal_chat_message_metadata_passthrough: metadata,
                ..
            }
            | Self::CustomToolCall {
                internal_chat_message_metadata_passthrough: metadata,
                ..
            }
            | Self::CustomToolCallOutput {
                internal_chat_message_metadata_passthrough: metadata,
                ..
            }
            | Self::ToolSearchOutput {
                internal_chat_message_metadata_passthrough: metadata,
                ..
            }
            | Self::ImageGenerationCall {
                internal_chat_message_metadata_passthrough: metadata,
                ..
            }
            | Self::Compaction {
                internal_chat_message_metadata_passthrough: metadata,
                ..
            } => Some(metadata),
            Self::ConfigurationUpdate { .. }
            | Self::CompactionTrigger { .. }
            | Self::AdditionalTools { .. }
            | Self::Other => None,
        }
    }
}

pub use crate::default_instructions::BASE_INSTRUCTIONS_DEFAULT;
pub use crate::default_instructions::default_base_instructions;
pub use crate::default_instructions::default_base_instructions_shared;
pub use crate::default_instructions::default_base_policy_shared;
pub use crate::default_instructions::embedded_base_policy_if_not_overridden;

/// Base instructions for the model in a thread. Corresponds to the `instructions` field in the ResponsesAPI.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema, TS)]
#[serde(rename = "base_instructions", rename_all = "snake_case")]
pub struct BaseInstructions {
    pub text: String,
}

impl Default for BaseInstructions {
    fn default() -> Self {
        Self {
            text: default_base_instructions(),
        }
    }
}

const MAX_RENDERED_PREFIXES: usize = 100;
const MAX_SCANNED_PREFIXES: usize = 4 * MAX_RENDERED_PREFIXES;
const MAX_ALLOW_PREFIX_TEXT_BYTES: usize = 5000;
const TRUNCATED_MARKER: &str = "...\n[Some commands were truncated]";

pub fn format_allow_prefixes(prefixes: Vec<Vec<String>>) -> Option<String> {
    let mut prefixes: Vec<_> = prefixes
        .into_iter()
        .map(|prefix| {
            let bytes = prefix.iter().map(String::len).sum::<usize>();
            (prefix.len(), bytes, prefix)
        })
        .collect();
    prefixes.sort_unstable();
    prefixes.dedup();

    let (mut output, truncated) = render_allow_prefixes(&prefixes, MAX_ALLOW_PREFIX_TEXT_BYTES);
    if truncated {
        let prefix_budget = MAX_ALLOW_PREFIX_TEXT_BYTES - TRUNCATED_MARKER.len() - 1;
        if output.len() > prefix_budget {
            // Reserving space for the marker can make a previously fitting
            // entry too large. Reconsider later candidates in that case.
            (output, _) = render_allow_prefixes(&prefixes, prefix_budget);
        }
        if !output.is_empty() {
            output.push(b'\n');
        }
        output.extend_from_slice(TRUNCATED_MARKER.as_bytes());
    }
    String::from_utf8(output).ok()
}

fn render_allow_prefixes(
    prefixes: &[(usize, usize, Vec<String>)],
    byte_budget: usize,
) -> (Vec<u8>, bool) {
    let mut output = Vec::new();
    let mut rendered = 0;
    let mut truncated = prefixes.len() > MAX_RENDERED_PREFIXES;
    for (_, raw_bytes, prefix) in prefixes.iter().take(MAX_SCANNED_PREFIXES) {
        let start = output.len();
        // Include quotes, separators, brackets and list prefix before touching
        // any argument. Escaping can expand this lower bound.
        let separator = usize::from(!output.is_empty());
        let minimum = raw_bytes
            .saturating_add(prefix.len().saturating_mul(2))
            .saturating_add(prefix.len().saturating_sub(1).saturating_mul(2))
            .saturating_add(4 + separator);
        if minimum > byte_budget - start {
            truncated = true;
            continue;
        }
        if separator != 0 {
            output.push(b'\n');
        }
        if write_command_prefix(&mut PrefixDisplayWriter(&mut output, byte_budget), prefix).is_err()
        {
            output.truncate(start);
            truncated = true;
            continue;
        }
        rendered += 1;
        if rendered == MAX_RENDERED_PREFIXES {
            break;
        }
    }

    (output, truncated)
}

struct PrefixDisplayWriter<'a>(&'a mut Vec<u8>, usize);

impl io::Write for PrefixDisplayWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() > self.1 - self.0.len() {
            return Err(io::Error::other("approved prefix display limit exceeded"));
        }
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn write_command_prefix(mut out: impl io::Write, prefix: &[String]) -> io::Result<()> {
    out.write_all(b"- [")?;
    for (index, token) in prefix.iter().enumerate() {
        if index != 0 {
            out.write_all(b", ")?;
        }
        serde_json::to_writer(&mut out, token).map_err(io::Error::other)?;
    }
    out.write_all(b"]")
}

/// Provider-only projection. Keep legacy text-only reasoning out of model
/// requests while retaining the accepted items for local history and replay.
pub struct ProviderItem<'a>(pub &'a ResponseItem);

impl Serialize for ProviderItem<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let ResponseItem::Reasoning { id, summary, content, encrypted_content,
            internal_chat_message_metadata_passthrough } = self.0
            && omit_provider_content(content)
        {
            let mut item = serializer.serialize_map(None)?;
            item.serialize_entry("type", "reasoning")?;
            if id.is_some() {
                item.serialize_entry("id", id)?;
            }
            item.serialize_entry("summary", summary)?;
            item.serialize_entry("encrypted_content", encrypted_content)?;
            if internal_chat_message_metadata_passthrough.is_some() {
                item.serialize_entry("internal_chat_message_metadata_passthrough", internal_chat_message_metadata_passthrough)?;
            }
            return item.end();
        }
        self.0.serialize(serializer)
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ReasoningItemReasoningSummary {
    SummaryText { text: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ReasoningItemContent {
    ReasoningText { text: String },
    Text { text: String },
}

#[derive(Serialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct SearchToolCallParams {
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub limit: Option<usize>,
}

impl<'de> Deserialize<'de> for SearchToolCallParams {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Params {
            query: String,
            #[serde(default)]
            limit: Option<usize>,
        }
        let params = Params::deserialize(deserializer).map_err(|error| {
            serde::de::Error::custom(format!(
                "{error}. tool_search accepts only query and limit; to restrict a provider, put source:<canonical namespace> in query."
            ))
        })?;
        Ok(Self {
            query: params.query,
            limit: params.limit,
        })
    }
}

// (Moved event mapping logic into codex-core to avoid coupling protocol to UI-facing events.)
