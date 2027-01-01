//! Owns what one sampling request leaves for the next one in the same turn.

use std::collections::BTreeSet;
use std::sync::Arc;

use codex_protocol::protocol::AcceptedFinalMessage;
use codex_protocol::protocol::SurfacedToolResult;
use codex_protocol::protocol::TurnCompletionAssessment;

use crate::session::step_context::StepContext;
use crate::session::candidate::RuntimeGap;
use crate::session::turn_execution::GenerationRequestDisposition;
use crate::tools::ToolRouter;
use crate::turn_timing::ContinuationCause;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::session::turn_execution::TurnExecutionControl;
use crate::tools::context::SharedTurnDiffTracker;

use super::answer_delivery::TurnOutputState;
use super::context_maintenance::ContextPressureRelief;
use super::context_maintenance::SoftLimitWaiver;
use super::held_delivery::BlockedNativeDelivery;
use super::completion_repair::OpenWorkRepair;
use super::sampling_retry::StreamInterruptionRecovery;
use super::answer_delivery::NoProseAuthorization;
use super::generation_budget::LogicalGenerationBudget;
use super::input::RecordedInputOutcome;

pub(super) struct TurnLoopState {
    /// Feedback, state of the work, and the newest check result and run at that time.
    pub(super) seen_stop_repairs: Vec<(Vec<String>, String, [Option<String>; 2])>,
    /// The running checks that a deferred answer already named, by process.
    pub(super) nudged_checks: BTreeSet<u32>,
    pub(super) open_work_repair: OpenWorkRepair,
    pub(super) stop_hook_bookkeeping_revisions: u64,
    pub(super) completion_evidence: Option<String>,
    pub(super) provider_overflow_recovery_attempted: bool,
    pub(super) stream_interruption_recovery: StreamInterruptionRecovery,
    // How the overflow arm last relieved the context, until a request
    // completes. A summary leaves no smaller history to summarize.
    pub(super) unsampled_overflow_relief: Option<ContextPressureRelief>,
    pub(super) soft_limit_waiver: SoftLimitWaiver,
    pub(super) last_agent_message: Option<String>,
    pub(super) surfaced_result: Option<SurfacedToolResult>,
    pub(super) reconciled_final_epoch: Option<u64>,
    pub(super) output_state: TurnOutputState,
    // Keep each proof only for the immediately following admitted sample.
    pub(super) blocked_delivery: Option<BlockedNativeDelivery>,
    pub(super) accepted_final_message: Option<AcceptedFinalMessage>,
    pub(super) accepted_no_prose: bool,
    pub(super) completion_assessment: Option<TurnCompletionAssessment>,
    pub(super) runtime_gap: Option<RuntimeGap>,
    pub(super) stop_hook_active: bool,
    pub(super) pending_continuation_cause: Option<ContinuationCause>,
    pub(super) pending_generation_request: Option<GenerationRequestDisposition>,
    pub(super) missing_answer_terminal_repair_revision: Option<String>,
    pub(super) generation_budget_error_reported: bool,
    pub(super) subagent_context_budget_reached: bool,
    pub(super) defer_pending_input: bool,
    pub(super) next_step_context: Option<Arc<StepContext>>,
    pub(super) first_router: Option<Arc<ToolRouter>>,
}

impl TurnLoopState {
    pub(super) fn new(
        first_step_context: Arc<StepContext>,
        first_router: Arc<ToolRouter>,
        pending_soft_limit_waiver: bool,
        subagent_context_budget_reached: bool,
    ) -> Self {
        Self {
            seen_stop_repairs: Vec::new(),
            nudged_checks: BTreeSet::new(),
            open_work_repair: OpenWorkRepair::default(),
            stop_hook_bookkeeping_revisions: 0_u64,
            completion_evidence: None,
            provider_overflow_recovery_attempted: false,
            stream_interruption_recovery: StreamInterruptionRecovery::default(),
            unsampled_overflow_relief: None,
            soft_limit_waiver: SoftLimitWaiver::new(pending_soft_limit_waiver),
            last_agent_message: None,
            surfaced_result: None,
            reconciled_final_epoch: None,
            output_state: TurnOutputState::default(),
            blocked_delivery: None,
            accepted_final_message: None,
            accepted_no_prose: false,
            completion_assessment: None,
            runtime_gap: None,
            stop_hook_active: false,
            pending_continuation_cause: None,
            pending_generation_request: None,
            missing_answer_terminal_repair_revision: None,
            generation_budget_error_reported: false,
            subagent_context_budget_reached,
            defer_pending_input: false,
            next_step_context: Some(first_step_context),
            first_router: Some(first_router),
        }
    }

    /// An unknown dispatch must reach the terminal owner before queued input can start a new
    /// request. Keep that input for explicit admission.
    pub(super) fn defer_input_after(&mut self, error: &codex_protocol::error::CodexErr) {
        self.defer_pending_input |= error.is_outcome_unknown();
    }
}

pub(super) async fn reset_after_manual_compaction(
    state: &mut TurnLoopState,
    turn_context: &Arc<TurnContext>,
) {
    turn_context.interventions.compacted(/*context_limit*/ false);
    state.next_step_context = None;
    state.first_router = None;
    state.blocked_delivery = None;
    state.soft_limit_waiver.revoke();
    state.pending_continuation_cause = Some(ContinuationCause::Compaction);
    state.unsampled_overflow_relief = Some(ContextPressureRelief::Compaction);
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn apply_accepted_input(
    state: &mut TurnLoopState,
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    recorded_input: &RecordedInputOutcome,
    has_started_generation: bool,
    turn_execution: &mut TurnExecutionControl,
    turn_diff_tracker: &SharedTurnDiffTracker,
    logical_generation_budget: &mut LogicalGenerationBudget,
) {
    if recorded_input.accepted_context_input {
        state.soft_limit_waiver.revoke();
        state.seen_stop_repairs.clear();
        state.stop_hook_bookkeeping_revisions = 0;
        state.completion_evidence = None;
        state.provider_overflow_recovery_attempted = false;
        crate::session::candidate::may_continue_work(turn_context);
        turn_execution.accepted_context_input(recorded_input.instructions_changed);
        if recorded_input.instructions_changed {
            turn_diff_tracker.lock().await.reset_edit_audit();
        }
        // Only incorporated input revokes this turn's answer-delivery grant.
        // Request composition (including compaction) and output acceptance
        // read the same grant; rejected or deferred input leaves it alone.
        turn_context.extension_data.remove::<NoProseAuthorization>();
        state.output_state = TurnOutputState::default();
        state.blocked_delivery = None;
        turn_execution.refresh_plan(sess.services.plan_store.execution_snapshot().await);
    }
    if recorded_input.instructions_changed {
        state.open_work_repair = OpenWorkRepair::default();
        crate::session::candidate::ask_again(turn_context);
        logical_generation_budget.accepted_user_input();
        // A queued disposition describes the previous instructions.
        // Do not apply its delivery-only fence or failure identity to
        // new work. Receipt and budget fences are reapplied below.
        if has_started_generation {
            state.pending_generation_request = None;
            state.missing_answer_terminal_repair_revision = None;
            // Preserve a tool, compaction or hook cause already owed.
            state.pending_continuation_cause.get_or_insert(ContinuationCause::PendingInput);
        }
    }
}
