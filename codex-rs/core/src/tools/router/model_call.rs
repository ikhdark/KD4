//! Owns decoding a model response item into a tool call.

use codex_protocol::models::ResponseItem;
use codex_protocol::models::SearchToolCallParams;
use codex_tools::ToolName;
use tracing::instrument;

use crate::tools::context::ToolPayload;
use super::ToolRouter;

#[derive(Clone, Debug, PartialEq)]
pub struct ToolCall {
    pub tool_name: ToolName,
    pub call_id: String,
    pub payload: ToolPayload,
}

/// A `tool_search` call whose arguments do not parse.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub(crate) struct ToolCallBuildError {
    pub(crate) call_id: String,
    pub(crate) message: String,
}

impl ToolRouter {
    #[instrument(target = "codex_core::tools::router", level = "trace", skip_all, err)]
    pub fn build_tool_call(item: &ResponseItem) -> Result<Option<ToolCall>, ToolCallBuildError> {
        match item {
            ResponseItem::FunctionCall {
                name,
                namespace,
                arguments,
                call_id,
                ..
            } => {
                let tool_name = ToolName::new(namespace.clone(), name.clone());
                Ok(Some(ToolCall {
                    tool_name,
                    call_id: call_id.clone(),
                    payload: ToolPayload::Function {
                        arguments: arguments.clone(),
                    },
                }))
            }
            ResponseItem::ToolSearchCall {
                call_id: Some(call_id),
                execution,
                arguments,
                ..
            } if execution == codex_protocol::models::CLIENT_TOOL_EXECUTION => {
                let arguments: SearchToolCallParams =
                    match serde::Deserialize::deserialize(arguments) {
                        Ok(arguments) => arguments,
                        Err(err) => {
                            return Err(ToolCallBuildError {
                                call_id: call_id.clone(),
                                message: format!("failed to parse tool_search arguments: {err}"),
                            });
                        }
                    };
                Ok(Some(ToolCall {
                    tool_name: ToolName::plain("tool_search"),
                    call_id: call_id.clone(),
                    payload: ToolPayload::ToolSearch { arguments },
                }))
            }
            ResponseItem::ToolSearchCall { .. } => Ok(None),
            ResponseItem::CustomToolCall {
                name,
                namespace,
                input,
                call_id,
                ..
            } => Ok(Some(ToolCall {
                tool_name: ToolName::new(namespace.clone(), name.clone()),
                call_id: call_id.clone(),
                payload: ToolPayload::Custom {
                    input: input.clone(),
                },
            })),
            _ => Ok(None),
        }
    }
}
