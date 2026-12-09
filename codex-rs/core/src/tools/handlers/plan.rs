use crate::FunctionCallError;
use crate::plan_store::PlanToolArgs;
use crate::plan_store::PlanToolResponse;
use crate::plan_store::PlanUpdateEffect;
use crate::tools::context::ToolCallSource;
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
use futures::StreamExt;
use serde_json::Value as JsonValue;
use std::collections::BTreeSet;
use std::sync::Arc;

#[derive(Default)]
pub struct PlanHandler;

#[derive(Default)]
struct DirectInventorySelection {
    required: BTreeSet<String>,
    dispositions: BTreeSet<String>,
}

impl DirectInventorySelection {
    fn from_request(inventory: &serde_json::Map<String, JsonValue>) -> Self {
        let ids = |key: &str| {
            inventory
                .get(key)
                .and_then(JsonValue::as_array)
                .into_iter()
                .flatten()
                .filter_map(|row| row.get("id").and_then(JsonValue::as_str))
                .map(str::to_owned)
                .collect()
        };
        Self {
            required: ids("required"),
            dispositions: ids("dispositions"),
        }
    }
}

pub struct PlanToolOutput {
    status_receipt: Option<JsonValue>,
    full_v1: bool,
    direct_inventory_summary: Option<DirectInventorySelection>,
    current_plan: UpdatePlanArgs,
    effect: PlanUpdateEffect,
    revision: String,
    lineage: Arc<crate::plan_store::PlanLineage>,
}

const PLAN_UPDATED_MESSAGE: &str = "Plan updated";
const PLAN_UNCHANGED_MESSAGE: &str = "Plan unchanged";
const MAX_VALIDATION_RECEIPTS: usize = 8;
const MAX_WORKER_PROOFS: usize = codex_agent_task_store::LocalAgentTaskStore::MAX_PLAN_WORKER_PROOFS;
const VALIDATION_RECEIPT_CONCURRENCY: usize = 2;

