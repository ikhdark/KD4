//! Owns one request to the dynamic client until its outcome is settled.

use std::sync::Arc;
use std::time::Instant;

use codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem;
use codex_protocol::dynamic_tools::DynamicToolOutcome;
use codex_protocol::dynamic_tools::DynamicToolResponse;
use codex_protocol::items::DynamicToolCallItem;
use codex_protocol::items::DynamicToolCallStatus;
use codex_protocol::items::TurnItem;
use codex_protocol::tool_failure::ToolDispatchState;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_tools::ToolName;
use serde_json::Value;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::FunctionCallError;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use super::images::DeferredDynamicImages;
use super::images::validate_dynamic_response;

const DYNAMIC_CALL_COMPLETION_UNKNOWN: &str =
    "dynamic tool call was cancelled or disconnected after dispatch; completion unknown; inspect before retrying";
const MISSING_FAILURE_DETAIL: &str =
    "Dynamic tool reported failure without a textual explanation. Check the operation's state before retrying.";

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum DynamicFailurePhase {
    OriginatingTurnInactive,
    ExistingResponseOwner,
    StartRejected,
    CancelledBeforeDispatch,
    ResponseMissingAfterDispatch,
    ResponseFailure,
}

pub(super) fn dynamic_failure_receipt(
    mut failure: ToolFailure,
    turn_context: &TurnContext,
    call_id: &str,
    phase: DynamicFailurePhase,
) -> ToolFailure {
    failure.details = Some(serde_json::json!({
        "owner_call_id": format!("{}/{call_id}", turn_context.sub_id),
        "phase": phase,
    }));
    failure
}

fn dynamic_not_admitted(code: ToolFailureCode, message: impl Into<String>) -> ToolFailure {
    let mut failure = ToolFailure::no_effects(code, message);
    failure.dispatch_state = Some(ToolDispatchState::NotAdmitted);
    failure
}

