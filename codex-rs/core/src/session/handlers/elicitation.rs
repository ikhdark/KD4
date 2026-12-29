//! Owns relaying a client's elicitation reply to its MCP server.

use std::sync::Arc;

use codex_protocol::mcp::RequestId as ProtocolRequestId;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::WarningEvent;
use codex_rmcp_client::ElicitationAction;
use codex_rmcp_client::ElicitationResponse;
use serde_json::Value;
use tracing::warn;

use crate::session::session::Session;

#[allow(clippy::too_many_arguments)]
pub async fn resolve_elicitation(
    sess: &Arc<Session>,
    sub_id: String,
    server_name: String,
    request_id: ProtocolRequestId,
    decision: codex_protocol::approvals::ElicitationAction,
    content: Option<Value>,
    meta: Option<Value>,
    failure: Option<codex_protocol::approvals::ElicitationReplyFailure>,
) {
    let action = match decision {
        codex_protocol::approvals::ElicitationAction::Accept => ElicitationAction::Accept,
        codex_protocol::approvals::ElicitationAction::Decline => ElicitationAction::Decline,
        codex_protocol::approvals::ElicitationAction::Cancel => ElicitationAction::Cancel,
    };
    let content = match action {
        // MCP requires content on acceptance; a client may send only an action.
        ElicitationAction::Accept => Some(content.unwrap_or_else(|| serde_json::json!({}))),
        ElicitationAction::Decline | ElicitationAction::Cancel => None,
        _ => None,
    };
    let response = ElicitationResponse {
        action,
        content,
        meta,
    };
    let request_id = match request_id {
        ProtocolRequestId::String(value) => {
            rmcp::model::NumberOrString::String(std::sync::Arc::from(value))
        }
        ProtocolRequestId::Integer(value) => rmcp::model::NumberOrString::Number(value),
    };
    let reply = failure.map_or(Ok(response), Err);
    if let Err(err) = sess
        .resolve_elicitation(server_name.clone(), request_id.clone(), reply)
        .await
    {
        warn!(
            target: super::LOG_TARGET, error = %err,
            "failed to resolve elicitation request in session"
        );
        // This is a failed reply, not a failure of the active turn. Keep the
        // server error in diagnostics: it can include the user's form content.
        sess.send_event_raw_without_materializing_rollout(Event {
            id: sub_id,
            msg: EventMsg::Warning(WarningEvent {
                message: format!(
                    "Failed to deliver your response to MCP server `{server_name}` for elicitation request `{request_id}`. The request may have expired or the server may have disconnected."
                ),
            }),
        })
        .await;
    }
}
