use crate::FunctionCallError;
use crate::plan_store::PlanToolArgs;
use crate::plan_store::PlanToolResponse;
use crate::plan_store::PlanUpdateEffect;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::plan_spec::create_update_plan_tool;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use codex_protocol::config_types::ModeKind;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::plan_tool::UpdatePlanArgs;
use codex_protocol::protocol::EventMsg;
use codex_tools::JsonToolOutput;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde_json::Value as JsonValue;
use std::sync::Arc;

#[derive(Default)]
pub struct PlanHandler;

pub struct PlanToolOutput {
    status_receipt: Option<JsonValue>,
    current_plan: UpdatePlanArgs,
    effect: PlanUpdateEffect,
    lineage: crate::plan_store::PlanLineage,
}

const PLAN_UPDATED_MESSAGE: &str = "Plan updated";
const PLAN_UNCHANGED_MESSAGE: &str = "Plan unchanged";

impl PlanToolOutput {
    fn response_result(&self) -> JsonValue {
        if let Some(receipt) = &self.status_receipt { return receipt.clone(); }
        let mut response = self.response_with_lineage(false);
        if let Some(fields) = response.as_object_mut() {
            // This is a display projection, not a full replay authority.
            fields.insert("pinned_requirements".into(), serde_json::json!(self.lineage.pinned_requirements()));
            let inventory = self.lineage.inventory();
            if !inventory.is_empty() {
                fields.insert("inventory".into(), serde_json::json!(inventory));
            }
            let remaining = self.lineage.remaining_requirements(&self.current_plan);
            if !remaining.is_empty() {
                fields.insert("remaining_requirements".into(), serde_json::json!(remaining));
            }
        }
        response
    }

    fn durable_response(&self) -> JsonValue {
        self.response_with_lineage(true)
    }

    fn response_with_lineage(&self, lineage_complete: bool) -> JsonValue {
        serde_json::json!(PlanToolResponse {
            obligations: self.lineage.obligation_summary(&self.current_plan),
            completion_authority: crate::plan_store::checklist_completion_authority(),
            lineage: if lineage_complete {
                self.lineage.compact_for_plan(&self.current_plan)
            } else {
                crate::plan_store::PlanLineage::default()
            },
            lineage_complete,
            revision: crate::plan_store::plan_revision_with_lineage(
                Some(&self.current_plan),
                &self.lineage
            ),
            step_ids: self
                .current_plan
                .plan
                .iter()
                .map(|item| self.lineage.step_id(&item.step))
                .collect(),
            message: self.message().to_string(),
            effect: self.effect.as_str().to_string(),
            no_progress: self.effect.is_no_progress(),
            current_plan: self.current_plan.clone(),
        })
    }

    fn message(&self) -> &'static str {
        match self.effect {
            PlanUpdateEffect::NoOp => PLAN_UNCHANGED_MESSAGE,
            PlanUpdateEffect::AlreadySatisfied => "Plan update already satisfied",
            PlanUpdateEffect::Initial
            | PlanUpdateEffect::StructuralRevision
            | PlanUpdateEffect::StatusOnly => PLAN_UPDATED_MESSAGE,
        }
    }
}





