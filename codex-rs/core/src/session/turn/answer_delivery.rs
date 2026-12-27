//! Turn-local answer acceptance, revision invalidation and visible-output identity.
//!
//! `completion_repair` owns repair admission; the parent turn loop orders repairs,
//! hooks and publication.

use std::sync::Arc;

use crate::session::turn_context::TurnContext;
use crate::output_item_completion::DeferredFinalOutput;
use crate::output_item_completion::FinalizedAssistantOutput;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_execution::TurnExecutionControl;
use crate::session::turn_execution::WaitOwnerAdapter;
use crate::turn_timing::ContinuationCause;
use codex_protocol::models::MessagePhase;
use codex_async_utils::OrCancelExt;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::SurfacedToolResult;
use tokio_util::sync::CancellationToken;

use super::LOG_TARGET;
use super::generation_budget::CompletionPendingInputDisposition;
use super::generation_budget::LogicalGenerationBudget;
use super::generation_budget::completion_pending_input_disposition;
use super::loop_state::TurnLoopState;

/// Host-only, turn-scoped opt-in; schema absence and model text cannot grant it.
pub(in crate::session) struct NoProseAuthorization;

const MISSING_ANSWER_REPAIR_DIRECTIVE: &str = concat!(
    "The response ended without a completed final answer. ",
    "For this delivery-only attempt, provide the final answer; commentary and tool output are not a final answer. ",
    "Report any unfinished work as unfinished. ",
);

const REQUIRED_FINAL_ANSWER: &str = "Send a nonempty final_answer.";
// Only the current request policy grants this option. A repair notice
// retained after new input must not appear to grant it independently.
const AUTHORIZED_EMPTY_FINAL_ANSWER: &str =
    "For completion without prose, follow the current <answer_delivery> instructions.";

pub(super) fn missing_answer_repair_directive(turn: &TurnContext) -> String {
    let final_answer = if super::request_policy::no_prose_authorized(turn) {
        AUTHORIZED_EMPTY_FINAL_ANSWER
    } else {
        REQUIRED_FINAL_ANSWER
    };
    format!("{MISSING_ANSWER_REPAIR_DIRECTIVE}{final_answer}")
}

#[derive(Debug, Default)]
pub(super) enum AnswerDelivery {
    #[default]
    Missing,
    Message(codex_protocol::protocol::AcceptedFinalMessage),
    /// An explicit completed final item, not a reasoning-only/empty response.
    NoProse,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum VisibleOutputNovelty {
    Unobserved,
    NewCommunication,
    ExactRepeat,
    Replay,
}

/// Turn-local only: one answer and one visible identity. Observation is not
/// permission to suppress output, skip reasoning, or accept unfinished work.
#[derive(Default)]
pub(super) struct TurnOutputState {
    pub(super) revision: Option<String>,
    pub(super) answer: AnswerDelivery,
    pub(super) last_visible: Option<(String, Option<MessagePhase>, [u8; 32])>,
    pub(super) missing_answer_repair_attempted: bool,
}

impl TurnOutputState {
    pub(super) fn reconcile_revision(&mut self, revision: &str) {
        if self.revision.as_deref() != Some(revision) {
            self.invalidate_answer();
            self.last_visible = None;
            self.revision = Some(revision.to_string());
        }
    }

    fn invalidate_answer(&mut self) {
        self.answer = AnswerDelivery::Missing;
    }

    pub(super) fn invalidate_for_repair(&mut self) {
        self.invalidate_answer();
        self.last_visible = None;
        self.revision = None;
    }

    pub(super) fn discard_held_answer(
        &mut self,
        turn_context: &TurnContext,
        last_agent_message: &mut Option<String>,
    ) {
        self.invalidate_for_repair();
        turn_context.extension_data.remove::<DeferredFinalOutput>();
        *last_agent_message = None;
    }

    pub(super) fn observe(
        &mut self,
        output: Option<FinalizedAssistantOutput>,
        candidate: Option<codex_protocol::protocol::AcceptedFinalMessage>,
        revision: String,
        allow_answer: bool,
        allow_no_prose: bool,
    ) -> VisibleOutputNovelty {
        use sha2::Digest;
        self.reconcile_revision(&revision);
        if !allow_answer {
            // Output accompanying tools may precede their effects/results.
            self.invalidate_answer();
        } else if let Some(candidate) = candidate {
            self.answer = AnswerDelivery::Message(candidate);
        } else if allow_no_prose
            && output.as_ref().is_some_and(|output| {
                output.phase == Some(MessagePhase::FinalAnswer) && output.text.is_empty()
            })
        {
            self.answer = AnswerDelivery::NoProse;
        }
        let Some(output) = output else {
            // Necessary silent inference has no observable novelty verdict.
            return VisibleOutputNovelty::Unobserved;
        };
        let digest: [u8; 32] = sha2::Sha256::digest(output.text.as_bytes()).into();
        let novelty = match &self.last_visible {
            Some((id, phase, previous)) if phase == &output.phase && previous == &digest => {
                if id == &output.item_id {
                    VisibleOutputNovelty::Replay
                } else {
                    VisibleOutputNovelty::ExactRepeat
                }
            }
            _ => VisibleOutputNovelty::NewCommunication,
        };
        self.last_visible = Some((output.item_id, output.phase, digest));
        tracing::debug!(
            target: "codex_core::session::turn",
            ?novelty,
            "task-bound visible output observation; semantic necessity unknown"
        );
        novelty
    }