impl PlanToolOutput {
    fn response_result(&self, direct_inventory_summary: Option<&DirectInventorySelection>) -> JsonValue {
        if let Some(receipt) = &self.status_receipt {
            return receipt.clone();
        }
        let view = self.response_view();
        let step_revisions = self.full_v1.then(|| {
            view.step_ids
                .iter()
                .map(|id| (id, self.lineage.step_revision(id)))
                .collect::<std::collections::BTreeMap<_, _>>()
        });
        let mut response = serde_json::json!(view);
        if let Some(fields) = response.as_object_mut() {
            // This is a display projection, not a full replay authority.
            if let Some(step_revisions) = step_revisions {
                fields.insert("receipt".into(), serde_json::json!("full_v1"));
                fields.insert("step_revisions".into(), serde_json::json!(step_revisions));
            }
            fields.insert("pinned_requirements".into(), serde_json::json!(self.lineage.pinned_requirements()));
            let (inventory, omitted) = match direct_inventory_summary {
                Some(requested) => self
                    .lineage
                    .direct_inventory(&requested.required, &requested.dispositions),
                None => (self.lineage.inventory(), false),
            };
            if omitted {
                fields.insert("receipt".into(), serde_json::json!("summary_v1"));
            }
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

    fn response_view(&self) -> PlanToolResponse {
        PlanToolResponse {
            obligations: self.lineage.obligation_summary(&self.current_plan),
            completion_authority: crate::plan_store::checklist_completion_authority(),
            lineage: crate::plan_store::PlanLineage::default(),
            lineage_complete: false,
            revision: self.revision.clone(),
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
        }
    }

    fn message(&self) -> &'static str {
        match self.effect {
            PlanUpdateEffect::NoOp => PLAN_UNCHANGED_MESSAGE,
            PlanUpdateEffect::AlreadySatisfied => "Plan update already satisfied",
            PlanUpdateEffect::Initial
            | PlanUpdateEffect::StructuralRevision
            | PlanUpdateEffect::StatusOnly
            | PlanUpdateEffect::ExplanationOnly => PLAN_UPDATED_MESSAGE,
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
            "revision": self.revision,
            "no_progress": self.effect.is_no_progress(),
        }))
    }

    fn to_response_item(&self, call_id: &str, _payload: &ToolPayload) -> ResponseInputItem {
        let mut output = FunctionCallOutputPayload::from_text(
            self.response_result(self.direct_inventory_summary.as_ref())
                .to_string(),
        );
        output.success = Some(true);

        ResponseInputItem::FunctionCallOutput {
            call_id: call_id.to_string(),
            output,
        }
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        self.response_result(None)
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
            source,
            ..
        } = invocation;
        let turn = Arc::clone(&step_context.turn);
        let receipt = arguments.as_object_mut().and_then(|obj| obj.remove("receipt"));
        let (status_v1, full_v1) = match receipt.as_ref().map(JsonValue::as_str) {
            None => (false, false),
            Some(Some("status_v1")) => (true, false),
            Some(Some("full_v1")) => (false, true),
            _ => return Err(no_effects("unknown plan receipt format".into())),
        };
        // Direct routine receipts retain the full checklist for history
        // projection, but need not replay every unrelated inventory row.
        // These IDs only select output after the store validates and stages it.
        let direct_inventory_summary = if receipt.is_none() && source == ToolCallSource::Direct {
            if let Some(inventory) = arguments.get("inventory").and_then(JsonValue::as_object) {
                Some(DirectInventorySelection::from_request(inventory))
            } else if arguments.get("set").is_some_and(JsonValue::is_array) {
                Some(DirectInventorySelection::default())
            } else {
                None
            }
        } else {
            None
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
        requested_args.validate_operation().map_err(no_effects)?;
        if requested_args.inventory.as_ref().is_some_and(|inventory| inventory.has_worker_evidence())
            && turn.session_source.get_agent_path().is_some_and(|path| !path.is_root())
        {
            return Err(no_effects("worker evidence inventory is only available on the root thread".into()));
        }
        if let Some(inventory) = &requested_args.inventory {
            if inventory.validation_receipts().take(MAX_VALIDATION_RECEIPTS + 1).count()
                > MAX_VALIDATION_RECEIPTS
            {
                return Err(no_effects("cite at most eight native validation receipts per inventory update".into()));
            }
            if inventory.worker_proofs().take(MAX_WORKER_PROOFS + 1).count() > MAX_WORKER_PROOFS {
                return Err(no_effects(format!(
                    "cite at most {MAX_WORKER_PROOFS} sealed worker proofs per inventory update"
                )));
            }
        }
        if let Some(plan) = &requested_args.plan {
            PlanToolArgs::validate_full_plan_in_progress(plan).map_err(no_effects)?;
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
                turn.turn_timing_state.validate_measurement_annotation_capacity(packet)
                    .map_err(no_effects)?;
            }
            // Anchor new work to accepted input, not to its checklist summary.
            // Incremental status updates keep the existing input anchors.
            let cancelled = || no_effects(
                "update_plan was cancelled before durable publication; no changes were made".into(),
            );
            let needs_scope_inputs = cancellation_token.run_until_cancelled(
                session.services.plan_store.tool_needs_scope_inputs(&requested_args),
            ).await.ok_or_else(cancelled)?;
            let scope_guard = if needs_scope_inputs {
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
                // Old snapshots may have a typed follow-up ownership row in
                // the task store but no native marker in the sender plan.
                // Resolve the actual inventory key before taking that fence.
                let coordinator = session.services.agent_control.task_coordinator();
                if let (Some(store), Some(root)) = (coordinator.store(), coordinator.root_session_id()) {
                    let sender = session.thread_id.to_string();
                    let ids = cancellation_token.run_until_cancelled(
                        session.services.plan_store.closing_delegation_ids(inventory)
                    ).await.ok_or_else(cancelled)?;
                    for id in ids {
                        let owned = cancellation_token.run_until_cancelled(
                            store.owns_followup_coverage(&root, &sender, &id)
                        ).await.ok_or_else(cancelled)?
                            .map_err(|error| no_effects(format!("cannot resolve native follow-up ownership: {error}; no changes were made")))?;
                        if owned {
                            return Err(no_effects(format!(
                                "inventory ID {id:?}: exact native follow-up settlement is owner-managed; no changes were made"
                            )));
                        }
                    }
                }

                use crate::session::turn_execution::load_plan_validation_receipt;
                use crate::session::turn_execution::verify_plan_validation_receipt;

                let receipt_ids: Vec<_> = inventory.validation_receipts().map(str::to_owned).collect();
                // Each check authenticates one immutable receipt and reads its
                // live inputs independently. Keep admission and final plan CAS
                // ordered, but overlap a bounded number of these read-only checks.
                let session = session.as_ref();
                let turn = turn.as_ref();
                let receipts = futures::stream::iter(receipt_ids.into_iter().enumerate())
                    .map(|(index, call_id)| async move {
                        let result = match load_plan_validation_receipt(session, turn, &call_id).await {
                            Ok(proof) => verify_plan_validation_receipt(turn, &proof, &proof.argv)
                                .await
                                .map(|()| proof.argv)
                                .map_err(str::to_owned),
                            Err(error) => Err(error.model_reason().to_owned()),
                        };
                        (index, (call_id, result))
                    })
                    .buffer_unordered(VALIDATION_RECEIPT_CONCURRENCY)
                    .collect::<Vec<_>>();
                let mut receipts = cancellation_token
                    .run_until_cancelled(receipts)
                    .await
                    .ok_or_else(cancelled)?;
                receipts.sort_unstable_by_key(|(index, _)| *index);
                requested_args.validated_receipts =
                    receipts.into_iter().map(|(_, receipt)| receipt).collect();
            }
            // Keep a guarded task-store observation current through durable
            // plan publication. This locks no task-store state on other paths.
            let worker_proof_guard = if let Some(inventory) = &requested_args.inventory {
                let targets = inventory.worker_proofs().cloned().collect::<Vec<_>>();
                if !targets.is_empty() {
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
                    let (verified, guard) = cancellation_token.run_until_cancelled(
                        store.guard_plan_worker_proofs(&root, &repository, &targets),
                    ).await.ok_or_else(cancelled)?
                        .map_err(|error| no_effects(format!("cannot bind sealed worker proof: {error}")))?;
                    requested_args.verified_worker_proofs = verified;
                    Some(guard)
                } else { None }
            } else { None };
            let mutation_revision = cancellation_token
                .run_until_cancelled(tracker.lock())
                .await
                .ok_or_else(cancelled)?
                .current_mutation_revision();
            if measurements.is_none() {
                requested_args.bind_closure_scope(
                    &turn.sub_id, step_context.user_intent_epoch, mutation_revision,
                );
            }
            let cites_native_validation = !requested_args.validated_receipts.is_empty();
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
            cancellation_token.run_until_cancelled(
                crate::session::turn_execution::check_exact_read_plan_closure(
                    &step_context, &staged, mutation_revision,
                ),
            ).await.ok_or_else(cancelled)?.map_err(no_effects)?;
            let status_receipt = (status_v1
                && (staged.update.effect == PlanUpdateEffect::StatusOnly
                    || staged.update.effect.is_no_progress()))
            .then(|| {
                let update = &staged.update;
                let changed = if update.effect == PlanUpdateEffect::StatusOnly {
                    staged.changed_step_states()
                } else {
                    Vec::new()
                };
                serde_json::json!({
                    "receipt": "status_v1", "effect": update.effect.as_str(),
                    "revision": staged.revision(),
                    "changed": changed,
                    "unresolved": update.lineage.obligation_summary(&update.current).unresolved,
                    "completion_authority": crate::plan_store::checklist_completion_authority(),
                })
            });
            let output = PlanToolOutput {
                status_receipt,
                full_v1,
                direct_inventory_summary,
                current_plan: staged.update.current.clone(),
                effect: staged.update.effect,
                revision: staged.revision().to_owned(),
                lineage: staged.update.lineage.clone(),
            };
            if !staged.needs_publication() {
                if let Some(measurements) = measurements {
                    turn.turn_timing_state.record_measurement_annotations(measurements);
                }
                return Ok(boxed_tool_output(output));
            }
            let snapshot = staged.snapshot_item();
            // Even a no-op may retry an earlier failed publication or migrate a
            // legacy snapshot that had no requirement lineage.
            session
                .persist_rollout_items_then_sync(&[
                    codex_protocol::protocol::RolloutItem::ResponseItem(snapshot),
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
                PlanUpdateEffect::StatusOnly
                | PlanUpdateEffect::ExplanationOnly
                | PlanUpdateEffect::NoOp
                | PlanUpdateEffect::AlreadySatisfied => {}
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


#[cfg(test)]
mod audit_plan_projection_tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn inventory_fixture(ids: &[&str]) -> PlanToolOutput {
        // Use the durable representation so legacy external IDs and native
        // delegation rows cannot accidentally be registered by a model write.
        let mut requirements = ids
            .iter()
            .map(|id| {
                let item = if *id == "active" {
                    serde_json::json!({"validation_argv": ["inspect", "π.rs"]})
                } else {
                    serde_json::json!({
                        "disposition": {"status": "no_defect", "evidence": "exact \"evidence\""}
                    })
                };
                (
                    format!("inventory:{id}"),
                    serde_json::json!({
                        "text": format!("exact text for {id}"),
                        "status": if *id == "active" { "pending" } else { "completed" },
                        "inventory": item,
                    }),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        for key in ["inventory:legacy", "inventory:host-delegation-not-inventory"] {
            requirements.insert(
                key.into(),
                serde_json::json!({
                    "text": "a non-inventory legacy row under the qualified key",
                    "status": "completed",
                }),
            );
        }
        let lineage =
            serde_json::from_value(serde_json::json!({"requirements": requirements})).unwrap();
        PlanToolOutput {
            status_receipt: None,
            full_v1: false,
            direct_inventory_summary: None,
            current_plan: UpdatePlanArgs {
                explanation: None,
                plan: Vec::new(),
            },
            effect: PlanUpdateEffect::StatusOnly,
            revision: "fixture-revision".into(),
            lineage: Arc::new(lineage),
        }
    }

    fn assert_direct_receipt(
        output: &mut PlanToolOutput,
        selection: DirectInventorySelection,
        expected_ids: &[&str],
    ) -> JsonValue {
        let payload = ToolPayload::Function {
            arguments: "{}".into(),
        };
        let full_host = output.code_mode_result(&payload);
        let full_inventory = full_host.get("inventory").and_then(JsonValue::as_object);

        // Build the expected wire payload by filtering the full view, using
        // the IDs resolved by the inventory write contract.
        let mut expected = serde_json::json!(output.response_view());
        expected["pinned_requirements"] = full_host["pinned_requirements"].clone();
        if full_inventory.map_or(0, serde_json::Map::len) != expected_ids.len() {
            expected["receipt"] = serde_json::json!("summary_v1");
        }
        if !expected_ids.is_empty() {
            let inventory = expected_ids
                .iter()
                .map(|id| (*id, full_inventory.unwrap()[*id].clone()))
                .collect::<std::collections::BTreeMap<_, _>>();
            expected["inventory"] = serde_json::json!(inventory);
        }
        if let Some(remaining) = full_host.get("remaining_requirements") {
            expected["remaining_requirements"] = remaining.clone();
        }

        output.direct_inventory_summary = Some(selection);
        let ResponseInputItem::FunctionCallOutput { output: wire, .. } =
            output.to_response_item("plan", &payload)
        else {
            panic!("update_plan must return a function output");
        };
        assert_eq!(wire.success, Some(true));
        assert_eq!(
            wire.body.to_text().as_deref(),
            Some(expected.to_string().as_str())
        );
        assert_eq!(
            output.code_mode_result(&payload).to_string(),
            full_host.to_string()
        );
        expected
    }

    #[test]
    fn targeted_receipt_preserves_exact_qualified_and_legacy_rows() {
        let mut output = inventory_fixture(&[
            "active",
            "existing",
            "inventory:existing",
            "inventory:legacy",
            "inventory:declared",
        ]);
        let request = serde_json::json!({
            "required": [{"id":"active"}, {"id":"existing"}, {"id":"inventory:declared"}],
            "dispositions": [{"id":"inventory:existing"},{"id":"inventory:legacy"}]
        });
        let result = assert_direct_receipt(
            &mut output,
            DirectInventorySelection::from_request(request.as_object().unwrap()),
            &[
                "active",
                "existing",
                "inventory:declared",
                "inventory:legacy",
            ],
        );
        assert_eq!(
            result["inventory"]["active"]["validation_argv"],
            serde_json::json!(["inspect", "π.rs"])
        );
        assert_eq!(
            result["obligations"]["unresolved"],
            serde_json::json!(["inventory:active"])
        );

        // With both rows present, a declaration still uses the literal
        // external ID, unlike a disposition's exact qualified ID.
        assert_direct_receipt(
            &mut output,
            DirectInventorySelection {
                required: ["inventory:existing".into()].into(),
                ..Default::default()
            },
            &["inventory:existing"],
        );
    }

    #[test]
    fn empty_full_and_delegation_receipts_keep_their_existing_shapes() {
        let mut empty = inventory_fixture(&[]);
        assert_direct_receipt(&mut empty, DirectInventorySelection::default(), &[]);
        let mut ordinary = inventory_fixture(&["one"]);
        let full = ordinary.response_result(None);
        assert_eq!(full["inventory"]["one"]["requirement"], "exact text for one");
        assert!(full.get("receipt").is_none());
        assert_direct_receipt(&mut ordinary, DirectInventorySelection::default(), &[]);
        let mut delegated = inventory_fixture(&["host-delegation-ticket", "one"]);
        assert_direct_receipt(
            &mut delegated,
            DirectInventorySelection::default(),
            &["host-delegation-ticket", "one"],
        );
        assert_direct_receipt(
            &mut delegated,
            DirectInventorySelection {
                required: ["one".into()].into(),
                ..Default::default()
            },
            &["one"],
        );
        assert_direct_receipt(
            &mut ordinary,
            DirectInventorySelection {
                required: ["one".into()].into(),
                ..Default::default()
            },
            &["one"],
        );

        ordinary.direct_inventory_summary = None;
        ordinary.full_v1 = true;
        let full_v1 = ordinary.response_result(None);
        assert_eq!(full_v1["receipt"], "full_v1");
        assert_eq!(full_v1["inventory"], full["inventory"]);
        assert!(full_v1["step_revisions"].is_object());
    }
}
