//! Decide whether a tool-owned final is ready now or waits for one plan reconciliation.

use std::sync::Arc;

use codex_protocol::error::Result as CodexResult;

use crate::session::turn_execution::AuthoritativeWaitOwnerResult;
use crate::session::turn_execution::SamplingRequestBaselines;
use crate::session::candidate::DeliveryScope;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use crate::session::turn_execution::GenerationRequestDisposition;
use crate::session::turn_execution::SamplingRequestSettledState;
use crate::session::turn_execution::SamplingRequestSignalCollector;
use crate::session::turn_execution::TurnExecutionControl;
use crate::tools::context::SharedTurnDiffTracker;
use crate::turn_timing::ContinuationCause;

use super::generation_budget::LogicalGenerationAdmission;
use super::loop_state::TurnLoopState;
use super::request_context::record_developer_steering;

const OPEN_PLAN_HOLDS_DELIVERY: &str = concat!(
    "Native final delivery is held by open plan obligations. ",
    "If the exact result is still final and existing evidence supports closing all remaining obligations in one status-changing update, ",
    "call only update_plan, directly or as the sole tool in a Code Mode cell with no output; emit no prose. ",
    "Use plan_revision as expected_revision and set[].step_id from unfinished_steps (or the listed indexes in set_plan_status). ",
    "Add resolve only for fulfilled IDs whose next_operation is resolve. ",
    "Resolve-only, inventory changes, structural edits, recovery reads, or missing or stale proof require normal continuation. ",
    "The runtime checks whether it can publish the original; do not close obligations just to release it.",
);

/// Tool-owned final text held for one ordinary plan-only reconciliation.
pub(super) struct BlockedNativeDelivery {
    pub(super) result: AuthoritativeWaitOwnerResult,
    pub(super) delivery_scope: DeliveryScope,
    pub(super) user_intent_epoch: u64,
    pub(super) scope: SamplingRequestBaselines,
    pub(super) plan_revision: String,
    pub(super) withdrawn: usize,
}

/// The held result for this one admitted sample, with the open plan it must reconcile.
pub(super) fn take_held_delivery(
    state: &mut TurnLoopState,
    sess: &Arc<Session>,
    step_context: &Arc<StepContext>,
    turn_execution: &TurnExecutionControl,
) -> (Option<BlockedNativeDelivery>, Option<String>) {
    let prior_delivery = state.blocked_delivery.take().filter(|proof| {
        proof.user_intent_epoch == step_context.user_intent_epoch
            && sess.input_queue.is_current_user_intent(proof.user_intent_epoch)
    });
    let open_plan_revision_at_dispatch = prior_delivery
        .as_ref()
        .and_then(|_| turn_execution.unresolved_plan())
        .map(|plan| plan.revision.clone());
    (prior_delivery, open_plan_revision_at_dispatch)
}

/// Hold the next proof, or clear an older one, and tell the model why delivery waits.
pub(super) async fn announce_held_delivery(
    state: &mut TurnLoopState,
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    next_delivery_proof: Option<BlockedNativeDelivery>,
    turn_execution: &TurnExecutionControl,
) -> CodexResult<()> {
    if next_delivery_proof.is_some()
        && let Some(plan) = turn_execution.unresolved_plan()
    {
        let obligations = sess.open_work_repair(plan).await;
        let notice = format!("{OPEN_PLAN_HOLDS_DELIVERY}\n{obligations}");
        record_developer_steering(sess, turn_context, "delivery_held", notice).await?;
    }
    state.blocked_delivery = next_delivery_proof;
    Ok(())
}

pub(super) enum NativeDelivery {
    Current(AuthoritativeWaitOwnerResult),
    Carried(AuthoritativeWaitOwnerResult),
}