    pub(super) fn has_answer(&self) -> bool {
        !matches!(self.answer, AnswerDelivery::Missing)
    }

    pub(super) fn answer_text(&self) -> Option<String> {
        match &self.answer {
            AnswerDelivery::Message(message) => Some(message.text.clone()),
            _ => None,
        }
    }

    pub(super) fn take_answer(&mut self) -> Option<codex_protocol::protocol::AcceptedFinalMessage> {
        match std::mem::take(&mut self.answer) {
            AnswerDelivery::Message(message) => Some(message),
            _ => None,
        }
    }
}

pub(super) fn final_message_candidate_from_output(
    output: crate::output_item_completion::FinalizedAssistantOutput,
) -> Option<codex_protocol::protocol::AcceptedFinalMessage> {
    use codex_protocol::models::MessagePhase;
    use codex_protocol::protocol::AcceptedFinalMessageOrigin;
    if matches!(output.phase, Some(MessagePhase::Commentary | MessagePhase::PartialAnswer))
        || output.text.trim().is_empty()
    {
        return None;
    }
    Some(codex_protocol::protocol::AcceptedFinalMessage {
        item_id: output.item_id,
        text: output.text,
        origin: if output.phase == Some(MessagePhase::FinalAnswer) {
            AcceptedFinalMessageOrigin::AssistantFinal
        } else {
            AcceptedFinalMessageOrigin::LegacyUnphased
        },
        completion_attempt_id: String::new(),
    })
}

pub(super) fn update_final_message_candidate(
    current: &mut Option<codex_protocol::protocol::AcceptedFinalMessage>,
    candidate: codex_protocol::protocol::AcceptedFinalMessage,
) {
    use codex_protocol::protocol::AcceptedFinalMessageOrigin;
    let rank = |origin| match origin {
        AcceptedFinalMessageOrigin::AssistantFinal => 2,
        AcceptedFinalMessageOrigin::LegacyUnphased => 1,
        AcceptedFinalMessageOrigin::Plan => 0,
    };
    if current
        .as_ref()
        .is_none_or(|previous| rank(candidate.origin) >= rank(previous.origin))
    {
        *current = Some(candidate);
    }
}

pub(super) enum CompletionAcceptance {
    ReopenForInput,
    Accepted,
}

/// The last pending-input check before the answer becomes the turn's result.
#[allow(clippy::too_many_arguments)]
pub(super) async fn accept_completion(
    state: &mut TurnLoopState,
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    step_context: &Arc<StepContext>,
    candidate: Option<SurfacedToolResult>,
    completion_message: Option<String>,
    reused_final: bool,
    gate_plan_final: bool,
    hold_final_at_dispatch: bool,
    turn_execution: &TurnExecutionControl,
    logical_generation_budget: &LogicalGenerationBudget,
    authored_receipt_sealed: impl Fn() -> bool,
    cancellation_token: &CancellationToken,
) -> CodexResult<CompletionAcceptance> {
    match completion_pending_input_disposition(
        *logical_generation_budget,
        sess.input_queue.has_pending_input(&sess.active_turn).await,
    ) {
        CompletionPendingInputDisposition::Continue => {
            state.pending_continuation_cause = Some(ContinuationCause::PendingInput);
            return Ok(CompletionAcceptance::ReopenForInput);
        }
        CompletionPendingInputDisposition::Defer => {
            state.defer_pending_input = true;
        }
        CompletionPendingInputDisposition::None => {}
    }
    // Close what the managed-patch ledger can prove. Evidence it cannot
    // reconcile is information, never a reason to withhold the answer.
    if let Some(diagnostic) =
        crate::tools::source_path_repair::completion::settle_completion(
            sess.as_ref(), turn_context.as_ref(),
        ).or_cancel(cancellation_token).await.map_err(|_| CodexErr::TurnAborted)?
    {
        tracing::debug!(target: LOG_TARGET, %diagnostic, "managed-patch evidence left open at completion");
    }
    // Native handoffs and carried deliveries must retain the
    // original input's eligibility through the history append.
    if (gate_plan_final && turn_execution.plan_snapshot().is_some())
        || hold_final_at_dispatch || reused_final
        || turn_execution.plan_snapshot().is_some_and(|plan| {
            !authored_receipt_sealed()
                && !plan.validation_receipts.is_empty()
        })
        || candidate.as_ref().is_some_and(|result| {
            result.adapter == WaitOwnerAdapter::ArtifactHandoff.as_str()
                || result.adapter == WaitOwnerAdapter::AgentReceipt.as_str()
        })
    {
        state.reconciled_final_epoch = Some(step_context.user_intent_epoch);
    }
    state.surfaced_result = candidate;
    if state.surfaced_result.is_some() {
        state.last_agent_message = completion_message;
    }
    state.accepted_final_message = if state.surfaced_result.is_none() {
        state.last_agent_message = state.output_state.answer_text();
        state.accepted_no_prose = matches!(state.output_state.answer, AnswerDelivery::NoProse);
        state.output_state.take_answer()
    } else {
        None
    };
    Ok(CompletionAcceptance::Accepted)
}
