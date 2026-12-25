use codex_app_server_protocol_types::DynamicToolCallParams;
use codex_app_server_protocol_types::DynamicToolCallResponse;
use codex_app_server_protocol_types::ServerRequestPayload;
use codex_core::CodexThread;
use codex_protocol::ThreadId;
use codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem as CoreDynamicToolCallOutputContentItem;
use codex_protocol::dynamic_tools::DynamicToolOutcome;
use codex_protocol::dynamic_tools::DynamicToolResponse as CoreDynamicToolResponse;
use codex_protocol::items::TurnItem as CoreTurnItem;
use codex_protocol::protocol::ItemStartedEvent;
use codex_protocol::protocol::Op;
use std::sync::Arc;
use tracing::error;

use crate::outgoing_message::PendingClientRequest;
use crate::outgoing_message::ThreadScopedOutgoingMessageSender;
use crate::server_request_error::is_turn_transition_server_request_error;

const UNKNOWN_REPLY_GUIDANCE: &str = concat!(
    "execution outcome unknown. ",
    "Check the operation's state before retrying.",
);

/// The request a client must answer for this item, if the client runs its tool.
pub(crate) fn dynamic_tool_call_params(
    event: &ItemStartedEvent,
    conversation_id: ThreadId,
) -> Option<DynamicToolCallParams> {
    match &event.item {
        CoreTurnItem::DynamicToolCall(item)
            if item.namespace.as_deref() == Some("codex.internal")
                && item.tool == "code_mode_cell" =>
        {
            None
        }
        CoreTurnItem::DynamicToolCall(item) => Some(DynamicToolCallParams {
            thread_id: conversation_id.to_string(),
            turn_id: event.turn_id.clone(),
            call_id: item.id.clone(),
            namespace: item.namespace.clone(),
            tool: item.tool.clone(),
            arguments: item.arguments.clone(),
        }),
        _ => None,
    }
}

pub(crate) async fn request_dynamic_tool_call(
    params: DynamicToolCallParams,
    conversation: Arc<CodexThread>,
    outgoing: &ThreadScopedOutgoingMessageSender,
) {
    let turn_id = params.turn_id.clone();
    let call_id = params.call_id.clone();
    let (_pending_request_id, rx) = outgoing
        .send_request(ServerRequestPayload::DynamicToolCall(params))
        .await;
    tokio::spawn(async move {
        on_call_response(turn_id, call_id, rx, conversation)
            .await;
    });
}

async fn on_call_response(
    turn_id: String,
    call_id: String,
    receiver: PendingClientRequest,
    conversation: Arc<CodexThread>,
) {
    let response = match receiver.await {
        Ok(Ok(value)) => decode_response(value),
        Ok(Err(err)) if is_turn_transition_server_request_error(&err) => return,
        Ok(Err(err)) => {
            error!("request failed with client error code: {}", err.code);
            DynamicToolOutcome::Unknown {
                message: format!(
                    "dynamic tool client error (code {}); {UNKNOWN_REPLY_GUIDANCE}",
                    err.code
                ),
            }
        }
        Err(err) => {
            error!("request failed: {err:?}");
            DynamicToolOutcome::Unknown {
                message: format!("dynamic tool reply lost; {UNKNOWN_REPLY_GUIDANCE}"),
            }
        }
    };

    if let Err(err) = conversation
        .submit(Op::DynamicToolResponse {
            turn_id,
            id: call_id.clone(),
            response,
        })
        .await
    {
        error!("failed to submit DynamicToolResponse: {err}");
    }
}

fn into_core_response(response: DynamicToolCallResponse) -> CoreDynamicToolResponse {
    let DynamicToolCallResponse {
        content_items,
        success,
    } = response;
    CoreDynamicToolResponse {
        content_items: content_items
            .into_iter()
            .map(CoreDynamicToolCallOutputContentItem::from)
            .collect(),
        success,
    }
}

fn decode_response(value: serde_json::Value) -> DynamicToolOutcome {
    match serde_json::from_value::<DynamicToolCallResponse>(value) {
        Ok(response) => DynamicToolOutcome::Completed(into_core_response(response)),
        Err(err) => {
            // serde errors can embed arbitrary payload values. Expose location and
            // category without copying untrusted response contents into the error.
            let message = format!(
                "dynamic tool response schema invalid ({:?}, line {}, column {}); execution outcome unknown",
                err.classify(),
                err.line(),
                err.column()
            );
            error!("{message}");
            DynamicToolOutcome::Unknown { message }
        }
    }
}
