//! Carry a response with an unknown outcome into history, evidence and the user's view.

use std::sync::Arc;

use codex_protocol::error::CodexErr;
use codex_protocol::protocol::TurnTiming;
use serde::Serialize;
use serde_json::json;

use super::SamplingAttemptProgress;
use crate::responses_retry::ResponsesStreamRetryState;
use crate::responses_retry::UnknownOutcome;
use crate::session::session::Session;
use crate::session::turn::client_notice;
use crate::session::turn_context::TurnContext;

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Progress {
    NoAcceptanceObserved,
    ResponseAccepted,
    OutputStarted,
    OutputAccepted,
    ClientToolAccepted,
}

impl From<&SamplingAttemptProgress> for Progress {
    fn from(attempt: &SamplingAttemptProgress) -> Self {
        if attempt.accepted_client_tool {
            Self::ClientToolAccepted
        } else if attempt.accepted_output {
            Self::OutputAccepted
        } else if attempt.output_started {
            Self::OutputStarted
        } else if attempt.response_started {
            Self::ResponseAccepted
        } else {
            Self::NoAcceptanceObserved
        }
    }
}

struct InterruptedStream {
    progress: Progress,
    evidence: serde_json::Value,
}

/// Records an unknown outcome that stops the turn.
pub(super) async fn record(
    sess: &Session,
    turn: &TurnContext,
    unknown: UnknownOutcome,
    attempt: u64,
    observed: &SamplingAttemptProgress,
    client_only_interruption: bool,
) {
    let interrupted = observe(sess, turn, unknown, attempt, observed, /*continued*/ false).await;
    let evidence = interrupted.evidence.clone();
    turn.extension_data.insert(interrupted);
    sess.record_diagnostic(diagnostic_kind(client_only_interruption), evidence).await;
}

/// Tells the model, the rollout and the user that the turn goes on after an unknown outcome.
/// Returns false, with nothing said, when the model cannot be told.
/// Unlike a stop, this leaves nothing in the turn's own data: its end would report it again.
pub(super) async fn continue_turn(
    sess: &Arc<Session>,
    turn: &Arc<TurnContext>,
    retry_state: &ResponsesStreamRetryState<'_>,
    error: &CodexErr,
    attempt: u64,
    observed: &SamplingAttemptProgress,
    client_only_interruption: bool,
) -> bool {
    let Some(unknown) = retry_state.unknown_outcome(error) else {
        return false;
    };
    let interrupted = observe(sess, turn, unknown, attempt, observed, /*continued*/ true).await;
    let marker = crate::tasks::turn_boundary_history_marker(&interrupted.guidance(CONTINUATION_GUIDANCE));
    if let Err(error) =
        sess.record_conversation_items_durable(turn, std::slice::from_ref(&marker)).await
    {
        tracing::warn!(target: "codex_core::session::turn", turn_id = %turn.sub_id, %error,
            "could not save the marker of a lost response");
        return false;
    }
    sess.record_diagnostic(diagnostic_kind(client_only_interruption), interrupted.evidence).await;
    if !turn.session_source.is_non_root_agent() {
        let notice = if !observed.response_started {
            CONTINUED_BEFORE_REPLY
        } else if error.is_connection_lost() {
            CONTINUED_IN_REPLY
        } else {
            CONTINUED_AFTER_SILENCE
        };
        client_notice::show(sess, turn, notice.to_owned()).await;
    }
    true
}

/// Preserves the narrower observation's meaning for existing rollout readers.
fn diagnostic_kind(client_only_interruption: bool) -> &'static str {
    if client_only_interruption {
        "client_only_stream_interrupted"
    } else {
        "sampling_stream_interrupted"
    }
}

async fn observe(
    sess: &Session,
    turn: &TurnContext,
    unknown: UnknownOutcome,
    attempt: u64,
    observed: &SamplingAttemptProgress,
    continued: bool,
) -> InterruptedStream {
    let UnknownOutcome { source, trigger, http_status, failure } = unknown;
    let progress = Progress::from(observed);
    // This is a session snapshot, not a claim that the interrupted request
    // launched these calls. History and the process ledger can name the same call.
    let mut pending = sess.state.lock().await.history.tool_history_state_ref().pending_operation_calls();
    pending.extend(sess.services.unified_exec_manager.pending_launch_calls().await);
    let evidence = json!({
        "turn_id": turn.sub_id,
        "sampling_request_id": source.as_ref().map(|source| &source.sampling_request_id),
        "physical_attempt_id": source.as_ref().map(|source| &source.physical_attempt_id),
        "response_id": observed.response_id,
        "attempt": attempt,
        "trigger": trigger,
        "http_status": http_status,
        "failure": failure,
        "progress": progress,
        "provider_action_possible": observed.provider_action_possible,
        "session_pending_calls_at_stop": pending.len(),
        "outcome": "unknown",
        "usage": "unconfirmed",
        "automatic_replay": false,
        "continued": continued,
    });
    InterruptedStream { progress, evidence }
}

const INTERRUPTION_GUIDANCE: &str = "The provider stream ended before completion, not at the user's request. Outcome and usage are unknown; automatic replay stopped.
Treat partial output as unfinished. On authorized continuation, check context:resume-state for current operations; the pending count is historical.
Reuse recorded results and reconcile uncertain effects and live work with their owners before repeating anything.";

/// Stays in history, so it must be true while the turn goes on and after it ended.
const CONTINUATION_GUIDANCE: &str = "The provider stream of the previous request ended before completion, not at the user's request. Its outcome and usage are unknown. KD4 went on from here by itself with one new request.
The completed items above stand, and unfinished output of the lost reply was discarded: go on from them without repeating finished work or text.
The pending count below is from that moment. Before repeating an effect that may have happened or may still run, check context:resume-state and the owner of that work.";

const CONTINUED_IN_REPLY: &str = "The connection to the model dropped in the middle of a reply. Continuing once without waiting for you. Part of the reply may appear twice.";
const CONTINUED_BEFORE_REPLY: &str = "The connection to the model dropped before a reply arrived. Continuing once without waiting for you.";
/// Only settled tool results let a turn go on after silence.
const CONTINUED_AFTER_SILENCE: &str = "The model stopped sending in the middle of a reply. Continuing once without waiting for you. Part of the reply may appear twice.";

impl InterruptedStream {
    fn guidance(&self, opening: &str) -> String {
        // Only local identity and the observed stage enter the developer message.
        let attempt = json!({
            "sampling_request_id": self.evidence["sampling_request_id"],
            "physical_attempt_id": self.evidence["physical_attempt_id"],
            "progress": self.progress,
            "session_pending_calls_at_stop": self.evidence["session_pending_calls_at_stop"],
        });
        format!("{opening}\n{attempt}")
    }
}

impl TurnContext {
    pub(crate) fn provider_interruption_guidance(&self) -> Option<String> {
        Some(self.extension_data.get::<InterruptedStream>()?.guidance(INTERRUPTION_GUIDANCE))
    }

    pub(crate) fn attach_provider_interruption(&self, timing: &mut TurnTiming) {
        if let Some(interrupted) = self.extension_data.get::<InterruptedStream>() {
            // Receipt coverage belongs to the entire settled turn, not the
            // interrupted physical attempt. Missing coverage is not zero usage.
            let mut evidence = interrupted.evidence.clone();
            evidence["turn_usage_coverage"] = json!(self.current_turn_usage().coverage);
            timing.measurement_evidence.get_or_insert_with(|| json!({"schemaVersion": 1}))
                ["providerInterruption"] = evidence;
        }
    }
}
