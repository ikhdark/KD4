//! Persisted typed rollout envelopes. These are disk-only; public API and
//! provider response shapes continue to use the existing enums.

use crate::ResponseItemId;
use crate::ThreadId;
use crate::items::CommandExecutionItem;
use crate::items::CommandExecutionOutputMetadata;
use crate::items::CommandExecutionStatus;
use crate::items::EnvironmentProvenance;
use crate::items::TurnItem;
use crate::models::FunctionCallOutputPayload;
use crate::models::InternalChatMessageMetadataPassthrough;
use crate::models::ReasoningItemContent;
use crate::models::ReasoningItemReasoningSummary;
use crate::models::ResponseItem;
use crate::parse_command::ParsedCommand;
use codex_utils_path_uri::PathUri;
use std::time::Duration;
use super::ExecCommandSource;
use serde::Deserialize;
use serde::de::Error as _;
use serde_json::Value;

use super::EventMsg;
use super::ItemCompletedEvent;
use super::RolloutItem;
use super::RolloutLine;
use super::SessionMetaLine;
use super::TYPED_ROLLOUT_FORMAT_VERSION;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Frame {
    format_version: u32,
    #[serde(rename = "type")]
    kind: String,
    timestamp: String,
    typed: Body,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Body {
    CommandCompleted(CommandCompleted),
    CustomToolCallOutput {
        id: Option<ResponseItemId>,
        call_id: String,
        name: Option<String>,
        output: FunctionCallOutputPayload,
        internal_chat_message_metadata_passthrough: Option<InternalChatMessageMetadataPassthrough>,
    },
    Reasoning {
        id: Option<ResponseItemId>,
        summary: Vec<ReasoningItemReasoningSummary>,
        content: Option<Vec<ReasoningItemContent>>,
        encrypted_content: Option<String>,
        internal_chat_message_metadata_passthrough: Option<InternalChatMessageMetadataPassthrough>,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommandCompleted {
    thread_id: ThreadId,
    turn_id: String,
    #[serde(default = "super::default_item_completed_at_ms")]
    completed_at_ms: i64,
    #[serde(default)]
    stdout_from_aggregate: bool,
    item: CommandBody,
}

// Disk bodies must not carry a second tag or a legacy alias. Exhaustive
// construction below makes additions to CommandExecutionItem visible here.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommandBody {
    id: String,
    environment: Option<EnvironmentProvenance>,
    output_metadata: Option<CommandExecutionOutputMetadata>,
    process_id: Option<String>,
    parent_call_id: Option<String>,
    #[serde(alias = "cell_id")]
    parent_cell_id: Option<String>,
    runtime_tool_call_id: Option<String>,
    execution_id: Option<String>,
    command: Vec<String>,
    cwd: PathUri,
    parsed_cmd: Vec<ParsedCommand>,
    source: ExecCommandSource,
    interaction_input: Option<String>,
    status: CommandExecutionStatus,
    #[serde(default, deserialize_with = "super::deserialize_present_option")]
    stdout: Option<Option<String>>,
    stderr: Option<String>,
    aggregated_output: Option<String>,
    exit_code: Option<i32>,
    duration: Option<Duration>,
    formatted_output: Option<String>,
}

impl From<CommandBody> for CommandExecutionItem {
    fn from(body: CommandBody) -> Self {
        Self {
            id: body.id,
            environment: body.environment,
            output_metadata: body.output_metadata,
            process_id: body.process_id,
            parent_call_id: body.parent_call_id,
            parent_cell_id: body.parent_cell_id,
            runtime_tool_call_id: body.runtime_tool_call_id,
            execution_id: body.execution_id,
            command: body.command,
            cwd: body.cwd,
            parsed_cmd: body.parsed_cmd,
            source: body.source,
            interaction_input: body.interaction_input,
            status: body.status,
            stdout: body.stdout.flatten(),
            stderr: body.stderr,
            aggregated_output: body.aggregated_output,
            exit_code: body.exit_code,
            duration: body.duration,
            formatted_output: body.formatted_output,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    format_version: u32,
    #[serde(rename = "type")]
    kind: String,
    timestamp: String,
    payload: SessionMetaLine,
}

pub(super) fn has_typed_prefix(line: &str) -> bool {
    // The recorder writes this bounded prefix ahead of the body. It is only
    // dispatch; the deserializer still validates the full frame and kind.
    line.starts_with(r#"{"format_version":2,"type":"event_msg","typed":"#)
        || line.starts_with(r#"{"format_version":2,"type":"response_item","typed":"#)
}

pub(super) fn read_str(line: &str) -> serde_json::Result<RolloutLine> {
    decode_frame(serde_json::from_str::<Frame>(line)?)
}

pub(super) fn read_value(value: Value) -> serde_json::Result<RolloutLine> {
    if value.get("type").and_then(Value::as_str) == Some("session_meta") {
        let header = serde_json::from_value::<Header>(value)?;
        if header.format_version != TYPED_ROLLOUT_FORMAT_VERSION || header.kind != "session_meta" {
            return Err(serde_json::Error::custom("invalid typed rollout header"));
        }
        return Ok(RolloutLine {
            timestamp: header.timestamp,
            item: RolloutItem::SessionMeta(header.payload),
        });
    }
    decode_frame(serde_json::from_value::<Frame>(value)?)
}

#[derive(serde::Serialize)]
struct ResponseFrame<'a> {
    format_version: u32,
    #[serde(rename = "type")]
    kind: &'static str,
    typed: ResponseBody<'a>,
    timestamp: &'a str,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum ResponseBody<'a> {
    CustomToolCallOutput {
        #[serde(skip_serializing_if = "Option::is_none")]
        id: &'a Option<ResponseItemId>,
        call_id: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: &'a Option<String>,
        output: &'a FunctionCallOutputPayload,
        #[serde(skip_serializing_if = "Option::is_none")]
        internal_chat_message_metadata_passthrough: &'a Option<InternalChatMessageMetadataPassthrough>,
    },
    Reasoning {
        #[serde(skip_serializing_if = "Option::is_none")]
        id: &'a Option<ResponseItemId>,
        summary: &'a [ReasoningItemReasoningSummary],
        #[serde(skip_serializing_if = "crate::models::should_serialize_reasoning_content")]
        content: &'a Option<Vec<ReasoningItemContent>>,
        encrypted_content: &'a Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        internal_chat_message_metadata_passthrough: &'a Option<InternalChatMessageMetadataPassthrough>,
    },
}

pub(super) fn write_response(
    writer: impl std::io::Write,
    timestamp: &str,
    item: &ResponseItem,
) -> serde_json::Result<bool> {
    let typed = match item {
        ResponseItem::CustomToolCallOutput {
            id, call_id, name, output, internal_chat_message_metadata_passthrough,
        } => ResponseBody::CustomToolCallOutput {
            id, call_id, name, output, internal_chat_message_metadata_passthrough,
        },
        ResponseItem::Reasoning {
            id, summary, content, encrypted_content, internal_chat_message_metadata_passthrough,
        } => ResponseBody::Reasoning {
            id, summary, content, encrypted_content, internal_chat_message_metadata_passthrough,
        },
        _ => return Ok(false),
    };
    serde_json::to_writer(
        writer,
        &ResponseFrame {
            format_version: TYPED_ROLLOUT_FORMAT_VERSION,
            kind: "response_item",
            typed,
            timestamp,
        },
    )?;
    Ok(true)
}

fn decode_frame(frame: Frame) -> serde_json::Result<RolloutLine> {
    if frame.format_version != TYPED_ROLLOUT_FORMAT_VERSION {
        return Err(serde_json::Error::custom("unsupported typed rollout version"));
    }
    let item = match (frame.kind.as_str(), frame.typed) {
        ("event_msg", Body::CommandCompleted(event)) => {
            let has_stdout = event.item.stdout.is_some();
            let mut command = CommandExecutionItem::from(event.item);
            if event.stdout_from_aggregate {
                if has_stdout || command.aggregated_output.is_none() {
                    return Err(serde_json::Error::custom("invalid typed rollout stdout alias"));
                }
                command.stdout.clone_from(&command.aggregated_output);
            }
            RolloutItem::EventMsg(EventMsg::ItemCompleted(ItemCompletedEvent {
                thread_id: event.thread_id,
                turn_id: event.turn_id,
                completed_at_ms: event.completed_at_ms,
                item: TurnItem::CommandExecution(command),
            }))
        }
        ("response_item", Body::CustomToolCallOutput {
            id, call_id, name, output, internal_chat_message_metadata_passthrough,
        }) => RolloutItem::ResponseItem(ResponseItem::CustomToolCallOutput {
            id, call_id, name, output, internal_chat_message_metadata_passthrough,
        }),
        ("response_item", Body::Reasoning {
            id, summary, content, encrypted_content, internal_chat_message_metadata_passthrough,
        }) => RolloutItem::ResponseItem(ResponseItem::Reasoning {
            id, summary, content, encrypted_content, internal_chat_message_metadata_passthrough,
        }),
        _ => return Err(serde_json::Error::custom("typed rollout body does not match its record kind")),
    };
    Ok(RolloutLine { timestamp: frame.timestamp, item })
}
