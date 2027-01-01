//! Publishes one plan update in order: gate, durable commit, client event.

mod proposal;
mod receipt;

use crate::FunctionCallError;
use crate::plan_store::PlanToolArgs;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use codex_tools::builtin_specs::UPDATE_PLAN_TOOL_NAME;
use codex_tools::builtin_specs::create_update_plan_tool_for_role;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use crate::tools::handlers::decoded_by;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::unsupported_payload;
use codex_protocol::plan_tool::PlanUpdateEffect;
use codex_protocol::protocol::EventMsg;
use codex_protocol::tool_failure::ToolFailure;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde_json::Value as JsonValue;
use std::sync::Arc;
pub use receipt::PlanToolOutput;

const CANCELLED_BEFORE_UPDATE: &str = "update_plan was cancelled before the plan update began";
const USE_OBSERVED_PLAN_REVISION: &str =
    "Use the observed plan revision; do not replay the stale write.";

#[derive(Default)]
pub struct PlanHandler {
    is_worker: bool,
}

impl ToolExecutor<ToolInvocation> for PlanHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(UPDATE_PLAN_TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        create_update_plan_tool_for_role(self.is_worker)
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl PlanHandler {
    pub(crate) fn for_role(is_worker: bool) -> Self {
        Self { is_worker }
    }

    // session-local publication gate must order durable persistence, state commit, and client events; releasing it early can reorder plan revisions.
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        // These refusals settle before durable publication; no plan mutation
        // can escape them. Preserve uncertainty for persistence/task failures.
        let no_effects = |message: String| FunctionCallError::structured(
            codex_protocol::tool_failure::ToolFailure::no_effects(
                codex_protocol::tool_failure::ToolFailureCode::Failed, message,
            ).with_completed_execution(),
        );

        let arguments = match &invocation.payload {
            ToolPayload::Function { arguments } => arguments,
            _ => {
                return Err(no_effects(unsupported_payload(UPDATE_PLAN_TOOL_NAME)));
            }
        };

        let mut requested_args = parse_arguments::<PlanToolArgs>(arguments)?;
        let ToolInvocation {
            session,
            step_context,
            cancellation_token,
            tracker,
            ..
        } = invocation;
        let turn = Arc::clone(&step_context.turn);
        requested_args.sampling_revision = step_context.plan_sampling_revision.clone();
        requested_args.anchor_work_input = true;
        requested_args.validate_operation().map_err(no_effects)?;
        if cancellation_token.is_cancelled() {
            return Err(no_effects(CANCELLED_BEFORE_UPDATE.into()));
        }
        // Resolve immutable historical claims before taking the publication
        // lock. Staging rejects unbound selections, including worker input.
        if !turn.session_source.is_non_root_agent()
            && let Some(update) = requested_args.inventory.as_mut()
        {
            let coordinator = session.services.agent_control.task_coordinator();
            if let (Some(store), Some(root)) = (coordinator.store(), coordinator.root_session_id()) {
                cancellation_token.run_until_cancelled(update.bind_findings(&store, &root))
                    .await.ok_or_else(|| no_effects(CANCELLED_BEFORE_UPDATE.into()))?
                    .map_err(no_effects)?;
            }
        }
        // Own the accepted publication through cancellation or a dropped caller,
        // just like ordered history commits. Check cancellation again after lock
        // admission; nothing is published until persistence succeeds.
        let publication_tasks = session.terminal_tasks.clone();
        let observer = Arc::clone(&session);
        let observed_turn = Arc::clone(&turn);
        let (mut output, gap) = publication_tasks.spawn(async move {
            // Session-local bookkeeping must not queue a repository-wide writer.
            // Keep this owner gate until durable commit AND client publication
            // finish; the state mutex alone does not order events.
            let _publication = tokio::select! {
                guard = session.services.plan_store.publication_guard() => guard,
                _ = cancellation_token.cancelled() => return Err(no_effects(
                    "update_plan was cancelled before publication admission; no changes were made".into(),
                )),
            };
            // A queued plan call may have passed router admission before the
            // same turn sealed its final receipt under this publication gate.
            if turn
                .extension_data
                .get::<crate::agent::task_coordinator::AuthoredReceiptSealed>()
                .is_some()
            {
                return Err(no_effects(
                    "update_plan cannot publish after this turn sealed its receipt; no changes were made".into(),
                ));
            }
            // Keep the accepted input of new work, not its checklist summary.
            // Incremental status updates add no input.
            let cancelled = || no_effects(
                "update_plan was cancelled before durable publication; no changes were made".into(),
            );
            let needs_scope_inputs = cancellation_token.run_until_cancelled(
                session.services.plan_store.tool_needs_scope_inputs(&requested_args),
            ).await.ok_or_else(cancelled)?;
            let mut previous_items = None;
            let scope_guard = if needs_scope_inputs {
                let (guard, inputs) = tokio::select! {
                    result = session.plan_scope_inputs(&turn.sub_id, requested_args.quoted_words()) => result.map_err(|error|
                        no_effects(format!("the user's inputs could not be read: {error}; no changes were made")))?,
                    _ = cancellation_token.cancelled() => return Err(cancelled()),
                };
                if !turn.session_source.is_non_root_agent() {
                    requested_args.bind_proposal(&inputs, proposal::group).map_err(no_effects)?;
                }
                if !turn.session_source.is_non_root_agent() && let Some(plan) = &requested_args.plan {
                    previous_items = inputs.preceding_answer().and_then(|answer| {
                        Some((answer.to_owned(), proposal::untracked_items(answer, plan.len())?))
                    });
                }
                requested_args.scope_inputs = Some(inputs);
                Some(guard)
            } else {
                None
            };
            let mutation_revision = cancellation_token
                .run_until_cancelled(tracker.lock())
                .await
                .ok_or_else(cancelled)?
                .current_mutation_revision();
            requested_args.bind_closure_scope(
                &turn.sub_id, step_context.user_intent_epoch, mutation_revision,
            );
            let requested_resolve = requested_args.requested_resolve().to_vec();
            let staged = cancellation_token.run_until_cancelled(
                session.services.plan_store.stage_tool(requested_args),
            ).await.ok_or_else(cancelled)?.map_err(no_effects)?;
            if cancellation_token.is_cancelled() {
                return Err(cancelled());
            }
            if staged.update.effect == PlanUpdateEffect::AlreadySatisfied
                && session.input_queue.admit_code_mode_tool(step_context.user_intent_epoch, || ()).is_err()
            {
                return Err(no_effects(
                    "stale plan revision; user intent changed; no changes were made".into(),
                ));
            }
            // Observe the proposed closures without registering anything until
            // this exact stage commits. The stage already holds the plan lock.
            let closing = staged.newly_completed_spawns(&session.thread_id.to_string())
                .map(|binding| crate::session::candidate::Delivery::Spawn(binding.assignment_id))
                .collect::<Vec<_>>();
            let output = PlanToolOutput {
                changed: staged.changed_step_states(),
                current_plan: staged.update.current.clone(),
                effect: staged.update.effect,
                revision: staged.revision().to_owned(),
                lineage: staged.update.lineage.clone(),
                resolve_skipped: requested_resolve.into_iter()
                    .filter(|id| staged.update.lineage.is_delegation_row(id))
                    .collect(),
                delegations: Default::default(),
                previous_answer: previous_items
                    .filter(|(answer, _)| {
                        !staged.update.effect.keeps_steps() && !staged.update.lineage.has_proposal_from(answer)
                    })
                    .filter(|_| {
                        let mut first = false;
                        turn.extension_data.get_or_init(|| {
                            first = true;
                            proposal::PreviousAnswerShown
                        });
                        first
                    })
                    .map(|(_, items)| items),
                later_messages: staged.later_messages.clone()
                    .filter(|_| !turn.session_source.is_non_root_agent()),
                verification_gap: None,
                gap_holds_answer: false,
            };
            // A missing run is reported with the receipt. It never refuses the update:
            // the finished answer is what gets asked about it.
            let closes_plan = !turn.session_source.is_non_root_agent() && output.all_steps_completed();
            let gap = if closes_plan {
                cancellation_token.run_until_cancelled(
                    crate::session::candidate::plan_gap(
                        &session, &turn, &tracker, step_context.user_intent_epoch, &output.lineage, &closing,
                    ),
                ).await.ok_or_else(cancelled)?
            } else {
                None
            };
            if !staged.needs_publication() {
                if closes_plan {
                    turn.extension_data.get_or_init(|| crate::session::candidate::PlanObserved);
                }
                return Ok((output, gap));
            }
            let snapshot = staged.snapshot_item();
            // Even a no-op may retry earlier failed publication or replace a
            // checkpoint with incomplete lineage.
            session
                .persist_rollout_items_then_sync(&[
                    codex_protocol::protocol::RolloutItem::ResponseItem(snapshot),
                ])
                .await
                .map_err(|error| FunctionCallError::RespondToModel(format!(
                    "durable plan publication failed: {error}; the previous plan and revision are unchanged"
                )))?;
            let update = crate::session::candidate::commit_published(staged, &turn, &closing);
            drop(scope_guard);
            if closes_plan {
                turn.extension_data.get_or_init(|| crate::session::candidate::PlanObserved);
            }
            if !update.lineage.obligation_summary(&update.current).unresolved.is_empty() {
                // Reuse turn-local state; a later resolution must not discard an
                // already finalized candidate before the terminal owner accepts it.
                let _ = turn.extension_data.get_or_init(
                    crate::output_item_completion::DeferredFinalOutput::default,
                );
            }
            match update.effect {
                PlanUpdateEffect::Initial => turn.turn_timing_state.record_initial_plan_generation(),
                PlanUpdateEffect::StructuralRevision => {
                    turn.turn_timing_state.record_plan_revision_generation()
                }
                PlanUpdateEffect::StatusOnly
                | PlanUpdateEffect::ExplanationOnly
                | PlanUpdateEffect::NoOp
                | PlanUpdateEffect::AlreadySatisfied => {}
            }
            session
                .send_event(turn.as_ref(), EventMsg::PlanUpdate(output.current_plan.clone()))
                .await;

            Ok((output, gap))
        }).await.map_err(|error| FunctionCallError::RespondToModel(format!(
            "plan publication task failed: {error}"
        )))??;

        // Observe once for both output forms, after releasing the plan guard.
        // A failed observation cannot undo a published update.
        if let Some(gap) = &gap {
            output.verification_gap = Some(gap.notice(&observer, &observed_turn).await);
            output.gap_holds_answer = gap.holds_answer(&observed_turn);
        }
        if output.all_steps_completed() {
            let open = output.lineage.obligation_summary(&output.current_plan).unresolved;
            output.delegations = observer.observe_plan_delegations(&output.lineage, &open).await;
        }
        Ok(boxed_tool_output(output))
    }
}

impl CoreToolRuntime for PlanHandler {
    fn check_arguments(&self, arguments: &str) -> Option<Result<(), ToolFailure>> {
        Some(decoded_by::<PlanToolArgs>(arguments))
    }

    fn delegates_workspace_admission(&self) -> bool {
        // Publication is admitted by PlanStore, not by a workspace lease.
        true
    }

    fn reported_effects_action(&self, result: &JsonValue) -> Option<&'static str> {
        if result["effect"] == serde_json::json!(PlanUpdateEffect::AlreadySatisfied) {
            return Some(USE_OBSERVED_PLAN_REVISION);
        }
        result.get("current_plan").map(|_| crate::tools::parallel::REUSE_COMMITTED_RESULT)
    }

    fn terminal_failure_reuse(&self) -> crate::tools::registry::TerminalFailureReuse {
        crate::tools::registry::TerminalFailureReuse::RequestRevisionAndJsonSyntax
    }

    fn waits_for_runtime_cancellation(&self) -> bool {
        true
    }

    fn cancellation_requires_commit_barrier(&self) -> bool {
        true
    }
}
