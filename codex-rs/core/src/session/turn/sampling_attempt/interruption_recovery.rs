//! Owns whether a turn may continue by itself after the connection was lost.

use codex_async_utils::OrCancelExt;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use tokio_util::sync::CancellationToken;

use super::SamplingAttemptProgress;
use crate::client::ModelClientSession;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

/// Whether the interrupted response left nothing behind but known client tool calls.
pub(super) fn interruption_can_be_reconciled(
    allow_interruption_continuation: bool,
    interruption_tool_identities_known: bool,
    attempt_progress: &SamplingAttemptProgress,
    client_session: &ModelClientSession,
    err: &CodexErr,
) -> bool {
    allow_interruption_continuation
        && interruption_tool_identities_known
        && !attempt_progress.provider_action_possible
        && client_session.request_may_have_been_dispatched()
        && err.is_response_connection_interrupted()
        && client_session.client_executed_tools_only()
}

/// Whether a new generation may follow a lost response that left no tool call behind.
/// The lost one may still finish at the provider, so the same reply can be produced twice.
pub(in crate::session::turn) fn lost_response_can_be_followed(
    attempt_progress: &SamplingAttemptProgress,
    client_session: &ModelClientSession,
    err: &CodexErr,
) -> bool {
    err.is_connection_lost()
        && !attempt_progress.accepted_client_tool
        && !attempt_progress.provider_action_possible
        && !attempt_progress.answer_begun()
        && client_session.client_executed_tools_only()
}

/// Saves the complete tool prefix and retires the interrupted connection.
/// Returns whether the turn may continue from that checkpoint.
pub(super) async fn save_tool_checkpoint(
    sess: &Session,
    turn_context: &TurnContext,
    client_session: &mut ModelClientSession,
    cancellation_token: &CancellationToken,
) -> CodexResult<bool> {
    // The old consumer is gone; no more calls from that response can
    // be admitted. Only continue after its complete tool prefix is saved.
    let checkpoint = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        sess.flush_rollout_after_ordered_commits(turn_context),
    )
    .or_cancel(cancellation_token)
    .await
    .map_err(|_| CodexErr::TurnAborted)?;
    match checkpoint {
        Ok(Ok(())) => {
            client_session.replace_websocket_for_recovery();
            tracing::info!(target: "codex_core::session::turn", {
                event.name = "codex.responses_interruption_continuation",
                turn_id = %turn_context.sub_id,
            }, "continuing from settled tool results without replaying the interrupted request"
            );
            return Ok(true);
        }
        Ok(Err(error)) => tracing::warn!(target: "codex_core::session::turn",
            turn_id = %turn_context.sub_id, %error,
            "interruption recovery could not persist the tool checkpoint"
        ),
        Err(_) => tracing::warn!(target: "codex_core::session::turn",
            turn_id = %turn_context.sub_id,
            "interruption recovery timed out persisting the tool checkpoint"
        ),
    }
    Ok(false)
}
