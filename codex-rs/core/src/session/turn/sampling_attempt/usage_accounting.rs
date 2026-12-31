//! Owns accounting for the provider usage of one sampling attempt.

use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::TokenUsage;
use tokio_util::sync::CancellationToken;

use crate::client::ModelClientSession;
use crate::client_common::Prompt;
use crate::client_common::ResponseAttemptIdentity;
use crate::context_manager::SamplingHistoryExtent;
use crate::output_item_completion::OrderedResponseItemRecorder;
use crate::session::session::Session;
use crate::session::turn::ReliefLedger;
use crate::session::turn::context_maintenance::ReliefPrediction;
use crate::session::turn_context::TurnContext;
use crate::tool_history::ModelGenerationId;

/// The history an attempt starts from, and the part its request really sent.
pub(super) struct SampledHistory {
    prediction: Option<ReliefPrediction>,
    generation_history_start: SamplingHistoryExtent,
    sent_history: Option<SamplingHistoryExtent>,
}

impl SampledHistory {
    pub(super) async fn capture(sess: &Session, prepared_history: SamplingHistoryExtent) -> Self {
        // A physical retry can reuse a request prepared before a partial
        // response appended history. Do not attach usage to that newer prefix.
        let generation_history_start = sess.state.lock().await.history.sampling_history_extent();
        let sent_history = (generation_history_start == prepared_history).then_some(prepared_history);
        Self {
            generation_history_start,
            sent_history,
            prediction: None,
        }
    }

    pub(super) fn accept(&mut self, sess: &Session) {
        self.prediction = ReliefLedger::of(sess).claim_prediction();
    }
}

pub(super) enum CompletedUsage {
    /// The response's history is published. The budget can still end the attempt.
    Recorded { budget_result: CodexResult<()> },
    /// The response's history could not be published, so its usage anchors no prefix.
    HistoryUnpublished(CodexErr),
}

pub(super) async fn account_failed_response(
    sess: &Session,
    turn_context: &TurnContext,
    err: &CodexErr,
    attempt_identity: Option<&ResponseAttemptIdentity>,
    sampled: &mut SampledHistory,
    admitted_tokens: i64,
) -> CodexResult<()> {
    if let Some(token_usage) = err.terminal_usage() {
        turn_context
            .turn_timing_state
            .record_generation_token_usage(token_usage.as_ref());
        if token_usage.is_some() {
            // A terminal error can be the very first response event.
            let prediction = sampled.prediction.take().or_else(|| ReliefLedger::of(sess).claim_prediction());
            ReliefLedger::observe_response(sess, prediction, admitted_tokens, token_usage.as_ref()).await;
        }
        sess
            .record_failed_attempt_usage(turn_context, token_usage.as_ref(), attempt_identity)
            .await?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn account_completed_response(
    sess: &Session,
    turn_context: &TurnContext,
    client_session: &ModelClientSession,
    prompt: &Prompt,
    generation_id: &ModelGenerationId,
    sampled_history: SampledHistory,
    admitted_tokens: i64,
    token_usage: Option<&TokenUsage>,
    attempt_identity: Option<&ResponseAttemptIdentity>,
    response_item_recorder: &OrderedResponseItemRecorder,
    cancellation_token: &CancellationToken,
) -> CompletedUsage {
    let SampledHistory {
        generation_history_start,
        sent_history,
        prediction,
    } = sampled_history;
    turn_context
        .turn_timing_state
        .record_generation_token_usage(token_usage);
    ReliefLedger::observe_response(sess, prediction, admitted_tokens, token_usage).await;
    // Anchor usage only after the response prefix is
    // published. Tool execution and auxiliary work still overlap.
    let (acknowledged_history, publication_error) =
        match response_item_recorder.flush_required().await {
            Ok(()) => (sent_history, None),
            Err(error) if token_usage.is_some() => (None, Some(error)),
            Err(error) => {
                cancellation_token.cancel();
                return CompletedUsage::HistoryUnpublished(error);
            }
        };
    if publication_error.is_none() {
        sess.record_completed_reasoning_generation(generation_id, generation_history_start).await;
    }
    // Train using the prepared content recipe; timing diagnostics
    // continue to reject ambiguous attempts and missing metadata.
    let effective_history = client_session
        .effective_history()
        .unwrap_or(&prompt.input)
        .clone();
    turn_context
        .extension_data
        .insert(prompt.calibration_basis_for_provider(effective_history));
    let budget_result = sess
        .record_token_usage_info(
            turn_context,
            token_usage,
            attempt_identity,
            acknowledged_history,
        )
        .await;
    // Consumption is still billable if history publication failed.
    if let Some(error) = publication_error {
        cancellation_token.cancel();
        return CompletedUsage::HistoryUnpublished(error);
    }
    CompletedUsage::Recorded { budget_result }
}
