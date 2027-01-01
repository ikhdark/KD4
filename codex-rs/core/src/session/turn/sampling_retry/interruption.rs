//! Carry a non-replayed sampling interruption into terminal evidence and history.

use codex_protocol::error::CodexErr;
use codex_protocol::protocol::TurnTiming;
use serde::Serialize;
use serde_json::json;

use super::SamplingAttemptProgress;
use crate::client_common::ResponseAttemptIdentity;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::responses_retry::ResponsesStreamRetryState;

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
    source: ResponseAttemptIdentity,
    progress: Progress,
    evidence: serde_json::Value,
}

/// Nothing to record unless the error says that the outcome of the request is unknown.
pub(super) async fn record(
    sess: &Session,
    turn: &TurnContext,
    retry_state: &ResponsesStreamRetryState<'_>,
    error: &CodexErr,
    attempt: u64,
    observed: &SamplingAttemptProgress,
    client_only_interruption: bool,
) {
    let Some(stopped) = retry_state.stopped_sampling_stream(error) else { return };
    let source = stopped.attempt;
    let progress = Progress::from(observed);
    // This is a session snapshot, not a claim that the interrupted request
    // launched these calls. History and the process ledger can name the same call.
    let mut pending = sess.state.lock().await.history.tool_history_state_ref().pending_operation_calls();
    pending.extend(sess.services.unified_exec_manager.pending_launch_calls().await);
    let evidence = json!({
        "turn_id": turn.sub_id,
        "sampling_request_id": source.sampling_request_id,
        "physical_attempt_id": source.physical_attempt_id,
        "response_id": observed.response_id,
        "attempt": attempt,
        "trigger": stopped.trigger,
        "failure": stopped.failure,
        "progress": progress,
        "provider_action_possible": observed.provider_action_possible,
        "session_pending_calls_at_stop": pending.len(),
        "outcome": "unknown",
        "usage": "unconfirmed",
        "automatic_replay": false,
    });
    turn.extension_data.insert(InterruptedStream {
        source: source.clone(),
        progress,
        evidence: evidence.clone(),
    });
    // Preserve the narrower observation's meaning for existing rollout readers.
    let kind = if client_only_interruption {
        "client_only_stream_interrupted"
    } else {
        "sampling_stream_interrupted"
    };
    sess.record_diagnostic(kind, evidence).await;
}

const INTERRUPTION_GUIDANCE: &str = "The provider stream ended before completion, not at the user's request. Outcome and usage are unknown; automatic replay stopped.
Treat partial output as unfinished. On authorized continuation, check context:resume-state for current operations; the pending count is historical.
Reuse recorded results and reconcile uncertain effects and live work with their owners before repeating anything.";

impl TurnContext {
    pub(crate) fn provider_interruption_guidance(&self) -> Option<String> {
        let interrupted = self.extension_data.get::<InterruptedStream>()?;
        // Only local identity and the observed stage enter the developer message.
        let attempt = json!({
            "sampling_request_id": interrupted.source.sampling_request_id,
            "physical_attempt_id": interrupted.source.physical_attempt_id,
            "progress": interrupted.progress,
            "session_pending_calls_at_stop": interrupted.evidence["session_pending_calls_at_stop"],
        });
        Some(format!("{INTERRUPTION_GUIDANCE}\n{attempt}"))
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