pub(super) struct ReconciledDelivery {
    pub(super) delivery_scope: Option<DeliveryScope>,
    pub(super) ready_delivery: Option<NativeDelivery>,
    pub(super) next_delivery_proof: Option<BlockedNativeDelivery>,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn reconcile_held_delivery(
    state: &TurnLoopState,
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    step_context: &Arc<StepContext>,
    prior_delivery: &Option<BlockedNativeDelivery>,
    open_plan_revision_at_dispatch: &Option<String>,
    turn_execution: &TurnExecutionControl,
    turn_diff_tracker: &SharedTurnDiffTracker,
    request_baselines: &SamplingRequestBaselines,
    request_signals: &SamplingRequestSignalCollector,
    settled_state: &SamplingRequestSettledState,
    request_hooks: &Arc<codex_hooks::Hooks>,
    generation_request: &GenerationRequestDisposition,
    allows_ordinary_final_reconciliation: impl Fn() -> bool,
    admission: LogicalGenerationAdmission,
    ordinary_root: bool,
    gate_plan_final: bool,
    has_pending_input: bool,
    server_end_turn_false: bool,
    needs_follow_up: bool,
    tool_result_continuation: bool,
    sampled_assistant_output: bool,
) -> ReconciledDelivery {
    let unsteered_request = admission != LogicalGenerationAdmission::WorkerHandoff
        && !has_pending_input
        && sess.input_queue.is_current_user_intent(step_context.user_intent_epoch)
        && !server_end_turn_false
        && !turn_execution.has_running_checks();
    // Only the request that sealed this attempt may offer its handoff.
    // A refused offer leaves the ordinary tool-free generation intact.
    if !ordinary_root
        && gate_plan_final
        && !generation_request.terminal_completion_only
        && !state.stop_hook_active
        && unsteered_request
        && needs_follow_up
        && tool_result_continuation
        && !sampled_assistant_output
        && let Some(sealed) = turn_context.extension_data
            .get::<crate::agent::task_coordinator::AuthoredReceiptSealed>()
        && Arc::ptr_eq(request_hooks, &sess.hooks())
    {
        request_signals.offer_direct_receipt_handoff(&sealed, request_hooks);
    }
    let delivery_scope = if ordinary_root {
        request_signals.settle_delivery_scope(sess, turn_context, turn_diff_tracker).await
    } else {
        None
    };
    let draft_reconciliation_eligible = ordinary_root
        && allows_ordinary_final_reconciliation()
        && unsteered_request
        && needs_follow_up
        && tool_result_continuation
        && !sampled_assistant_output;
    let settled_draft_scope = || {
        let mut scope = turn_execution.baselines_with_tool_exposure_revision(
            settled_state.mutation_revision,
            settled_state.tool_exposure_revision,
        );
        scope.set_attributed_mutation_revision(settled_state.attributed_mutation_revision);
        scope.set_command_mutation_intent_revision(settled_state.command_mutation_intent_revision);
        scope
    };
    let mut next_delivery_proof = None;
    let ready_delivery = if draft_reconciliation_eligible
        && !matches!(state.pending_continuation_cause, Some(ContinuationCause::Compaction))
        && let Some(proof) = prior_delivery.as_ref()
        && open_plan_revision_at_dispatch.as_ref() == Some(&proof.plan_revision)
        && let Some(plan) = turn_execution.plan_snapshot()
        && plan.obligations.unresolved.is_empty()
        && plan.obligations.withdrawn == proof.withdrawn
        && proof.scope.same_draft_scope(request_baselines)
        && proof.scope.same_draft_scope(&settled_draft_scope())
        && request_signals.reconciled_only_plan_status(&plan.revision)
        && proof.delivery_scope.is_current(sess, turn_context, turn_diff_tracker).await
    {
        Some(NativeDelivery::Carried(proof.result.clone()))
    } else if needs_follow_up
        && !has_pending_input
        && let Some(result) = request_signals.explicit_completion(turn_execution, request_baselines)
    {
        match (turn_execution.actionable_plan(), delivery_scope.as_ref()) {
            (None, _) => Some(NativeDelivery::Current(result)),
            (Some(plan), Some(scope)) if draft_reconciliation_eligible => {
                // As for an assistant answer, inherited work stays on record but
                // does not hold an unrelated answer. Never carry it into that work.
                if crate::session::candidate::is_beside(sess, turn_context).await || sess.can_only_report(plan).await {
                    Some(NativeDelivery::Current(result))
                } else {
                    next_delivery_proof = Some(BlockedNativeDelivery {
                        result,
                        delivery_scope: scope.clone(),
                        user_intent_epoch: step_context.user_intent_epoch,
                        scope: settled_draft_scope(),
                        plan_revision: plan.revision.clone(),
                        withdrawn: plan.obligations.withdrawn,
                    });
                    None
                }
            }
            (Some(_), _) => None,
        }
    } else {
        None
    };
    ReconciledDelivery {
        delivery_scope,
        ready_delivery,
        next_delivery_proof,
    }
}