impl ToolOutput for PlanToolOutput {
    fn log_preview(&self) -> String {
        self.message().to_string()
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn sampling_request_signal(&self) -> Option<JsonValue> {
        // Preserve the tool-outcome bookkeeping signal without prompting for
        // checklist reconciliation.
        Some(serde_json::json!({
            "kind": "plan_update",
            "plan": self.current_plan,
            "effect": self.effect.as_str(),
            "revision": crate::plan_store::plan_revision_with_lineage(Some(&self.current_plan), &self.lineage),
            "no_progress": self.effect.is_no_progress(),
        }))
    }

    fn to_response_item(&self, call_id: &str, _payload: &ToolPayload) -> ResponseInputItem {
        let mut output = FunctionCallOutputPayload::from_text(self.response_result().to_string());
        output.success = Some(true);

        ResponseInputItem::FunctionCallOutput {
            call_id: call_id.to_string(),
            output,
        }
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        self.response_result()
    }
}

impl ToolExecutor<ToolInvocation> for PlanHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("update_plan")
    }

    fn spec(&self) -> ToolSpec {
        create_update_plan_tool()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl PlanHandler {
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "session-local publication gate must order durable persistence, state commit, and client events; releasing it early can reorder plan revisions"
    )]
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
                return Err(no_effects(
                    "update_plan handler received unsupported payload".to_string(),
                ));
            }
        };

        if invocation.step_context.turn.collaboration_mode.mode == ModeKind::Plan {
            return Err(no_effects(
                "update_plan is a TODO/checklist tool and is not allowed in Plan mode".to_string(),
            ));
        }

        let mut arguments: JsonValue = serde_json::from_str(arguments).map_err(|error| {
            no_effects(format!("failed to parse function arguments: {error}"))
        })?;
        if let Some(args) = arguments.as_object_mut().and_then(|args| args.remove("report_blocked")) {
            let expected_revision = arguments.as_object().filter(|args| args.len() == 1)
                .and_then(|args| args.get("expected_revision"))
                .and_then(JsonValue::as_str)
                .ok_or_else(|| no_effects("provide report_blocked and expected_revision without checklist edits or measurements".into()))?;
            let args = serde_json::from_value(args)
                .map_err(|error| no_effects(format!("invalid report_blocked: {error}")))?;
            let result = crate::session::turn_execution::report_blocked_prerequisite(
                &invocation, expected_revision, args,
            ).await.map_err(no_effects)?;
            return Ok(boxed_tool_output(JsonToolOutput::new(result)));
        }
        let ToolInvocation {
            session,
            step_context,
            cancellation_token,
            tracker,
            ..
        } = invocation;
        let turn = Arc::clone(&step_context.turn);
        let status_v1 = match arguments.as_object_mut().and_then(|obj| obj.remove("receipt")) {
            None => false,
            Some(value) if value.as_str() == Some("status_v1") => true,
            Some(_) => return Err(no_effects("unknown plan receipt format".into())),
        };
        let measurements = arguments.as_object_mut().and_then(|arguments| arguments.remove("measurements"))
            .map(|packet| turn.turn_timing_state.validate_measurement_annotations(&packet))
            .transpose().map_err(no_effects)?;
        let mut requested_args =
            serde_json::from_value::<PlanToolArgs>(arguments).map_err(|error| {
                no_effects(format!(
                    "failed to parse function arguments: {error}"
                ))
            })?;
        requested_args.sampling_revision = step_context.plan_sampling_revision.clone();
        requested_args.anchor_work_input =
            turn.config.features.enabled(codex_features::Feature::Kd4Runtime);
        if usize::from(requested_args.plan.is_some()) + usize::from(requested_args.set.is_some())
            + usize::from(!requested_args.pin.is_empty())
            + usize::from(requested_args.inventory.is_some()) != 1 {
            return Err(no_effects(
                "provide exactly one of plan, set, a nonempty pin or inventory".to_string(),
            ));
        }
        if requested_args.inventory.as_ref().is_some_and(|inventory| inventory.has_worker_evidence())
            && turn.session_source.get_agent_path().is_some_and(|path| !path.is_root())
        {
            return Err(no_effects("worker evidence inventory is only available on the root thread".into()));
        }
        let active = requested_args
            .plan
            .iter()
            .flatten()
            .enumerate()
            .filter(|(_, item)| item.status == codex_protocol::plan_tool::StepStatus::InProgress)
            .map(|(index, item)| {
                format!(
                    "index {index} {}",
                    crate::plan_store::quoted_step(&item.step)
                )
            })
            .collect::<Vec<_>>();
        if active.len() > 1 {
            // Name the conflicting steps; the bare rule left callers guessing.
            return Err(no_effects(format!(
                "update_plan permits at most one in_progress step at a time; no changes were made. This plan marks {} steps in_progress: {}. Keep exactly one in_progress and mark each other step completed if it is finished or pending if it is not",
                active.len(),
                active.join("; ")
            )));
        }
        if cancellation_token.is_cancelled() {
            return Err(no_effects(
                "update_plan was cancelled before the plan update began".to_string(),
            ));
        }
        // Own the accepted publication through cancellation or a dropped caller,
        // just like ordered history commits. Check cancellation again after lock
        // admission; nothing is published until persistence succeeds.
        let publication_tasks = session.terminal_tasks.clone();
        publication_tasks.spawn(async move {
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
            if let Some(packet) = measurements.as_ref() {
                turn.turn_timing_state.validate_dependency_annotation_capacity(packet)
                    .map_err(no_effects)?;
            }
            // Anchor new work to accepted input, not to its checklist summary.
            // Incremental status updates keep the existing input anchors.
            let scope_guard = if session.services.plan_store.tool_needs_scope_inputs(&requested_args).await {
                let (guard, inputs) = tokio::select! {
                    result = session.plan_scope_inputs_for_turn(
                        requested_args.anchor_work_input.then_some(turn.sub_id.as_str()),
                    ) => result.map_err(|error|
                        no_effects(format!("scope authorization unavailable: {error}; no changes were made")))?,
                    _ = cancellation_token.cancelled() => return Err(no_effects(
                        "update_plan was cancelled before scope authorization; no changes were made".into(),
                    )),
                };
                requested_args.scope_inputs = Some(inputs);
                Some(guard)
            } else {
                None
            };
            if let Some(inventory) = &requested_args.inventory {
                for (index, call_id) in inventory.validation_receipts().enumerate() {
                    if index == 8 {
                        return Err(no_effects("cite at most eight native validation receipts per inventory update".into()));
                    }
                    use crate::session::turn_execution::{
                        load_plan_validation_receipt, verify_plan_validation_receipt,
                    };
                    let Some(proof) = load_plan_validation_receipt(&session, &turn, call_id).await else {
                        continue;
                    };
                    let result = verify_plan_validation_receipt(&turn, &proof, &proof.argv)
                        .await.map(|()| proof.argv).map_err(str::to_owned);
                    requested_args.validated_receipts.insert(call_id.to_string(), result);
                }
            }
            // Keep a guarded task-store observation current through durable
            // plan publication. This locks no task-store state on other paths.
            let worker_proof_guard = if let Some(inventory) = &requested_args.inventory {
                let mut targets = inventory.worker_proofs();
                if let Some(target) = targets.next().cloned() {
                    if targets.next().is_some() {
                        return Err(no_effects("cite at most one sealed worker proof per inventory update".into()));
                    }
                    let control = &session.services.agent_control;
                    let coordinator = control.task_coordinator();
                    let root = control.session_id().to_string();
                    if coordinator.root_session_id().as_deref() != Some(root.as_str()) {
                        return Err(no_effects("worker proof requires this root's durable task store".into()));
                    }
                    let store = coordinator.store()
                        .ok_or_else(|| no_effects("worker proof requires initialized durable coordination".into()))?;
                    let cwd = turn.environments.single_local_environment_cwd()
                        .ok_or_else(|| no_effects("worker proof requires a local root workspace".into()))?;
                    let cwd = cwd.to_path_buf();
                    let repository = codex_git_utils::get_git_repo_root(&cwd).unwrap_or(cwd);
                    let (verified, guard) = store.guard_plan_worker_proof(&root, &repository, &target)
                        .await.map_err(|error| no_effects(format!("cannot bind sealed worker proof: {error}")))?;
                    requested_args.verified_worker_proof = Some(verified);
                    Some(guard)
                } else { None }
            } else { None };
            let mutation_revision = tracker.lock().await.current_mutation_revision();
            if measurements.is_none() {
                requested_args.bind_closure_scope(
                    &turn.sub_id, step_context.user_intent_epoch, mutation_revision,
                );
            }
            let cites_native_validation = !requested_args.validated_receipts.is_empty();
            let staged = session
                .services
                .plan_store
                .stage_tool(requested_args)
                .await
                .map_err(no_effects)?;
            if cancellation_token.is_cancelled() {
                return Err(no_effects(
                    "update_plan was cancelled before durable publication; no changes were made".into(),
                ));
            }
            if staged.update.effect == PlanUpdateEffect::AlreadySatisfied
                && session.input_queue.admit_code_mode_tool(step_context.user_intent_epoch, || ()).is_err()
            {
                return Err(no_effects(
                    "stale plan revision; user intent changed; no changes were made".into(),
                ));
            }
            crate::session::turn_execution::check_exact_read_plan_closure(
                turn.as_ref(),
                &staged,
                step_context.user_intent_epoch,
                mutation_revision,
            ).map_err(no_effects)?;
            let status_receipt = (status_v1 && staged.update.effect == PlanUpdateEffect::StatusOnly).then(|| {
                let update = &staged.update;
                serde_json::json!({
                    "receipt": "status_v1", "effect": update.effect.as_str(),
                    "revision": crate::plan_store::plan_revision_with_lineage(Some(&update.current), &update.lineage),
                    "changed": staged.changed_step_states(),
                    "unresolved": update.lineage.obligation_summary(&update.current).unresolved,
                    "completion_authority": crate::plan_store::checklist_completion_authority(),
                })
            });
            let output = PlanToolOutput {
                status_receipt,
                current_plan: staged.update.current.clone(),
                effect: staged.update.effect,
                lineage: staged.update.lineage.clone(),
            };
            if !staged.needs_publication() {
                if let Some(measurements) = measurements {
                    turn.turn_timing_state.record_measurement_annotations(measurements);
                }
                return Ok(boxed_tool_output(output));
            }
            let response = output.durable_response();
            // Even a no-op may retry an earlier failed publication or migrate a
            // legacy snapshot that had no requirement lineage.
            session
                .persist_rollout_items_then_sync(&[
                    codex_protocol::protocol::RolloutItem::ResponseItem(
                        crate::plan_store::plan_snapshot_item(&response),
                    ),
                ])
                .await
                .map_err(|error| FunctionCallError::RespondToModel(format!(
                    "durable plan publication failed: {error}; the previous plan and revision are unchanged"
                )))?;
            let update = staged.commit_published();
            drop(worker_proof_guard);
            if let Some(measurements) = measurements {
                turn.turn_timing_state.record_measurement_annotations(measurements);
            }
            drop(scope_guard);
            if turn.config.features.enabled(codex_features::Feature::Kd4Runtime)
                && (cites_native_validation
                    || !update.lineage.obligation_summary(&update.current).unresolved.is_empty())
            {
                // Reuse turn-local state; a later resolution must not discard an
                // already finalized candidate before the terminal owner accepts it.
                let _ = turn.extension_data.get_or_init(
                    crate::stream_events_utils::DeferredFinalOutput::default,
                );
            }
            match update.effect {
                PlanUpdateEffect::Initial => turn.turn_timing_state.record_initial_plan_generation(),
                PlanUpdateEffect::StructuralRevision => {
                    turn.turn_timing_state.record_plan_revision_generation()
                }
                PlanUpdateEffect::StatusOnly | PlanUpdateEffect::NoOp | PlanUpdateEffect::AlreadySatisfied => {}
            }
            session
                .send_event(turn.as_ref(), EventMsg::PlanUpdate(output.current_plan.clone()))
                .await;

            Ok(boxed_tool_output(output))
        }).await.map_err(|error| FunctionCallError::RespondToModel(format!(
            "plan publication task failed: {error}"
        )))?
    }
}

impl CoreToolRuntime for PlanHandler {
    fn delegates_workspace_admission(&self) -> bool {
        // Publication is admitted by PlanStore, not by a workspace lease.
        true
    }

    fn cancellation_recovery(
        &self,
        result: Option<&JsonValue>,
        error: Option<&str>,
    ) -> crate::tools::context::ToolEffectRecovery {
        if let Some(observation) = result.filter(|value| value["effect"] == "already_satisfied") {
            return crate::tools::context::ToolEffectRecovery {
                committed_effects: Vec::new(),
                uncertain_effects: Vec::new(),
                safe_next_actions: vec!["Use the observed plan revision; do not replay the stale write.".into()],
                observed_result: Some(observation.clone()),
            };
        }
        match result.filter(|value| value.get("current_plan").is_some() || value.get("receipt").and_then(JsonValue::as_str) == Some("status_v1")) {
            Some(result) => crate::tools::context::ToolEffectRecovery::committed(result.clone()),
            None => crate::tools::context::ToolEffectRecovery::unknown(result, error),
        }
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