#[expect(
    clippy::await_holding_invalid_type,
    reason = "active turn checks and dynamic tool response registration must remain atomic"
)]
pub(super) async fn request_dynamic_tool(
    session: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    call_id: String,
    tool_name: ToolName,
    arguments: Value,
    cancellation_token: CancellationToken,
) -> Result<(DynamicToolResponse, Option<&'static str>, DeferredDynamicImages), FunctionCallError> {
    let namespace = tool_name.namespace;
    let tool = tool_name.name;
    let cleanup = tokio_util::sync::CancellationToken::new();
    let _cleanup_on_drop = cleanup.clone().drop_guard();
    let (tx_response, mut rx_response) = oneshot::channel();
    let event_id = call_id.clone();
    let failure = |failure, phase| {
        FunctionCallError::structured(dynamic_failure_receipt(
            failure,
            turn_context,
            &event_id,
            phase,
        ))
    };
    let originating_turn_state = {
        let mut active = session.active_turn.lock().await;
        let Some(at) = active
            .as_mut()
            .filter(|at| !crate::session::active_turn_has_other_id(at, &turn_context.sub_id))
        else {
            return Err(failure(
                dynamic_not_admitted(
                    ToolFailureCode::StaleInput,
                    "dynamic tool originating turn is no longer active",
                ),
                DynamicFailurePhase::OriginatingTurnInactive,
            ));
        };
        let mut ts = at.turn_state.lock().await;
        ts.try_insert_pending_dynamic_tool(
            call_id.clone(),
            turn_context.sub_id.clone(),
            tx_response,
        )
        .map_err(|_| {
            // No second request was started, but the existing response owner
            // still owns this call ID and may already have dispatched it.
            failure(
                ToolFailure::new(
                    ToolFailureCode::UncertainEffects,
                    format!("dynamic tool call id {event_id} is already pending"),
                ),
                DynamicFailurePhase::ExistingResponseOwner,
            )
        })?;
        Arc::clone(&at.turn_state)
    };
    let cleanup_turn_state = Arc::clone(&originating_turn_state);
    let cleanup_key = call_id.clone();
    session.terminal_tasks.spawn(async move {
        cleanup.cancelled().await;
        cleanup_turn_state
            .lock()
            .await
            .remove_closed_pending_dynamic_tool(&cleanup_key);
    });

    let started_at = Instant::now();
    let mut item = DynamicToolCallItem {
        id: call_id,
        namespace,
        tool,
        arguments,
        status: DynamicToolCallStatus::InProgress,
        content_items: None,
        success: None,
        error: None,
        duration: None,
    };
    let start_event = session.turn_item_started_event(turn_context, TurnItem::DynamicToolCall(item.clone()));
    let append_session = Arc::clone(session);
    let append_event = start_event.clone();
    let append_cancellation = cancellation_token.clone();
    let mut append = Box::pin(async move {
        if append_cancellation.is_cancelled() {
            return false;
        }
        append_session.record_dynamic_tool_event(append_event).await
    });
    // Cancellation can stop observing the ordered append, but cannot revoke
    // admission. Keep the unfinished future for the terminal owner below.
    let recorded = tokio::select! {
        biased;
        () = cancellation_token.cancelled() => None,
        recorded = &mut append => Some(recorded),
    };
    // A pending send is cancellable. Channel acceptance and recording its
    // receipt have no suspension point between them.
    let acceptance = if recorded.is_some() {
        tokio::select! {
            biased;
            () = cancellation_token.cancelled() => None,
            accepted = session.dispatch_dynamic_tool_start(turn_context, start_event) => Some(accepted),
        }
    } else {
        None
    };
    let dispatched = acceptance == Some(true);
    // Derive the event and the caller's receipt from the same dispatch decision.
    let outcome = match acceptance {
        Some(true) => {
            let outcome = tokio::select! {
                biased;
                response = &mut rx_response => response.ok(),
                () = cancellation_token.cancelled() => None,
            };
            let unknown = |message| (
                DynamicToolCallStatus::Unknown,
                ToolFailure::new(ToolFailureCode::UncertainEffects, message),
                DynamicFailurePhase::ResponseMissingAfterDispatch,
            );
            match outcome {
                Some(DynamicToolOutcome::Completed(response)) => Ok(response),
                Some(DynamicToolOutcome::Unknown { message }) => Err(unknown(message)),
                None => Err(unknown(DYNAMIC_CALL_COMPLETION_UNKNOWN.to_string())),
            }
        }
        Some(false) => Err((
            DynamicToolCallStatus::Failed,
            dynamic_not_admitted(
                ToolFailureCode::Failed,
                "dynamic tool start was rejected by the event channel; not dispatched",
            ),
            DynamicFailurePhase::StartRejected,
        )),
        None => Err((
            DynamicToolCallStatus::Cancelled,
            dynamic_not_admitted(
                ToolFailureCode::Cancelled,
                "dynamic tool call was cancelled before dispatch; not dispatched",
            ),
            DynamicFailurePhase::CancelledBeforeDispatch,
        )),
    };
    let response = match outcome {
        Ok(response) => {
            // Check client text before adding any host-generated delivery notice.
            let missing_failure_detail = (!response.success
                && !response.content_items.iter().any(|item| {
                    matches!(item, DynamicToolCallOutputContentItem::InputText { text } if !text.trim().is_empty())
                }))
            .then_some(MISSING_FAILURE_DETAIL);
            let (response, deferred) = validate_dynamic_response(response, &cancellation_token).await;
            item.status = if response.success {
                DynamicToolCallStatus::Completed
            } else {
                DynamicToolCallStatus::Failed
            };
            item.content_items = Some(response.content_items.clone());
            item.success = Some(response.success);
            item.error = missing_failure_detail.map(str::to_owned);
            Ok((response, missing_failure_detail, deferred))
        }
        Err((status, receipt, phase)) => {
            item.status = status;
            item.error = Some(receipt.message.clone());
            Err(failure(receipt, phase))
        }
    };
    item.duration = Some(started_at.elapsed());
    // The pending owner is retired before event backpressure can delay return.
    rx_response.close();
    originating_turn_state
        .lock()
        .await
        .remove_closed_pending_dynamic_tool(&event_id);
    if !dispatched && recorded == Some(false) {
        return response;
    }
    let terminal_session = Arc::clone(session);
    let terminal_turn = Arc::clone(turn_context);
    let mut terminal = session.terminal_tasks.spawn(async move {
        let item = TurnItem::DynamicToolCall(item);
        if dispatched {
            terminal_session.emit_turn_item_completed(&terminal_turn, item).await;
        } else if recorded == Some(true) || (recorded.is_none() && append.await) {
            // If cancellation won during ordered append, settle that same
            // future here. It may already own a writer admission. Do not
            // dispatch a new live start after the response owner has retired.
            terminal_session
                .record_dynamic_tool_completion(&terminal_turn, item)
                .await;
        }
    });
    // Bound observation only; the tracked publisher remains the sole owner.
    tokio::select! {
        result = tokio::time::timeout(std::time::Duration::from_secs(30), &mut terminal) => {
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(target: super::LOG_TARGET, call_id = %event_id, %error, "dynamic tool completion publisher failed");
                }
                Err(_) => {
                    tracing::warn!(target: super::LOG_TARGET, call_id = %event_id, "dynamic tool completion observation timed out; publication remains owned");
                }
            }
        }
        _ = cancellation_token.cancelled() => {},
    }

    response
}
