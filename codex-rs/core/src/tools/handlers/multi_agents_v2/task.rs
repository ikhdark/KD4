use super::*;
use crate::agent::task_capabilities::ColdReviewContext;
use crate::agent::task_capabilities::ColdReviewContextInput;
use crate::agent::task_capabilities::build_cold_review_context;
use codex_agent_task_store::AcceptanceCriterion;
use codex_agent_task_store::AgentGate;
use codex_agent_task_store::AgentReceipt;
use codex_agent_task_store::AgentRole;
use codex_agent_task_store::AgentStatusClaim;
use codex_agent_task_store::AgentTask;
use codex_agent_task_store::ArchitectureContractV1;
use codex_agent_task_store::AssignmentAdmissionOrigin;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::Attempt;
use codex_agent_task_store::AttemptAmendment;
use codex_agent_task_store::AttemptId;
use codex_agent_task_store::CompactHandoff;
use codex_agent_task_store::CriterionEvidenceKind;
use codex_agent_task_store::CriterionEvidenceRef;
use codex_agent_task_store::CriterionEvidenceRequirement;
use codex_agent_task_store::CriterionResult;
use codex_agent_task_store::CriterionStatus;
use codex_agent_task_store::DEFAULT_OBSERVATION_LIMIT;
use codex_agent_task_store::DeclaredChange;
use codex_agent_task_store::GateKind;
use codex_agent_task_store::GateStatus;
use codex_agent_task_store::MAX_OBSERVATION_LIMIT;
use codex_agent_task_store::ReceiptDraft;
use codex_agent_task_store::RelationKind;
use codex_agent_task_store::RiskDomain;
use codex_agent_task_store::StoreError;
use codex_agent_task_store::ValidationCall;
use codex_git_utils::get_git_repo_root;
use codex_protocol::ThreadId;
use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolSpec;
use serde_json::json;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

const GET_AGENT_TASK_TOOL: &str = "get_agent_task";
const SUBMIT_AGENT_RECEIPT_TOOL: &str = "submit_agent_receipt";
const SET_AGENT_GATE_TOOL: &str = "set_agent_gate";
const AMEND_AGENT_TASK_TOOL: &str = "amend_agent_task";
const WAIVE_AGENT_GATE_TOOL: &str = "waive_agent_gate";
const ABANDON_AGENT_TASK_TOOL: &str = "abandon_agent_task";

pub(crate) struct GetAgentTaskHandler;
pub(crate) use partial_result::GetAgentPartialResultHandler;
pub(crate) use partial_result::GroupAgentFindingsHandler;
pub(crate) use partial_result::PublishAgentPartialResultHandler;
pub(crate) struct SubmitAgentReceiptHandler;
pub(crate) struct SetAgentGateHandler;
pub(crate) struct AmendAgentTaskHandler;
pub(crate) struct WaiveAgentGateHandler;
pub(crate) struct AbandonAgentTaskHandler;

macro_rules! define_handler {
    ($handler:ident, $tool_name:expr, $spec:ident, $handle:ident, $parallel:expr) => {
        impl ToolExecutor<ToolInvocation> for $handler {
            fn tool_name(&self) -> ToolName {
                ToolName::plain($tool_name)
            }

            fn spec(&self) -> ToolSpec {
                $spec()
            }

            fn supports_parallel_tool_calls(&self) -> bool {
                $parallel
            }

            fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
                Box::pin($handle(invocation))
            }
        }

        impl CoreToolRuntime for $handler {
            fn matches_kind(&self, payload: &ToolPayload) -> bool {
                matches!(payload, ToolPayload::Function { .. })
            }
        }
    };
}

define_handler!(
    GetAgentTaskHandler,
    GET_AGENT_TASK_TOOL,
    get_agent_task_spec,
    handle_get_agent_task,
    true
);
define_handler!(
    SubmitAgentReceiptHandler,
    SUBMIT_AGENT_RECEIPT_TOOL,
    submit_agent_receipt_spec,
    handle_submit_agent_receipt,
    false
);
define_handler!(
    SetAgentGateHandler,
    SET_AGENT_GATE_TOOL,
    set_agent_gate_spec,
    handle_set_agent_gate,
    false
);
define_handler!(
    AmendAgentTaskHandler,
    AMEND_AGENT_TASK_TOOL,
    amend_agent_task_spec,
    handle_amend_agent_task,
    false
);
define_handler!(
    WaiveAgentGateHandler,
    WAIVE_AGENT_GATE_TOOL,
    waive_agent_gate_spec,
    handle_waive_agent_gate,
    false
);
define_handler!(
    AbandonAgentTaskHandler,
    ABANDON_AGENT_TASK_TOOL,
    abandon_agent_task_spec,
    handle_abandon_agent_task,
    false
);

async fn load_authorized_task(
    coordinator: &crate::agent::task_coordinator::AgentTaskCoordinator,
    _turn: &crate::session::turn_context::TurnContext,
    assignment_id: AssignmentId,
    observation_limit: usize,
    tool_name: &'static str,
) -> Result<AgentTask, FunctionCallError> {
    coordinator
        .get_agent_task(assignment_id, Some(observation_limit))
        .await
        .map_err(|error| task_store_error(tool_name, error))
}

async fn handle_get_agent_task(
    invocation: ToolInvocation,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    let ToolInvocation {
        session,
        step_context,
        payload,
        call_id,
        ..
    } = invocation;
    let turn = Arc::clone(&step_context.turn);
    let arguments = function_arguments(payload)?;
    let args: GetAgentTaskArgs = parse_arguments(&arguments)?;
    let assignment_id = parse_assignment_id(GET_AGENT_TASK_TOOL, &args.assignment_id)?;
    let observation_limit = args
        .observation_limit
        .unwrap_or(DEFAULT_OBSERVATION_LIMIT)
        .min(MAX_OBSERVATION_LIMIT);

    let coordinator = session.services.agent_control.task_coordinator();
    let caller_binding = coordinator.binding_for_turn(&turn);
    let exact_attempt = match args.attempt_id {
        Some(attempt_id) => Some(
            AttemptId::parse(&attempt_id)
                .map_err(|error| task_store_error(GET_AGENT_TASK_TOOL, error))?,
        ),
        None if args.compact_handoff == Some(true) => Some(
            coordinator.get_agent_task_authorization(assignment_id).await
                .map_err(|error| task_store_error(GET_AGENT_TASK_TOOL, error))?
                .current_attempt.attempt_id
        ),
        None => None,
    };
    if let Some(attempt_id) = exact_attempt {
        let authorization = coordinator.get_agent_task_authorization(assignment_id).await
            .map_err(|error| task_store_error(GET_AGENT_TASK_TOOL, error))?;
        let store = coordinator.store().ok_or_else(|| FunctionCallError::RespondToModel(
            "get_agent_task: task store is unavailable".into()))?;
        let (attempt, receipt) = store.get_agent_attempt(assignment_id, attempt_id).await
            .map_err(|error| match error {
                StoreError::InvalidAssignment(_) => FunctionCallError::structured(
                    codex_protocol::tool_failure::ToolFailure::handler_refusal(
                        codex_protocol::tool_failure::ToolFailureCode::InvalidInput,
                        format!("{GET_AGENT_TASK_TOOL}: {error}"),
                        "get_agent_task_lookup",
                    ),
                ),
                error => task_store_error(GET_AGENT_TASK_TOOL, error),
            })?;
        if args.compact_handoff != Some(false)
            && let Some(contract) = authorization.admission_origin.compact_handoff_for(&attempt)
            && let Some(receipt) = &receipt
            && receipt.status == AgentStatusClaim::Completed
            && receipt.blockers.is_empty()
            && let Ok(compact_handoff) = contract.parse_report(&receipt.summary)
        {
            return Ok(boxed_tool_output(CompactAgentAttemptResult {
                attempt,
                receipt: json!({
                    "assignment_id": receipt.assignment_id,
                    "attempt_id": receipt.attempt_id,
                    "status": receipt.status,
                    "blockers": [],
                }),
                compact_handoff,
                full_receipt_recovery: json!({
                    "tool": GET_AGENT_TASK_TOOL,
                    "arguments": { "assignment_id": assignment_id, "attempt_id": attempt_id, "compact_handoff": false },
                }),
                acceptance: "not_evaluated",
            }));
        }
        return Ok(boxed_tool_output(AgentAttemptResult { attempt, receipt, acceptance: "not_evaluated" }));
    }
    let task = load_authorized_task(
        coordinator, &turn, assignment_id, observation_limit, GET_AGENT_TASK_TOOL,
    ).await?;
    let (cold_review_context, receipt_handoffs) = if caller_binding
        .as_ref()
        .is_some_and(|binding| binding.assignment_id == assignment_id)
    {
        build_evaluation_context(session.as_ref(), turn.config.cwd.as_path(), &task).await?
    } else {
        (None, Vec::new())
    };
    if let Some(binding) = &caller_binding
        && !receipt_handoffs.is_empty()
    {
        // Handoff acquisition can span several reads. Do not publish it for a
        // turn whose assignment was rebound to a correction in the meantime.
        let store = coordinator.store().ok_or_else(|| {
            FunctionCallError::RespondToModel(format!(
                "{GET_AGENT_TASK_TOOL}: the typed task store is unavailable"
            ))
        })?;
        let authorization = store
            .get_agent_task_authorization(binding.assignment_id)
            .await
            .map_err(|error| task_store_error(GET_AGENT_TASK_TOOL, error))?;
        if authorization.root_session_id != binding.root_session_id
            || authorization.current_attempt.attempt_id != binding.attempt_id
        {
            return Err(FunctionCallError::RespondToModel(format!(
                "{GET_AGENT_TASK_TOOL}: receipt handoff requires the caller's current bound attempt"
            )));
        }
    }
    coordinator
        .emit_terminal_metrics_from_snapshot(&task, &turn.session_telemetry);
    let mut result = GetAgentTaskResult {
        task,
        cold_review_context,
        receipt_handoffs,
        handoff_recovery: None,
        bootstrap_recovery: None,
    };
    if !result.receipt_handoffs.is_empty() {
        let full = serde_json::to_value(&result).map_err(|error| {
            FunctionCallError::RespondToModel(format!("{GET_AGENT_TASK_TOOL}: cannot serialize evidence handoff: {error}"))
        })?;
        let canonical = codex_tools::CanonicalToolResult::json(full);
        // Optional evidence uses the ordinary snapshot owner. Requiring generic
        // canonical delivery would oblige Code Mode to read the entire handoff.
        let artifact = crate::tools::command_output_artifact::create_canonical_output_artifact(
            &turn.config.codex_home, &session.thread_id.to_string(), &canonical,
        ).await;
        let artifact_id = artifact.artifact_id().filter(|_| {
            artifact.complete && artifact.retained_bytes == canonical.exact_bytes
                && artifact.unavailable_ranges.is_empty()
        }).ok_or_else(|| FunctionCallError::RespondToModel(format!(
            "{GET_AGENT_TASK_TOOL}: complete evidence handoff could not be retained; retry this read"
        )))?;
        session.register_tool_artifact_origin(
            artifact_id.clone(), call_id, canonical.exact_bytes, canonical.sha256.clone(),
        ).await;
        result.handoff_recovery = Some(json!({
            "artifact_id": artifact_id,
            "canonical_sha256": canonical.sha256,
            "canonical_bytes": canonical.exact_bytes,
            "tool": "read_tool_output",
            "selector_kind": "json_pointer",
        }));
    } else if caller_binding
        .as_ref()
        .is_some_and(|binding| binding.assignment_id == assignment_id)
        && result.task.assignment.admission_origin == AssignmentAdmissionOrigin::Typed
        && let Some(capsule) = result.task.assignment.task_capsule.as_ref()
    {
        // The current contract and attempt are already returned in structured
        // fields. Keep the original bootstrap available without resending its
        // contract as an escaped JSON string on every worker lookup.
        let canonical = codex_tools::CanonicalToolResult::json(json!({ "task_capsule": capsule }));
        let artifact = crate::tools::command_output_artifact::create_canonical_output_artifact(
            &turn.config.codex_home, &session.thread_id.to_string(), &canonical,
        ).await;
        if let Some(artifact_id) = artifact.artifact_id().filter(|_| {
            artifact.complete && artifact.retained_bytes == canonical.exact_bytes
                && artifact.unavailable_ranges.is_empty()
        })
            && session
                .try_register_tool_artifact_origin(
                    artifact_id.clone(),
                    call_id,
                    canonical.exact_bytes,
                    canonical.sha256.clone(),
                )
                .await
                .is_ok()
        {
            result.bootstrap_recovery = Some(json!({
                "artifact_id": artifact_id,
                "canonical_sha256": canonical.sha256,
                "canonical_bytes": canonical.exact_bytes,
                "json_pointer": "/task_capsule",
            }));
            result.task.assignment.task_capsule = None;
        }
        // If exact recovery could not be retained, preserve the inline result.
    }
    Ok(boxed_tool_output(result))
}

async fn handle_submit_agent_receipt(
    invocation: ToolInvocation,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    let ToolInvocation {
        session,
        step_context,
        payload,
        cancellation_token,
        ..
    } = invocation;
    let turn = Arc::clone(&step_context.turn);
    let arguments = function_arguments(payload)?;
    let args: SubmitAgentReceiptArgs = parse_arguments(&arguments)?;
    let coordinator = session.services.agent_control.task_coordinator();
    let binding = coordinator.binding_for_turn(&turn).ok_or_else(|| {
        FunctionCallError::RespondToModel(format!(
            "{SUBMIT_AGENT_RECEIPT_TOOL}: the caller is not a typed agent with a bound task"
        ))
    })?;
    // The binding proves both assignment and attempt ownership. Never retarget a stale worker
    // binding to a newer correction attempt: the root must first refresh the binding explicitly.
    let task = coordinator
        .get_agent_task(binding.assignment_id, Some(0))
        .await
        .map_err(|error| task_store_error(SUBMIT_AGENT_RECEIPT_TOOL, error))?;
    if binding.attempt_id != task.current_attempt.attempt_id {
        return Err(FunctionCallError::RespondToModel(format!(
            "{SUBMIT_AGENT_RECEIPT_TOOL}: the caller is bound to attempt {} but the current attempt is {}",
            binding.attempt_id, task.current_attempt.attempt_id
        )));
    }
    let store = coordinator.store().ok_or_else(|| {
        FunctionCallError::RespondToModel(format!(
            "{SUBMIT_AGENT_RECEIPT_TOOL}: the typed task store is unavailable"
        ))
    })?;
    let mut draft = args.into_receipt_draft(&task)?;
    // The change check can only blame this worker for paths it patched itself.
    draft.host_written_paths = coordinator.attempt_written_paths(binding.attempt_id);
    // Plan publication is session-local and can run outside workspace admission.
    // Order completed admission with that owner through the durable seal; a
    // durable plan update in flight must not be mistaken for an empty plan.
    let plan_store = &session.services.plan_store;
    let (plan_publication, mut completed_plan) = if draft.status == AgentStatusClaim::Completed {
        let publication = tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => return Err(FunctionCallError::RespondToModel(
                "receipt cancelled before completed admission".into(),
            )),
            guard = plan_store.publication_guard() => guard,
        };
        let plan = plan_store.execution_snapshot().await;
        if let Some(plan) = &plan {
            // Persisted debt can refuse before waiting for workspace admission.
            require_resolved_receipt_plan(plan)?;
        }
        (Some(publication), plan)
    } else {
        (None, None)
    };
    // Same order as patch publication: workspace lease, then SQLite writer.
    // Cancellation/timeout withdraws this wait only; no other writer is interrupted.
    let _handoff_lease = if !task.assignment.write_scope.is_empty() {
        let primary = crate::tools::handlers::wait_for_observed_tool_environment(
            &step_context.environments, None, &cancellation_token,
        ).await?.ok_or_else(|| FunctionCallError::RequiredOperationBlocked("receipt: local source environment unavailable".into()))?;
        if primary.environment.is_remote() {
            return Err(FunctionCallError::RequiredOperationBlocked("receipt: source handoff requires the bound local repository".into()));
        }
        Some(tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => return Err(FunctionCallError::RespondToModel("receipt cancelled before handoff capture".into())),
            // Nothing was written, and a busy workspace does not establish that this
            // turn cannot proceed. The worker decides whether and when to submit again.
            result = crate::workspace_operation_gate::acquire_patch_operation_with_timeout(&primary.environment, primary.cwd()) =>
                result.map_err(|busy| FunctionCallError::structured(codex_protocol::tool_failure::ToolFailure::no_effects(
                    codex_protocol::tool_failure::ToolFailureCode::RetryableFailure,
                    format!("{SUBMIT_AGENT_RECEIPT_TOOL}: no receipt was sealed. {busy}"),
                )))?,
        })
    } else { None };
    if let Some(plan) = completed_plan.as_mut()
        && !plan.validation_receipts.is_empty()
    {
        // The publication guard keeps this snapshot stable. Verify its claims
        // after any workspace wait, before entering the durable receipt store.
        tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => return Err(FunctionCallError::RespondToModel(
                "receipt cancelled before completed admission".into(),
            )),
            () = crate::session::turn_execution::observe_plan_validation(&session, &turn, plan) => {}
        }
        require_resolved_receipt_plan(plan)?;
    }
    let receipt = store
        .submit_agent_receipt(binding.attempt_id, draft)
        .await
        .map_err(receipt_store_error)?;
    coordinator.forget_attempt_writes(binding.attempt_id);
    turn.extension_data
        .insert(crate::agent::task_coordinator::AuthoredReceiptSealed {
            handoff: receipt_handoff(&receipt),
        });
    coordinator.mark_task_inactive(receipt.assignment_id, receipt.attempt_id);
    drop(plan_publication);
    coordinator
        .maybe_emit_terminal_metrics(binding.assignment_id, &turn.session_telemetry)
        .await;
    Ok(boxed_tool_output(SubmitAgentReceiptResult { receipt }))
}

/// The parent-facing result of a sealed receipt. The receipt is the hand-off:
/// every audited worker spent one more request only restating it in prose.
fn receipt_handoff(receipt: &AgentReceipt) -> String {
    fn label<T: Serialize>(value: &T) -> String {
        serde_json::to_value(value)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default()
    }
    fn listed<'a>(items: impl Iterator<Item = &'a str>) -> String {
        const LISTED: usize = 8;
        let items = items.collect::<Vec<_>>();
        let mut text = items.iter().take(LISTED).copied().collect::<Vec<_>>().join("; ");
        if items.len() > LISTED {
            text.push_str(&format!("; and {} more", items.len() - LISTED));
        }
        text
    }
    let mut text = format!(
        "Receipt sealed with status {}. {}",
        label(&receipt.status),
        receipt.summary.trim()
    );
    let open = receipt
        .criterion_results
        .iter()
        .filter(|result| result.status != CriterionStatus::Passed)
        .map(|result| format!("{} {}", result.criterion_id, label(&result.status)))
        .collect::<Vec<_>>();
    if !open.is_empty() {
        text.push_str(&format!("\nCriteria not passed: {}", listed(open.iter().map(String::as_str))));
    }
    if !receipt.declared_changes.is_empty() {
        text.push_str(&format!(
            "\nChanged: {}",
            listed(receipt.declared_changes.iter().map(|change| change.path.as_str()))
        ));
    }
    if !receipt.blockers.is_empty() {
        text.push_str(&format!("\nBlockers: {}", listed(receipt.blockers.iter().map(String::as_str))));
    }
    if !receipt.risks.is_empty() {
        text.push_str(&format!("\nRisks: {}", listed(receipt.risks.iter().map(String::as_str))));
    }
    if let Some(next_action) = receipt.next_action.as_deref().filter(|next| !next.trim().is_empty()) {
        text.push_str(&format!("\nNext action: {}", next_action.trim()));
    }
    text
}

fn require_resolved_receipt_plan(
    plan: &crate::plan_store::PlanExecutionSnapshot,
) -> Result<(), FunctionCallError> {
    if plan.obligations.unresolved.is_empty() {
        return Ok(());
    }
    let mut failure = codex_protocol::tool_failure::ToolFailure::no_effects(
        codex_protocol::tool_failure::ToolFailureCode::InvalidInput,
        format!(
            "{SUBMIT_AGENT_RECEIPT_TOOL}: no receipt was sealed. The worker's current plan (revision {}) still has unresolved requirement IDs: {}.",
            plan.revision,
            plan.obligations.unresolved.join(", "),
        ),
    );
    failure.safe_next_actions = vec![
        "Continue any unmet work. For a fulfilled original requirement or pin, complete all mapped steps and pass that exact requirement ID in update_plan resolve with the current expected_revision. For an unmapped fulfilled pin, submit the unchanged plan plus resolve. For an inventory ID, use update_plan inventory.dispositions instead of resolve. Resubmit completed only after the unresolved requirements are cleared. If genuinely blocked, keep the outstanding requirements open and submit a truthful blocked receipt.".into(),
    ];
    if !plan.stale_validation_ids.is_empty() {
        failure.safe_next_actions.insert(
            0,
            "Rerun the exact native validation for stale inventory claims and record the current receipt in update_plan inventory.dispositions.".into(),
        );
    }
    Err(FunctionCallError::structured(failure))
}

async fn build_evaluation_context(
    session: &crate::session::session::Session,
    cwd: &Path,
    task: &AgentTask,
) -> Result<(Option<ColdReviewContext>, Vec<TaskReceiptHandoff>), FunctionCallError> {
    let (role_name, relation_kind) = match task.assignment.role {
        AgentRole::Reviewer => ("reviewer", RelationKind::Review),
        AgentRole::Verifier => ("verifier", RelationKind::Verification),
        AgentRole::Integrator => ("integrator", RelationKind::Integration),
        _ => return Ok((None, Vec::new())),
    };
    let relation = task.assignment.relation.as_ref().ok_or_else(|| {
        FunctionCallError::RespondToModel(format!(
            "{GET_AGENT_TASK_TOOL}: {role_name} assignment is missing its evaluation target"
        ))
    })?;
    if relation.kind != relation_kind
        || relation.target_assignment_ids.is_empty()
        || (task.assignment.role != AgentRole::Integrator
            && relation.target_assignment_ids.len() != 1)
        || relation.target_assignment_ids.iter().any(|target| {
            !task.assignment.dependencies.contains(target)
        })
    {
        return Err(FunctionCallError::RespondToModel(format!(
            "{GET_AGENT_TASK_TOOL}: {role_name} assignment has an invalid evaluation relation"
        )));
    }
    if task.assignment.role == AgentRole::Integrator {
        let mut handoffs = Vec::with_capacity(task.assignment.dependencies.len());
        for dependency in &task.assignment.dependencies {
            let target = load_receipt_handoff_target(session, task, *dependency).await?;
            handoffs.push(build_receipt_handoff(task, &target)?);
        }
        return Ok((None, handoffs));
    }
    let target = load_receipt_handoff_target(
        session,
        task,
        relation.target_assignment_ids[0],
    )
    .await?;
    let handoff = build_receipt_handoff(task, &target)?;
    let target_receipt_scope = crate::agent::task_capabilities::cold_review_receipt_scope(&target)
        .map_err(|error| {
            FunctionCallError::RespondToModel(format!(
                "{GET_AGENT_TASK_TOOL}: target receipt scope is invalid: {error}"
            ))
        })?;
    let agents_md_observation = session
        .services
        .agents_md_manager
        .get_cached_observation()
        .await;
    let agents_md_freshness = agents_md_observation.freshness.model_visible_description();
    let applicable_instructions = agents_md_observation
        .loaded
        .and_then(|instructions| {
            let text = instructions.text();
            (!text.trim().is_empty()).then(|| format!("{agents_md_freshness}\n\n{text}"))
        })
        .into_iter()
        .collect();
    let mut relevant_contracts = parse_risk_hint_contracts(&target.assignment.risk_hints);
    if let Some(contract) = target
        .receipt
        .as_ref()
        .and_then(|receipt| receipt.architecture_contract.as_ref())
    {
        relevant_contracts.push(serde_json::to_string(contract).map_err(|error| {
            FunctionCallError::RespondToModel(format!(
                "{GET_AGENT_TASK_TOOL}: invalid sealed architecture contract: {error}"
            ))
        })?);
    }
    let nearest_tests = target
        .assignment
        .required_evidence
        .iter()
        .cloned()
        .chain(
            target
                .validation_calls
                .iter()
                .map(|call| call.command_summary.clone()),
        )
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let cwd = cwd.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let repo_root = get_git_repo_root(&cwd).unwrap_or(cwd);
        build_cold_review_context(
            &repo_root,
            ColdReviewContextInput {
                assignment: target.assignment,
                amendment: target.current_attempt.amendment,
                attempt_id: target.current_attempt.attempt_id,
                applicable_instructions,
                attempt_specific_diff: "Automatic change snapshots are disabled. Inspect the declared changes independently; task receipts do not establish current workspace freshness.".to_string(),
                relevant_contracts,
                nearest_tests,
            },
        )
    })
    .await
    .map_err(|error| {
        FunctionCallError::RespondToModel(format!(
            "{GET_AGENT_TASK_TOOL}: cold-review evidence worker failed: {error}"
        ))
    })?
    .map(|mut context| {
        context.target_receipt_scope = target_receipt_scope;
        (Some(context), vec![handoff])
    })
    .map_err(|error| {
        FunctionCallError::RespondToModel(format!(
            "{GET_AGENT_TASK_TOOL}: cold-review evidence is invalid: {error}"
        ))
    })
}

async fn load_receipt_handoff_target(
    session: &crate::session::session::Session,
    task: &AgentTask,
    target_assignment_id: AssignmentId,
) -> Result<AgentTask, FunctionCallError> {
    // The caller cannot supply a target ID: only the current bound assignment's
    // admitted dependencies authorize this closed handoff, never a sibling read.
    if !task.assignment.dependencies.contains(&target_assignment_id) {
        return Err(FunctionCallError::RespondToModel(format!(
            "{GET_AGENT_TASK_TOOL}: receipt handoff target is not an assigned dependency"
        )));
    }
    let target = session
        .services
        .agent_control
        .task_coordinator()
        .get_agent_task(target_assignment_id, Some(0))
        .await
        .map_err(|error| task_store_error(GET_AGENT_TASK_TOOL, error))?;
    if target.assignment.root_session_id != task.assignment.root_session_id
        || target.assignment.repository_id != task.assignment.repository_id
        || target.current_attempt.assignment_id != target_assignment_id
    {
        return Err(FunctionCallError::RespondToModel(format!(
            "{GET_AGENT_TASK_TOOL}: receipt handoff target is outside the bound task's root or repository"
        )));
    }
    Ok(target)
}

fn build_receipt_handoff(
    task: &AgentTask,
    target: &AgentTask,
) -> Result<TaskReceiptHandoff, FunctionCallError> {
    let mut evidence_call_ids = BTreeSet::new();
    if let Some(receipt) = &target.receipt {
        if receipt.assignment_id != target.assignment.assignment_id
            || receipt.attempt_id != target.current_attempt.attempt_id
            || !target.current_attempt.state.is_terminal()
            || target.current_attempt.sealed_at != Some(receipt.sealed_at)
        {
            return Err(FunctionCallError::RespondToModel(format!(
                "{GET_AGENT_TASK_TOOL}: receipt handoff does not match the target's current sealed attempt"
            )));
        }
        evidence_call_ids.extend(receipt.validation_call_ids.iter().cloned());
        evidence_call_ids.extend(receipt.criterion_results.iter().filter_map(|result| {
            result.evidence_ref.as_ref().map(|reference| reference.call_id.clone())
        }));
    }
    let validation_calls = target.validation_calls.iter()
        .filter(|call| evidence_call_ids.contains(&call.call_id))
        .cloned()
        .collect::<Vec<_>>();
    if validation_calls.iter().any(|call| call.attempt_id != target.current_attempt.attempt_id) {
        return Err(FunctionCallError::RespondToModel(format!(
            "{GET_AGENT_TASK_TOOL}: receipt evidence belongs to another target attempt"
        )));
    }
    let available_ids: BTreeSet<_> = validation_calls.iter().map(|call| &call.call_id).collect();
    let unavailable_evidence_call_ids = evidence_call_ids.into_iter()
        .filter(|id| !available_ids.contains(id))
        .collect();
    let admitted_dependency = task.dependency_admissions.iter()
        .find(|admission| admission.assignment_id == target.assignment.assignment_id)
        .cloned();
    Ok(TaskReceiptHandoff {
        assignment_id: target.assignment.assignment_id,
        role: target.assignment.role,
        workspace_id: target.assignment.workspace_id.clone(),
        current_attempt: target.current_attempt.clone(),
        effective_contract: target.assignment.effective_contract(target.current_attempt.amendment.as_ref()),
        admitted_attempt_is_current: admitted_dependency.as_ref()
            .map(|admission| admission.attempt_id == target.current_attempt.attempt_id),
        admitted_dependency,
        receipt: target.receipt.clone(),
        dependency_blockers: target.dependency_blockers.clone(),
        validation_calls,
        unavailable_evidence_call_ids,
        gates: target.gates.clone(),
        evidence_scope: "Current-attempt sealed receipt and its referenced captured evidence at this read, not an admission-time snapshot or proof of current workspace freshness. Receipt prose and declared changes are worker reports, not independently verified facts. No receipt means evidence is unavailable, not an empty result.",
    })
}

/// Contract risks named by root-authored hints. Path and risk-domain hints are
/// not contracts.
fn parse_risk_hint_contracts(hints: &[String]) -> Vec<String> {
    let mut contracts = BTreeSet::new();
    for hint in hints {
        let hint = hint.trim();
        if hint.is_empty() {
            continue;
        }
        if let Some((kind, value)) = hint.split_once(':') {
            let value = value.trim();
            if kind.trim().eq_ignore_ascii_case("path") && !value.is_empty() {
                continue;
            }
            if kind.trim().eq_ignore_ascii_case("contract") && !value.is_empty() {
                contracts.insert(value.to_string());
                continue;
            }
        }
        if risk_domain_from_hint(hint).is_none() {
            // Unstructured root-authored hints are conservatively treated as contract risks.
            contracts.insert(hint.to_string());
        }
    }
    contracts.into_iter().collect()
}

fn risk_domain_from_hint(hint: &str) -> Option<RiskDomain> {
    let normalized = hint.trim().to_ascii_lowercase().replace(['-', '_'], " ");
    let normalized = normalized.strip_suffix(" risk").unwrap_or(&normalized);
    match normalized {
        "concurrency" => Some(RiskDomain::Concurrency),
        "unsafe" | "unsafe code" => Some(RiskDomain::UnsafeCode),
        "lifecycle" => Some(RiskDomain::Lifecycle),
        "persistence" => Some(RiskDomain::Persistence),
        "schema" => Some(RiskDomain::Schema),
        "protocol" => Some(RiskDomain::Protocol),
        "security" => Some(RiskDomain::Security),
        "installation" => Some(RiskDomain::Installation),
        _ => None,
    }
}

async fn handle_set_agent_gate(
    invocation: ToolInvocation,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    let ToolInvocation {
        session,
        step_context,
        payload,
        ..
    } = invocation;
    let turn = Arc::clone(&step_context.turn);
    let arguments = function_arguments(payload)?;
    let args: SetAgentGateArgs = parse_arguments(&arguments)?;
    let assignment_id = parse_assignment_id(SET_AGENT_GATE_TOOL, &args.assignment_id)?;
    let expected_attempt_id = args
        .expected_attempt_id
        .parse::<AttemptId>()
        .map_err(|error| task_store_error(SET_AGENT_GATE_TOOL, error))?;
    let coordinator = session.services.agent_control.task_coordinator();
    let actor = coordinator
        .root_actor()
        .map_err(|error| task_store_error(SET_AGENT_GATE_TOOL, error))?;
    let store = coordinator.store().ok_or_else(|| {
        FunctionCallError::RespondToModel(format!(
            "{SET_AGENT_GATE_TOOL}: the typed task store is unavailable"
        ))
    })?;
    let gate = store
        .set_agent_gate(
            actor,
            assignment_id,
            expected_attempt_id,
            args.gate,
            args.status,
            args.reason,
        )
        .await
        .map_err(|error| task_store_error(SET_AGENT_GATE_TOOL, error))?;
    coordinator
        .maybe_emit_terminal_metrics(assignment_id, &turn.session_telemetry)
        .await;
    Ok(boxed_tool_output(SetAgentGateResult { gate }))
}

async fn handle_amend_agent_task(
    invocation: ToolInvocation,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    let ToolInvocation {
        session,
        payload,
        ..
    } = invocation;
    let arguments = function_arguments(payload)?;
    let args: AmendAgentTaskArgs = parse_arguments(&arguments)?;
    let assignment_id = parse_assignment_id(AMEND_AGENT_TASK_TOOL, &args.assignment_id)?;
    let coordinator = session.services.agent_control.task_coordinator();
    let attempt = coordinator
        .amend_agent_task(assignment_id, args.into_amendment())
        .await
        .map_err(|error| task_store_error(AMEND_AGENT_TASK_TOOL, error))?;

    Ok(boxed_tool_output(AmendAgentTaskResult { attempt }))
}

async fn handle_waive_agent_gate(
    invocation: ToolInvocation,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    let ToolInvocation {
        session,
        step_context,
        payload,
        ..
    } = invocation;
    let turn = Arc::clone(&step_context.turn);
    let arguments = function_arguments(payload)?;
    let args: WaiveAgentGateArgs = parse_arguments(&arguments)?;
    let assignment_id = parse_assignment_id(WAIVE_AGENT_GATE_TOOL, &args.assignment_id)?;
    let coordinator = session.services.agent_control.task_coordinator();
    let store = coordinator.store().ok_or_else(|| {
        FunctionCallError::RespondToModel(format!(
            "{WAIVE_AGENT_GATE_TOOL}: the typed task store is unavailable"
        ))
    })?;
    let gate = store
        .waive_agent_gate(
            coordinator
                .root_actor()
                .map_err(|error| task_store_error(WAIVE_AGENT_GATE_TOOL, error))?,
            assignment_id,
            args.gate.into(),
            args.reason,
        )
        .await
        .map_err(|error| task_store_error(WAIVE_AGENT_GATE_TOOL, error))?;
    coordinator
        .maybe_emit_terminal_metrics(assignment_id, &turn.session_telemetry)
        .await;
    Ok(boxed_tool_output(WaiveAgentGateResult { gate }))
}

async fn handle_abandon_agent_task(
    invocation: ToolInvocation,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    let ToolInvocation {
        session,
        step_context,
        payload,
        ..
    } = invocation;
    let turn = Arc::clone(&step_context.turn);
    let arguments = function_arguments(payload)?;
    let args: AbandonAgentTaskArgs = parse_arguments(&arguments)?;
    let assignment_id = parse_assignment_id(ABANDON_AGENT_TASK_TOOL, &args.assignment_id)?;
    let expected_attempt_id = args.expected_attempt_id.as_deref().map(AttemptId::parse)
        .transpose().map_err(|error| task_store_error(ABANDON_AGENT_TASK_TOOL, error))?;
    let coordinator = session.services.agent_control.task_coordinator();
    let store = coordinator.store().ok_or_else(|| {
        FunctionCallError::RespondToModel(format!(
            "{ABANDON_AGENT_TASK_TOOL}: the typed task store is unavailable"
        ))
    })?;
    let receipt = store
        .abandon_agent_task_checked(
            coordinator
                .root_actor()
                .map_err(|error| task_store_error(ABANDON_AGENT_TASK_TOOL, error))?,
            assignment_id,
            expected_attempt_id,
            args.reason,
        )
        .await
        .map_err(|error| task_store_error(ABANDON_AGENT_TASK_TOOL, error))?;
    // Release only this attempt's occupancy now. A live usage owner will
    // retire the recorder after both worker exit and final accounting.
    coordinator.mark_attempt_abandoned(receipt.assignment_id, receipt.attempt_id);
    coordinator
        .maybe_emit_terminal_metrics(receipt.assignment_id, &turn.session_telemetry)
        .await;

    // Durable abandonment is authoritative. Every following step is best-effort so a missing or
    // already-dead runtime thread cannot turn a sealed result into a reported tool failure.
    let binding = match coordinator.binding_for_assignment(assignment_id) {
        Some(binding) => Some(binding),
        None => coordinator
            .get_agent_task_binding(assignment_id)
            .await
            .ok()
            .flatten(),
    };
    if let Some(binding) = binding.filter(|binding| binding.attempt_id == receipt.attempt_id) {
        let thread_id = binding
            .thread_id
            .as_deref()
            .and_then(|thread_id| ThreadId::from_string(thread_id).ok());
        let thread_id = match thread_id {
            Some(thread_id) => Some(thread_id),
            None => session
                .services
                .agent_control
                .resolve_agent_reference(
                    &turn.session_source,
                    &binding.agent_path,
                )
                .await
                .ok(),
        };
        if let Some(thread_id) = thread_id
            && coordinator
                .binding_for_assignment(receipt.assignment_id)
                .is_some_and(|current| {
                    current.attempt_id == receipt.attempt_id
                        && current.thread_id.as_deref().is_none_or(|bound| {
                            bound == thread_id.to_string()
                        })
                })
        {
            let _ = session
                .services
                .agent_control
                .interrupt_agent(thread_id)
                .await;
        }
    }
    Ok(boxed_tool_output(AbandonAgentTaskResult { receipt }))
}

fn parse_assignment_id(
    tool_name: &'static str,
    value: &str,
) -> Result<AssignmentId, FunctionCallError> {
    AssignmentId::parse(value).map_err(|error| task_store_error(tool_name, error))
}

fn task_store_error(tool_name: &'static str, error: StoreError) -> FunctionCallError {
    let lookup_rejected = tool_name == GET_AGENT_TASK_TOOL
        && matches!(
            &error,
            StoreError::InvalidUuidV7 { .. }
                | StoreError::AssignmentNotFound(_)
                | StoreError::AttemptNotFound(_)
        );
    let detail = task_store_error_detail(tool_name, error);
    let message = format!("{tool_name}: {detail}");
    if lookup_rejected {
        return FunctionCallError::structured(
            codex_protocol::tool_failure::ToolFailure::handler_refusal(
                codex_protocol::tool_failure::ToolFailureCode::InvalidInput,
                message,
                "get_agent_task_lookup",
            ),
        );
    }
    FunctionCallError::RespondToModel(message)
}

fn receipt_validation_refusal(
    reason: &'static str,
    message: String,
    correction: &str,
) -> FunctionCallError {
    let mut failure = codex_protocol::tool_failure::ToolFailure::handler_refusal(
        codex_protocol::tool_failure::ToolFailureCode::InvalidInput,
        format!("{SUBMIT_AGENT_RECEIPT_TOOL}: {message}"),
        reason,
    );
    failure.safe_next_actions = vec![correction.to_string()];
    FunctionCallError::structured(failure)
}

fn receipt_store_error(error: StoreError) -> FunctionCallError {
    // These contract rejections cannot reach the receipt transaction's COMMIT.
    // A storage error, including from COMMIT itself, retains unknown effects.
    let (reason, correction) = match &error {
        StoreError::CriterionResultsInvalid(_) => (
            "receipt_criteria",
            "Reconcile the failed criterion with the current assignment. For a passed evidence-bound criterion, cite applicable owned evidence by its recorded call ID before resubmitting.",
        ),
        StoreError::InvalidAssignment(_) => (
            "receipt_assignment",
            "Reconcile the draft with the current assignment and its exact observed scoped delta. Correct the draft or report a real blocker before resubmitting.",
        ),
        StoreError::InvalidScope(_) => (
            "receipt_scope",
            "Inspect the reported scope or manifest limit. If the assigned scope cannot be sealed within that limit, report the blocker instead of retrying unchanged or omitting changes.",
        ),
        _ => return task_store_error(SUBMIT_AGENT_RECEIPT_TOOL, error),
    };
    receipt_validation_refusal(reason, error.to_string(), correction)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GetAgentTaskArgs {
    assignment_id: String,
    attempt_id: Option<String>,
    compact_handoff: Option<bool>,
    observation_limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SubmitAgentReceiptArgs {
    status: AgentStatusClaim,
    summary: String,
    criterion_results: Vec<ReceiptCriterionArgs>,
    declared_changes: Vec<DeclaredChangeArgs>,
    validation_call_ids: Option<Vec<String>>,
    #[serde(default)]
    blockers: Vec<String>,
    #[serde(default)]
    risks: Vec<String>,
    next_action: Option<String>,
    #[serde(default)]
    architecture_contract: Option<ArchitectureContractV1>,
}

impl SubmitAgentReceiptArgs {
    fn into_receipt_draft(self, task: &AgentTask) -> Result<ReceiptDraft, FunctionCallError> {
        let mut criterion_results = self
            .criterion_results
            .into_iter()
            .map(|criterion| criterion.into_criterion_result(task))
            .collect::<Result<Vec<_>, _>>()?;
        // An explicit empty list requests no automatic citation. Omission
        // is the ordinary path and still resolves unambiguous recorded proof.
        let auto_cite = self.validation_call_ids.as_ref().is_none_or(|ids| !ids.is_empty());
        let mut validation_call_ids = self.validation_call_ids.unwrap_or_default();
        if auto_cite && matches!(
            self.status,
            AgentStatusClaim::Completed | AgentStatusClaim::NeedsMain
        ) {
            let attempt = &task.current_attempt;
            let criteria = task.assignment.effective_criteria(attempt.amendment.as_ref());
            for result in &mut criterion_results {
                if result.status != CriterionStatus::Passed || result.evidence_ref.is_some() {
                    continue;
                }
                let Some(policy) = criteria.iter()
                    .find(|criterion| criterion.id == result.criterion_id)
                    .and_then(|criterion| criterion.evidence_policy.as_ref())
                else { continue; };
                let kind = match policy.kind {
                    CriterionEvidenceRequirement::SourceInspection => CriterionEvidenceKind::SourceInspection,
                    CriterionEvidenceRequirement::ValidationExecution
                        if self.status == AgentStatusClaim::Completed
                            && policy.freshness == codex_agent_task_store::EvidenceFreshness::Current =>
                        CriterionEvidenceKind::ValidationExecution,
                    _ => continue,
                };
                let Some(requirement) = policy.required_evidence.as_deref() else { continue; };
                let matching = || task.validation_calls.iter().filter(|call| {
                    call.attempt_id == attempt.attempt_id && call.command_summary == requirement
                });
                let mut selected = matching()
                    .filter(|call| call.verified_evidence_kind() == Some(kind)
                        && validation_call_ids.contains(&call.call_id));
                let candidate = match (selected.next(), selected.next()) {
                    (Some(call), None) => Some(call),
                    (None, _) => matching().next_back()
                        .filter(|call| call.verified_evidence_kind() == Some(kind)),
                    _ => None,
                };
                if let Some(call) = candidate
                    && let Some(evidence_epoch) = call.evidence.end_epoch
                {
                    result.evidence_ref = Some(CriterionEvidenceRef {
                        call_id: call.call_id.clone(),
                        workspace_id: task.assignment.workspace_id.clone(),
                        evidence_epoch,
                        kind,
                    });
                }
            }
        }
        // Criterion references imply their call IDs even when the worker also
        // named other calls. The store still validates ownership, success,
        // epoch and current applicability at the seal.
        let referenced_ids: BTreeSet<_> = criterion_results
            .iter()
            .filter_map(|criterion| criterion.evidence_ref.as_ref())
            .map(|reference| reference.call_id.clone())
            .collect();
        for call_id in referenced_ids {
            if !validation_call_ids.contains(&call_id) {
                validation_call_ids.push(call_id);
            }
        }
        Ok(ReceiptDraft {
            status: self.status,
            summary: self.summary,
            criterion_results,
            declared_changes: self
                .declared_changes
                .into_iter()
                .map(DeclaredChangeArgs::into_declared_change)
                .collect(),
            validation_call_ids,
            blockers: self.blockers,
            risks: self.risks,
            next_action: self.next_action,
            architecture_contract: self.architecture_contract,
            host_written_paths: None,
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReceiptCriterionArgs {
    criterion_id: String,
    status: CriterionStatus,
    evidence: Option<String>,
    evidence_ref: Option<ReceiptEvidenceRefArgs>,
}

impl ReceiptCriterionArgs {
    fn into_criterion_result(self, task: &AgentTask) -> Result<CriterionResult, FunctionCallError> {
        Ok(CriterionResult {
            evidence_ref: self
                .evidence_ref
                .map(|reference| reference.resolve(task))
                .transpose()?,
            criterion_id: self.criterion_id,
            status: self.status,
            evidence: self.evidence,
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReceiptEvidenceRefArgs {
    call_id: String,
    workspace_id: Option<String>,
    evidence_epoch: Option<u64>,
    kind: Option<codex_agent_task_store::CriterionEvidenceKind>,
}

impl ReceiptEvidenceRefArgs {
    fn resolve(
        self,
        task: &AgentTask,
    ) -> Result<codex_agent_task_store::CriterionEvidenceRef, FunctionCallError> {
        let evidence_epoch = match self.evidence_epoch {
            Some(epoch) => epoch,
            None => {
                let attempt_id = &task.current_attempt.attempt_id;
                let Some(call) = task.validation_calls.iter()
                    .find(|call| call.call_id == self.call_id && &call.attempt_id == attempt_id)
                else {
                    // An id that is not a recorded call has no epoch to be missing;
                    // name the recorded id the model probably meant instead.
                    let suffix = format!(":{}", self.call_id);
                    let mut recorded = task.validation_calls.iter().filter(|call| {
                        &call.attempt_id == attempt_id && call.call_id.ends_with(&suffix)
                    });
                    let hint = match (recorded.next(), recorded.next()) {
                        (Some(call), None) => format!(" Cite its recorded id `{}`.", call.call_id),
                        _ => " Cite evidence_ref.call_id exactly as returned in the call's criterion_evidence.".to_string(),
                    };
                    return Err(receipt_validation_refusal(
                        "receipt_evidence_reference",
                        format!(
                            "{} is not a recorded validation or source-inspection call of the bound attempt {attempt_id}.{hint}",
                            self.call_id,
                        ),
                        "Use the exact call ID returned in the successful owned call's criterion_evidence.",
                    ));
                };
                call.evidence.end_epoch.ok_or_else(|| {
                    receipt_validation_refusal(
                        "receipt_evidence_reference",
                        format!(
                            "validation call {} has no recorded end epoch in the bound attempt",
                            self.call_id,
                        ),
                        "Use evidence from a successful owned call with a recorded end epoch.",
                    )
                })?
            }
        };
        let kind = self
            .kind
            .or_else(|| {
                task.validation_calls
                    .iter()
                    .find(|call| call.call_id == self.call_id)
                    .and_then(ValidationCall::verified_evidence_kind)
            })
            .unwrap_or(codex_agent_task_store::CriterionEvidenceKind::ValidationExecution);
        Ok(codex_agent_task_store::CriterionEvidenceRef {
            call_id: self.call_id,
            workspace_id: self
                .workspace_id
                .unwrap_or_else(|| task.assignment.workspace_id.clone()),
            evidence_epoch,
            kind,
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeclaredChangeArgs {
    path: String,
    summary: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SetAgentGateArgs {
    assignment_id: String,
    expected_attempt_id: String,
    gate: GateKind,
    status: GateStatus,
    reason: String,
}

impl DeclaredChangeArgs {
    fn into_declared_change(self) -> DeclaredChange {
        DeclaredChange {
            path: self.path,
            summary: self.summary,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AmendAgentTaskArgs {
    assignment_id: String,
    reason: String,
    objective: Option<String>,
    acceptance_criteria: Option<Vec<AcceptanceCriterionArgs>>,
    stop_condition: Option<String>,
}

impl AmendAgentTaskArgs {
    fn into_amendment(self) -> AttemptAmendment {
        AttemptAmendment {
            source_manifest: None,
            reason: self.reason,
            objective: self.objective,
            acceptance_criteria: self.acceptance_criteria.map(|criteria| {
                criteria
                    .into_iter()
                    .map(AcceptanceCriterionArgs::into_acceptance_criterion)
                    .collect()
            }),
            stop_condition: self.stop_condition,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AcceptanceCriterionArgs {
    id: String,
    text: String,
    #[serde(default)]
    evidence_policy: Option<codex_agent_task_store::CriterionEvidencePolicy>,
}

impl AcceptanceCriterionArgs {
    fn into_acceptance_criterion(self) -> AcceptanceCriterion {
        AcceptanceCriterion {
            evidence_policy: self.evidence_policy,
            id: self.id,
            text: self.text,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WaivableGateKind {
    Review,
    Verification,
}

impl From<WaivableGateKind> for GateKind {
    fn from(value: WaivableGateKind) -> Self {
        match value {
            WaivableGateKind::Review => Self::Review,
            WaivableGateKind::Verification => Self::Verification,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WaiveAgentGateArgs {
    assignment_id: String,
    gate: WaivableGateKind,
    reason: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AbandonAgentTaskArgs {
    assignment_id: String,
    expected_attempt_id: Option<String>,
    reason: String,
}

#[derive(Debug)]
struct GetAgentTaskResult {
    task: AgentTask,
    cold_review_context: Option<ColdReviewContext>,
    receipt_handoffs: Vec<TaskReceiptHandoff>,
    handoff_recovery: Option<JsonValue>,
    bootstrap_recovery: Option<JsonValue>,
}

/// Closed task-to-task evidence transfer: no observations, tool history, or transcript.
#[derive(Debug, Serialize)]
struct TaskReceiptHandoff {
    assignment_id: AssignmentId,
    role: AgentRole,
    workspace_id: String,
    current_attempt: Attempt,
    effective_contract: codex_agent_task_store::EffectiveTaskContract,
    admitted_dependency: Option<codex_agent_task_store::DependencyAdmission>,
    admitted_attempt_is_current: Option<bool>,
    receipt: Option<AgentReceipt>,
    dependency_blockers: Vec<codex_agent_task_store::DependencyBlocker>,
    validation_calls: Vec<ValidationCall>,
    unavailable_evidence_call_ids: Vec<String>,
    gates: Vec<AgentGate>,
    evidence_scope: &'static str,
}

#[derive(Serialize)]
struct ColdReviewContextWithReceipt<'a> {
    #[serde(flatten)]
    context: &'a ColdReviewContext,
    target_receipt_handoff: Option<&'a TaskReceiptHandoff>,
}

impl Serialize for GetAgentTaskResult {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut value = serializer.serialize_struct(
            "GetAgentTaskResult",
            1 + usize::from(self.cold_review_context.is_some())
                + usize::from(self.task.assignment.role == AgentRole::Integrator
                    && !self.receipt_handoffs.is_empty())
                + usize::from(self.bootstrap_recovery.is_some()),
        )?;
        value.serialize_field("task", &self.task)?;
        if let Some(recovery) = &self.bootstrap_recovery {
            value.serialize_field("bootstrap_recovery", recovery)?;
        }
        if let Some(context) = &self.cold_review_context {
            value.serialize_field("cold_review_context", &ColdReviewContextWithReceipt {
                context,
                target_receipt_handoff: self.receipt_handoffs.first(),
            })?;
        }
        if self.task.assignment.role == AgentRole::Integrator && !self.receipt_handoffs.is_empty() {
            value.serialize_field("dependency_receipt_handoffs", &self.receipt_handoffs)?;
        }
        value.end()
    }
}

#[derive(Debug)]
struct SubmitAgentReceiptResult {
    receipt: AgentReceipt,
}

impl Serialize for SubmitAgentReceiptResult {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut value = serializer.serialize_struct("SubmitAgentReceiptResult", 2)?;
        value.serialize_field("receipt", &self.receipt)?;
        value.serialize_field(
            "completion_evidence",
            &bounded_receipt_projection(&self.receipt),
        )?;
        value.end()
    }
}

const TASK_OUTPUT_INLINE_LIMIT_BYTES: usize = 8 * 1024;
const MAX_PROJECTED_CHANGED_PATHS: usize = 8;
const MAX_PROJECTED_PROOF_REFERENCES: usize = 8;
const MAX_PROJECTED_RECENT_OBSERVATIONS: usize = 4;
const MAX_PROJECTED_OBLIGATIONS_PER_KIND: usize = 4;
const MAX_PROJECTED_EXACT_STRING_BYTES: usize = 192;
const MAX_PROJECTED_PROSE_BYTES: usize = 512;
const MAX_PROJECTED_DETAIL_BYTES: usize = 384;
const MAX_PREDETERMINED_JSON_POINTERS: usize = 64;

fn bounded_receipt_projection(receipt: &AgentReceipt) -> JsonValue {
    bounded_receipt_projection_with_proof_limit(receipt, MAX_PROJECTED_PROOF_REFERENCES)
}

fn bounded_receipt_projection_with_proof_limit(
    receipt: &AgentReceipt,
    proof_limit: usize,
) -> JsonValue {
    let (changed_paths, omitted_changed_paths) = bounded_exact_strings(
        receipt
            .declared_changes
            .iter()
            .map(|change| change.path.as_str()),
        MAX_PROJECTED_CHANGED_PATHS,
    );
    let (validation_call_ids, omitted_proof_references) = bounded_exact_strings(
        receipt.validation_call_ids.iter().map(String::as_str),
        proof_limit,
    );
    let passed = receipt
        .criterion_results
        .iter()
        .filter(|result| result.status == CriterionStatus::Passed)
        .count();
    let failed = receipt
        .criterion_results
        .iter()
        .filter(|result| result.status == CriterionStatus::Failed)
        .count();
    json!({
        "assignment_id": receipt.assignment_id,
        "attempt_id": receipt.attempt_id,
        "status": receipt.status,
        "evidence_epoch": receipt.evidence_epoch,
        "sealed_at": receipt.sealed_at,
        "changed_paths": changed_paths,
        "validation_call_ids": validation_call_ids,
        "criterion_counts": {
            "total": receipt.criterion_results.len(),
            "passed": passed,
            "reported_passed": passed,
            "with_evidence_reference": receipt.criterion_results.iter().filter(|result| result.evidence_ref.is_some()).count(),
            "with_execution_reference": receipt.criterion_results.iter().filter(|result| result.evidence_ref.as_ref().is_some_and(|reference| reference.kind == codex_agent_task_store::CriterionEvidenceKind::ValidationExecution)).count(),
            "with_source_inspection_reference": receipt.criterion_results.iter().filter(|result| result.evidence_ref.as_ref().is_some_and(|reference| reference.kind == codex_agent_task_store::CriterionEvidenceKind::SourceInspection)).count(),
            "reported_passed_without_execution_reference": receipt.criterion_results.iter().filter(|result| result.status == CriterionStatus::Passed && !result.evidence_ref.as_ref().is_some_and(|reference| reference.kind == codex_agent_task_store::CriterionEvidenceKind::ValidationExecution)).count(),
            "reported_passed_without_evidence_reference": receipt.criterion_results.iter().filter(|result| result.status == CriterionStatus::Passed && result.evidence_ref.is_none()).count(),
            "failed": failed,
            "not_run": receipt.criterion_results.len().saturating_sub(passed + failed),
        },
        "criterion_execution_references": receipt.criterion_results.iter().filter_map(|result| {
            result.evidence_ref.as_ref().filter(|reference| reference.kind == codex_agent_task_store::CriterionEvidenceKind::ValidationExecution && result.criterion_id.len() <= MAX_PROJECTED_EXACT_STRING_BYTES && reference.call_id.len() <= MAX_PROJECTED_EXACT_STRING_BYTES && reference.workspace_id.len() <= MAX_PROJECTED_EXACT_STRING_BYTES)
                .map(|reference| json!({"criterion_id": result.criterion_id, "execution": reference}))
        }).take(proof_limit).collect::<Vec<_>>(),
        "criterion_source_inspection_references": receipt.criterion_results.iter().filter_map(|result| {
            result.evidence_ref.as_ref().filter(|reference| reference.kind == codex_agent_task_store::CriterionEvidenceKind::SourceInspection && result.criterion_id.len() <= MAX_PROJECTED_EXACT_STRING_BYTES && reference.call_id.len() <= MAX_PROJECTED_EXACT_STRING_BYTES && reference.workspace_id.len() <= MAX_PROJECTED_EXACT_STRING_BYTES)
                .map(|reference| json!({"criterion_id": result.criterion_id, "source_inspection": reference}))
        }).take(proof_limit).collect::<Vec<_>>(),
        "evidence_scope": "Recorded source acquisitions and validation executions, distinguished by producer kind. Source acquisition is not execution or semantic review; test coverage and current freshness are not established by this receipt alone.",
        "omitted_item_counts": {
            "changed_paths": omitted_changed_paths,
            "proof_references": omitted_proof_references,
            "blockers": receipt.blockers.len(),
            "risks": receipt.risks.len(),
            "criterion_evidence": receipt.criterion_results.len(),
        },
    })
}

fn bounded_exact_strings<'a>(
    values: impl IntoIterator<Item = &'a str>,
    limit: usize,
) -> (Vec<String>, usize) {
    let mut retained = Vec::new();
    let mut omitted = 0;
    for value in values {
        if retained.len() < limit && value.len() <= MAX_PROJECTED_EXACT_STRING_BYTES {
            retained.push(value.to_owned());
        } else {
            omitted += 1;
        }
    }
    (retained, omitted)
}

fn bounded_prose(value: Option<&str>) -> Option<String> {
    bounded_prose_to(value, MAX_PROJECTED_PROSE_BYTES)
}

fn bounded_detail(value: Option<&str>) -> Option<String> {
    bounded_prose_to(value, MAX_PROJECTED_DETAIL_BYTES)
}

fn bounded_prose_to(value: Option<&str>, limit: usize) -> Option<String> {
    let value = value?;
    if value.len() <= limit {
        return Some(value.to_string());
    }
    let mut end = limit.saturating_sub(3);
    while !value.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    Some(format!("{}...", &value[..end]))
}


fn task_projection(result: &GetAgentTaskResult) -> JsonValue {
    let task = &result.task;
    let recent_observation_start = task
        .observations
        .len()
        .saturating_sub(MAX_PROJECTED_RECENT_OBSERVATIONS);
    let recent_observations = task.observations[recent_observation_start..]
        .iter()
        .map(|observation| {
            json!({
                "event_id": observation.event_id,
                "wake_event_id": observation.wake_event_id,
                "attempt_id": observation.attempt_id,
                "execution_stop_cause": observation.execution_stop_cause,
                "kind": observation.kind,
                "summary": bounded_detail(Some(&observation.summary)),
                "call_id": observation.call_id.as_deref().filter(|value| value.len() <= MAX_PROJECTED_EXACT_STRING_BYTES),
                "created_at": observation.created_at,
            })
        })
        .collect::<Vec<_>>();
    let criteria = task.assignment.effective_criteria(task.current_attempt.amendment.as_ref());
    let unresolved_criteria = criteria
        .iter()
        .filter_map(|criterion| {
            let status = task.receipt.as_ref().and_then(|receipt| {
                receipt
                    .criterion_results
                    .iter()
                    .find(|result| result.criterion_id == criterion.id)
                    .map(|result| result.status)
            });
            if task.criterion_is_satisfied(&criterion.id)
                || criterion.id.len() > MAX_PROJECTED_EXACT_STRING_BYTES
            {
                return None;
            }
            Some(json!({
                "id": criterion.id,
                "status": status,
                "text": bounded_detail(Some(&criterion.text)),
            }))
        })
        .take(MAX_PROJECTED_OBLIGATIONS_PER_KIND)
        .collect::<Vec<_>>();
    let unresolved_criteria_total = criteria
        .iter()
        .filter(|criterion| !task.criterion_is_satisfied(&criterion.id))
        .count();
    let omitted_observations = task
        .observations
        .len()
        .saturating_sub(recent_observations.len());
    let omitted_acceptance_criteria = criteria.len().saturating_sub(unresolved_criteria.len());
    let omitted_unresolved_criteria =
        unresolved_criteria_total.saturating_sub(unresolved_criteria.len());
    let target_scope = result.cold_review_context.as_ref().map(|context| {
        context.target_receipt_scope.as_ref().map(|scope| {
            let paths = scope.declared_paths.iter()
                .filter(|path| path.len() <= MAX_PROJECTED_EXACT_STRING_BYTES)
                .take(MAX_PROJECTED_CHANGED_PATHS).collect::<Vec<_>>();
            json!({
                "assignment_id": scope.assignment_id, "attempt_id": scope.attempt_id,
                "status": scope.status, "provenance": scope.provenance, "freshness": scope.freshness,
                "declared_paths": paths, "total_paths": scope.declared_paths.len(),
                "delivered_paths": paths.len(), "omitted_paths": scope.declared_paths.len() - paths.len(),
                "recovery_json_pointer": "/cold_review_context/target_receipt_scope",
            })
        })
    });
    let handoffs = result.receipt_handoffs.iter().enumerate()
        .take(MAX_PROJECTED_OBLIGATIONS_PER_KIND)
        .map(|(index, handoff)| {
            let pointer = if result.cold_review_context.is_some() {
                "/cold_review_context/target_receipt_handoff".to_string()
            } else {
                format!("/dependency_receipt_handoffs/{index}")
            };
            json!({
                "assignment_id": handoff.assignment_id,
                "attempt_id": handoff.current_attempt.attempt_id,
                "attempt_state": handoff.current_attempt.state,
                "admitted_attempt_is_current": handoff.admitted_attempt_is_current,
                "dependency_blocker_count": handoff.dependency_blockers.len(),
                "receipt": handoff.receipt.as_ref().map(|receipt| json!({
                    "status": receipt.status,
                    "sealed_at": receipt.sealed_at,
                    "summary": bounded_detail(Some(&receipt.summary)),
                    "criterion_count": receipt.criterion_results.len(),
                    "changed_path_count": receipt.declared_changes.len(),
                    "blocker_count": receipt.blockers.len(),
                    "risk_count": receipt.risks.len(),
                })),
                "captured_evidence_count": handoff.validation_calls.len(),
                "unavailable_evidence_count": handoff.unavailable_evidence_call_ids.len(),
                "contract_recovery_json_pointer": format!("{pointer}/effective_contract"),
                "receipt_recovery_json_pointer": handoff.receipt.as_ref().map(|_| format!("{pointer}/receipt")),
                "evidence_recovery_json_pointer": format!("{pointer}/validation_calls"),
                "recovery_json_pointer": pointer,
            })
        }).collect::<Vec<_>>();
    json!({
        "canonical_recovery": result.handoff_recovery,
        "target_receipt_scope": target_scope,
        "receipt_handoffs": {
            "count": result.receipt_handoffs.len(),
            "policy": "Assigned target/dependency summaries, not verified proof. A null receipt means unavailable. Recover only the contract, receipt fields or captured evidence needed for the decision with read_tool_output JSON pointers. Same-team task reads remain available; workspace freshness is unverified.",
            "summaries": handoffs,
            "omitted_summaries": result.receipt_handoffs.len().saturating_sub(handoffs.len()),
            "context_recovery_json_pointers": result.cold_review_context.as_ref().map(|_| [
                "/cold_review_context/effective_contract",
                "/cold_review_context/applicable_instructions",
                "/cold_review_context/attempt_specific_diff",
                "/cold_review_context/observed_writes",
                "/cold_review_context/relevant_contracts",
                "/cold_review_context/nearest_tests",
            ]),
            "recovery_json_pointer": if result.cold_review_context.is_some() {
                Some("/cold_review_context/target_receipt_handoff")
            } else if task.assignment.role == AgentRole::Integrator && !result.receipt_handoffs.is_empty() {
                Some("/dependency_receipt_handoffs")
            } else {
                None
            },
        },
        "assignment_id": task.assignment.assignment_id,
        "attempt_id": task.current_attempt.attempt_id,
        "contract_recovery_json_pointers": ["/task/assignment", "/task/current_attempt/amendment"],
        "bootstrap_recovery": result.bootstrap_recovery,
        "role": task.assignment.role,
        "attempt_state": task.current_attempt.state,
        "dependency_provenance": {
            "policy": "pin_at_admission; current durable authority checked separately; not a filesystem-freshness claim",
            "captured": task.dependency_admissions.len(),
            "recovery_json_pointer": "/task/dependency_admissions",
            "current_blockers": task.dependency_blockers.len(),
            "blockers_recovery_json_pointer": "/task/dependency_blockers",
        },
        "gates": task.gates.iter().map(|gate| json!({
            "kind": gate.kind,
            "status": gate.status,
        })).collect::<Vec<_>>(),
        "unresolved_gates": task.gates.iter().filter(|gate| !matches!(gate.status, GateStatus::Passed | GateStatus::Waived)).map(|gate| json!({
            "kind": gate.kind,
            "status": gate.status,
            "reason": bounded_detail(Some(&gate.reason)),
            "evidence_epoch": gate.evidence_epoch,
        })).collect::<Vec<_>>(),
        "unresolved_obligations": {
            "acceptance_criteria": unresolved_criteria,
        },
        "criterion_assessments": {
            "scope": "Explicit evidence policies only: source acquisition, exact historical execution, or source- and binary-bound native syntax. Not general semantic correctness.",
            "satisfied": task.criterion_assessments.iter().filter(|assessment| assessment.satisfied).count(),
            "unsatisfied": task.criterion_assessments.iter().filter(|assessment| !assessment.satisfied).count(),
            "recovery_json_pointer": "/task/criterion_assessments",
        },
        "recent_observations": recent_observations,
        "receipt": task.receipt.as_ref().map(|receipt| bounded_receipt_projection_with_proof_limit(receipt, 0)),
        "workspace": {
            "last_progress_at": task.workspace_status.last_progress_at,
            "lease_state": task.workspace_status.lease_state,
            "next_required_action": bounded_prose(task.workspace_status.next_required_action.as_deref()),
        },
        "omitted_item_counts": {
            "observations": omitted_observations,
            "acceptance_criteria": omitted_acceptance_criteria,
            "unresolved_acceptance_criteria": omitted_unresolved_criteria,
            "required_evidence": task.assignment.required_evidence.len(),
            "read_scope": task.assignment.read_scope.len(),
            "write_scope": task.assignment.write_scope.len(),
        },
    })
}

fn push_predetermined_json_pointer(
    selectors: &mut Vec<codex_tools::ToolOutputProjectionJsonPointer>,
    id: impl Into<String>,
    pointer: impl Into<String>,
) {
    if selectors.len() >= MAX_PREDETERMINED_JSON_POINTERS {
        return;
    }
    let id = id.into();
    let pointer = pointer.into();
    if selectors
        .iter()
        .any(|selector| selector.id == id || selector.pointer == pointer)
    {
        return;
    }
    selectors.push(codex_tools::ToolOutputProjectionJsonPointer { id, pointer });
}

fn append_receipt_projection_json_pointers(
    selectors: &mut Vec<codex_tools::ToolOutputProjectionJsonPointer>,
    receipt: &AgentReceipt,
    pointer_prefix: &str,
    id_prefix: &str,
    proof_limit: usize,
) {
    for (index, _) in receipt.blockers.iter().enumerate() {
        if selectors.len() == MAX_PREDETERMINED_JSON_POINTERS {
            return;
        }
        push_predetermined_json_pointer(
            selectors,
            format!("{id_prefix}:blocker:{index}"),
            format!("{pointer_prefix}/blockers/{index}"),
        );
    }
    for (index, _) in receipt.risks.iter().enumerate() {
        if selectors.len() == MAX_PREDETERMINED_JSON_POINTERS {
            return;
        }
        push_predetermined_json_pointer(
            selectors,
            format!("{id_prefix}:risk:{index}"),
            format!("{pointer_prefix}/risks/{index}"),
        );
    }
    for (index, result) in receipt.criterion_results.iter().enumerate() {
        if selectors.len() == MAX_PREDETERMINED_JSON_POINTERS {
            return;
        }
        if result.status == CriterionStatus::Passed {
            continue;
        }
        push_predetermined_json_pointer(
            selectors,
            format!("{id_prefix}:criterion:{}", result.criterion_id),
            format!("{pointer_prefix}/criterion_results/{index}"),
        );
    }
    if selectors.len() == MAX_PREDETERMINED_JSON_POINTERS {
        return;
    }
    if receipt.next_action.is_some() {
        push_predetermined_json_pointer(
            selectors,
            format!("{id_prefix}:next-action"),
            format!("{pointer_prefix}/next_action"),
        );
    }
    if selectors.len() == MAX_PREDETERMINED_JSON_POINTERS {
        return;
    }
    push_predetermined_json_pointer(
        selectors,
        format!("{id_prefix}:summary"),
        format!("{pointer_prefix}/summary"),
    );
    for (index, _) in receipt.declared_changes.iter().enumerate() {
        if selectors.len() == MAX_PREDETERMINED_JSON_POINTERS {
            return;
        }
        push_predetermined_json_pointer(
            selectors,
            format!("{id_prefix}:declared-change:{index}"),
            format!("{pointer_prefix}/declared_changes/{index}"),
        );
    }
    let mut retained_proofs = 0_usize;
    for (index, call_id) in receipt.validation_call_ids.iter().enumerate() {
        if selectors.len() == MAX_PREDETERMINED_JSON_POINTERS {
            return;
        }
        let inline_eligible = call_id.len() <= MAX_PROJECTED_EXACT_STRING_BYTES;
        let retained_inline = inline_eligible && retained_proofs < proof_limit;
        if retained_inline {
            retained_proofs = retained_proofs.saturating_add(1);
        } else {
            push_predetermined_json_pointer(
                selectors,
                format!("{id_prefix}:proof:{call_id}"),
                format!("{pointer_prefix}/validation_call_ids/{index}"),
            );
        }
    }
    if selectors.len() < MAX_PREDETERMINED_JSON_POINTERS && receipt.architecture_contract.is_some() {
        push_predetermined_json_pointer(
            selectors,
            format!("{id_prefix}:architecture-contract"),
            format!("{pointer_prefix}/architecture_contract"),
        );
    }
}

fn receipt_projection_json_pointers(
    receipt: &AgentReceipt,
) -> Vec<codex_tools::ToolOutputProjectionJsonPointer> {
    let mut selectors = Vec::new();
    append_receipt_projection_json_pointers(
        &mut selectors,
        receipt,
        "/receipt",
        "receipt",
        MAX_PROJECTED_PROOF_REFERENCES,
    );
    selectors
}

fn task_projection_json_pointers(
    result: &GetAgentTaskResult,
) -> Vec<codex_tools::ToolOutputProjectionJsonPointer> {
    let task = &result.task;
    let mut selectors = Vec::new();
    if !task.dependency_blockers.is_empty() {
        push_predetermined_json_pointer(&mut selectors, "task:dependency-blockers", "/task/dependency_blockers");
    }
    if !task.criterion_assessments.is_empty() {
        push_predetermined_json_pointer(&mut selectors, "task:criterion-assessments", "/task/criterion_assessments");
    }
    if result.cold_review_context.is_some() {
        push_predetermined_json_pointer(
            &mut selectors,
            "task:target-receipt-handoff",
            "/cold_review_context/target_receipt_handoff",
        );
    }
    if task.assignment.role == AgentRole::Integrator && !result.receipt_handoffs.is_empty() {
        push_predetermined_json_pointer(
            &mut selectors,
            "task:dependency-receipt-handoffs",
            "/dependency_receipt_handoffs",
        );
    }
    for index in 0..task.dependency_admissions.len() {
        push_predetermined_json_pointer(
            &mut selectors,
            format!("task:dependency-admission:{index}"),
            format!("/task/dependency_admissions/{index}"),
        );
    }
    if let Some(receipt) = task.receipt.as_ref() {
        for (index, _) in receipt.blockers.iter().enumerate() {
            push_predetermined_json_pointer(
                &mut selectors,
                format!("task-receipt:blocker:{index}"),
                format!("/task/receipt/blockers/{index}"),
            );
        }
    }
    for (index, gate) in task.gates.iter().enumerate() {
        if matches!(gate.status, GateStatus::Passed | GateStatus::Waived) {
            continue;
        }
        push_predetermined_json_pointer(
            &mut selectors,
            format!("task:unresolved-gate:{index}"),
            format!("/task/gates/{index}"),
        );
    }
    let criteria = task.assignment.effective_criteria(task.current_attempt.amendment.as_ref());
    let correction = task.current_attempt.amendment.as_ref()
        .and_then(|amendment| amendment.acceptance_criteria.as_deref());
    let mut retained_unresolved_criteria = 0_usize;
    for criterion in criteria.iter() {
        // Effective criteria can include rows from both sources; keep the
        // pointer on the actual retained row, not on a computed position.
        let from_correction = correction.and_then(|items| {
            items.iter().position(|item| item == criterion)
        });
        let (criteria_pointer, index) = if let Some(index) = from_correction {
            ("/task/current_attempt/amendment/acceptance_criteria", index)
        } else if let Some(index) = task.assignment.acceptance_criteria.iter()
            .position(|item| item == criterion)
        {
            ("/task/assignment/acceptance_criteria", index)
        } else {
            continue;
        };
        let passed = task.criterion_is_satisfied(&criterion.id);
        if !passed {
            let inline_eligible = criterion.id.len() <= MAX_PROJECTED_EXACT_STRING_BYTES;
            let retained_inline = inline_eligible
                && retained_unresolved_criteria < MAX_PROJECTED_OBLIGATIONS_PER_KIND;
            if retained_inline {
                retained_unresolved_criteria = retained_unresolved_criteria.saturating_add(1);
            }
            if !retained_inline
                || criterion.text.len() > MAX_PROJECTED_DETAIL_BYTES
                || criterion.evidence_policy.is_some()
            {
                push_predetermined_json_pointer(
                    &mut selectors,
                    format!("task:unresolved-criterion:{}", criterion.id),
                    format!("{criteria_pointer}/{index}"),
                );
            }
        }
    }
    // Recovery selectors expose the requested contract without grading its proof.
    if !task.assignment.required_evidence.is_empty() {
        push_predetermined_json_pointer(
            &mut selectors,
            "task:required-evidence",
            "/task/assignment/required_evidence",
        );
    }
    for (id, pointer) in [
        ("task:objective", "/task/assignment/objective"),
        ("task:stop-condition", "/task/assignment/stop_condition"),
    ] {
        push_predetermined_json_pointer(&mut selectors, id, pointer);
    }
    if task.current_attempt.amendment.is_some() {
        push_predetermined_json_pointer(
            &mut selectors,
            "task:active-amendment",
            "/task/current_attempt/amendment",
        );
    }
    if task
        .workspace_status
        .next_required_action
        .as_ref()
        .is_some_and(|action| action.len() > MAX_PROJECTED_PROSE_BYTES)
    {
        push_predetermined_json_pointer(
            &mut selectors,
            "task:next-required-action",
            "/task/workspace_status/next_required_action",
        );
    }
    for (id_field, json_field, values) in [
        ("read-scope", "read_scope", task.assignment.read_scope.len()),
        (
            "write-scope",
            "write_scope",
            task.assignment.write_scope.len(),
        ),
        (
            "dependency",
            "dependencies",
            task.assignment.dependencies.len(),
        ),
        ("risk-hint", "risk_hints", task.assignment.risk_hints.len()),
        (
            "prohibited-change",
            "prohibited_changes",
            task.assignment.prohibited_changes.len(),
        ),
        (
            "contract-claim",
            "contract_claims",
            task.assignment.contract_claims.len(),
        ),
    ] {
        for index in 0..values {
            push_predetermined_json_pointer(
                &mut selectors,
                format!("task:{id_field}:{index}"),
                format!("/task/assignment/{json_field}/{index}"),
            );
        }
    }
    if task.assignment.relation.is_some() {
        push_predetermined_json_pointer(
            &mut selectors,
            "task:relationship",
            "/task/assignment/relation",
        );
    }
    if task.assignment.architecture_contract_ref.is_some() {
        push_predetermined_json_pointer(
            &mut selectors,
            "task:architecture-contract-reference",
            "/task/assignment/architecture_contract_ref",
        );
    }
    if result.cold_review_context.is_some() {
        push_predetermined_json_pointer(
            &mut selectors,
            "task:cold-review-context",
            "/cold_review_context",
        );
    }
    let observation_start = task
        .observations
        .len()
        .saturating_sub(MAX_PROJECTED_RECENT_OBSERVATIONS);
    for index in observation_start..task.observations.len() {
        push_predetermined_json_pointer(
            &mut selectors,
            format!("task:recent-observation:{index}"),
            format!("/task/observations/{index}"),
        );
    }
    if let Some(receipt) = task.receipt.as_ref() {
        let validation_ids: BTreeSet<_> = receipt.validation_call_ids.iter().collect();
        for (index, call) in task.validation_calls.iter().enumerate() {
            if selectors.len() == MAX_PREDETERMINED_JSON_POINTERS {
                break;
            }
            if validation_ids.contains(&call.call_id) {
                push_predetermined_json_pointer(
                    &mut selectors,
                    format!("task:validation-call:{}", call.call_id),
                    format!("/task/validation_calls/{index}"),
                );
            }
        }
        append_receipt_projection_json_pointers(
            &mut selectors,
            receipt,
            "/task/receipt",
            "task-receipt",
            0,
        );
    }
    selectors
}

fn bounded_task_projection_metadata<T: Serialize>(
    full: &T,
    mut essential_inline: JsonValue,
    predetermined_json_pointers: Vec<codex_tools::ToolOutputProjectionJsonPointer>,
) -> Option<codex_tools::ToolOutputProjectionMetadata> {
    let spillable = serde_json::to_string(full).ok()?;
    let inline_bytes = serde_json::to_vec(&essential_inline).ok()?.len();
    if inline_bytes > TASK_OUTPUT_INLINE_LIMIT_BYTES {
        tracing::error!(
            inline_bytes,
            inline_limit = TASK_OUTPUT_INLINE_LIMIT_BYTES,
            "bounded task output projection exceeded its hard inline limit"
        );
        essential_inline = json!({
            "assignment_id": essential_inline.get("assignment_id"),
            "attempt_id": essential_inline.get("attempt_id"),
            "status": essential_inline.get("status").or_else(|| essential_inline.get("attempt_state")),
            "projection_truncated": true,
            "omitted_item_counts": essential_inline.get("omitted_item_counts"),
        });
    }
    Some(codex_tools::ToolOutputProjectionMetadata {
        outcome: codex_tools::ToolOutputOutcome::Success,
        diagnostic_class: codex_tools::ToolOutputDiagnosticClass::Normal,
        fragments: Vec::new(),
        spillable_text: vec![spillable.into()],
        essential_inline,
        requested_limit: Some(TASK_OUTPUT_INLINE_LIMIT_BYTES),
        predetermined_ranges: Vec::new(),
        predetermined_json_pointers,
    })
}

#[derive(Debug, Serialize)]
struct SetAgentGateResult {
    gate: AgentGate,
}

#[derive(Debug, Serialize)]
struct AmendAgentTaskResult {
    attempt: Attempt,
}

#[derive(Debug, Serialize)]
struct AgentAttemptResult {
    attempt: Attempt,
    receipt: Option<AgentReceipt>,
    acceptance: &'static str,
}

#[derive(Debug, Serialize)]
struct CompactAgentAttemptResult {
    attempt: Attempt,
    receipt: JsonValue,
    compact_handoff: CompactHandoff,
    full_receipt_recovery: JsonValue,
    acceptance: &'static str,
}

#[derive(Debug, Serialize)]
struct WaiveAgentGateResult {
    gate: AgentGate,
}

#[derive(Debug, Serialize)]
struct AbandonAgentTaskResult {
    receipt: AgentReceipt,
}

macro_rules! impl_json_output {
    ($output:ty, $tool_name:expr) => {
        impl ToolOutput for $output {
            fn log_preview(&self) -> String {
                tool_output_json_text(self, $tool_name)
            }

            fn success_for_logging(&self) -> bool {
                true
            }

            fn projection_metadata(&self) -> Option<codex_tools::ToolOutputProjectionMetadata> {
                crate::tools::handlers::multi_agents_common::tool_output_projection_metadata(
                    self, true,
                )
            }

            fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
                tool_output_response_item(call_id, payload, self, Some(true), $tool_name)
            }

            fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
                tool_output_code_mode_result(self, $tool_name)
            }
        }
    };
}

impl ToolOutput for GetAgentTaskResult {
    fn log_preview(&self) -> String {
        tool_output_json_text(self, GET_AGENT_TASK_TOOL)
    }

    fn log_output_stats(&self) -> Option<(usize, usize)> {
        let bytes = self.handoff_recovery.as_ref()?.get("canonical_bytes")?.as_u64()?;
        // The retained handoff and log preview serialize the same fields as
        // compact, single-line JSON. Recovery metadata is not serialized there.
        Some((usize::try_from(bytes).ok()?, 1))
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn projection_metadata(&self) -> Option<codex_tools::ToolOutputProjectionMetadata> {
        let projection = task_projection(self);
        if !self.receipt_handoffs.is_empty() {
            // Full evaluation evidence lives in handoff_recovery's artifact;
            // do not automatically drain it back into the summary response.
            return bounded_task_projection_metadata(
                &projection,
                projection.clone(),
                Vec::new(),
            );
        }
        bounded_task_projection_metadata(
            self,
            projection,
            task_projection_json_pointers(self),
        )
    }

    fn canonical_result(&self, _payload: &ToolPayload) -> Option<codex_tools::CanonicalToolResult> {
        if !self.receipt_handoffs.is_empty() {
            return Some(codex_tools::CanonicalToolResult::json(task_projection(self)));
        }
        serde_json::to_value(self)
            .ok()
            .map(codex_tools::CanonicalToolResult::json)
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        if !self.receipt_handoffs.is_empty() {
            return tool_output_response_item(
                call_id, payload, &task_projection(self), Some(true), GET_AGENT_TASK_TOOL,
            );
        }
        tool_output_response_item(call_id, payload, self, Some(true), GET_AGENT_TASK_TOOL)
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        if !self.receipt_handoffs.is_empty() {
            return task_projection(self);
        }
        tool_output_code_mode_result(self, GET_AGENT_TASK_TOOL)
    }
}

impl ToolOutput for SubmitAgentReceiptResult {
    fn log_preview(&self) -> String {
        tool_output_json_text(self, SUBMIT_AGENT_RECEIPT_TOOL)
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn projection_metadata(&self) -> Option<codex_tools::ToolOutputProjectionMetadata> {
        bounded_task_projection_metadata(
            self,
            bounded_receipt_projection(&self.receipt),
            receipt_projection_json_pointers(&self.receipt),
        )
    }

    fn canonical_result(&self, _payload: &ToolPayload) -> Option<codex_tools::CanonicalToolResult> {
        serde_json::to_value(self)
            .ok()
            .map(codex_tools::CanonicalToolResult::json)
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        tool_output_response_item(
            call_id,
            payload,
            self,
            Some(true),
            SUBMIT_AGENT_RECEIPT_TOOL,
        )
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        tool_output_code_mode_result(self, SUBMIT_AGENT_RECEIPT_TOOL)
    }
}
impl_json_output!(SetAgentGateResult, SET_AGENT_GATE_TOOL);
impl_json_output!(AmendAgentTaskResult, AMEND_AGENT_TASK_TOOL);
impl_json_output!(AgentAttemptResult, GET_AGENT_TASK_TOOL);
impl_json_output!(CompactAgentAttemptResult, GET_AGENT_TASK_TOOL);
impl_json_output!(WaiveAgentGateResult, WAIVE_AGENT_GATE_TOOL);
impl_json_output!(AbandonAgentTaskResult, ABANDON_AGENT_TASK_TOOL);

fn get_agent_task_spec() -> ToolSpec {
    function_spec(
        GET_AGENT_TASK_TOOL,
        "Read a durable task. In the full result, use result.task.current_attempt.state, result.task.receipt, and result.task for gates, evidence and recent observations. \
         With attempt_id, recover that exact result.attempt and its sealed result.receipt at the top level, even after a follow-up; this historical result is not acceptance or current gate state. \
         Exact lookups automatically decode valid completed, unblocked message-only V1 handoffs admitted with that format. Use full_receipt_recovery to retrieve the original receipt; other attempts already return the full receipt. \
         Bound Reviewers, Verifiers and Integrators use their OWN assignment_id for compact \
         target/dependency handoffs. Recover only needed contract, receipt or evidence fields \
         with read_tool_output using canonical_recovery.artifact_id and the supplied JSON pointers. \
         A typed worker reading its own task may get the original launch capsule separately: use \
         read_tool_output with bootstrap_recovery.artifact_id and its json_pointer to read it exactly. \
         The assignment and current attempt remain the effective contract inputs. \
         Summaries and worker declarations are not proof or workspace-freshness claims; null \
         receipts mean unavailable. Current attempts are separate from pinned admission provenance. \
         Handoffs include no transcripts. Root and active subagents may read tasks in this team.",
        object_schema(
            [
                (
                    "assignment_id",
                    JsonSchema::string(Some(
                        "UUIDv7 assignment identifier from spawn_agent; use your own ID for evaluation handoffs.".to_string(),
                    )),
                ),
                (
                    "observation_limit",
                    JsonSchema {
                        minimum: Some(0.into()),
                        maximum: Some(usize::MAX.into()),
                        ..JsonSchema::integer(Some(
                            "Number of newest observations to return. Defaults to 20; capped at 100.".into(),
                        ))
                    }.allow_null(),
                ),
                (
                    "attempt_id",
                    JsonSchema::string(Some("Optional exact producer attempt from a completion result_recovery reference.".into())).allow_null(),
                ),
                (
                    "compact_handoff",
                    JsonSchema::boolean(Some("Exact receipt view. Omit for automatic projection when the stored handoff contract applies. Pass false to recover the original full receipt. Neither view establishes acceptance.".into())),
                ),
            ],
            &["assignment_id"],
        ),
    )
}

fn submit_agent_receipt_spec() -> ToolSpec {
    let architecture_criterion = object_schema(
        [
            (
                "evidence_policy",
                crate::tools::handlers::multi_agents_spec::criterion_evidence_policy_schema(),
            ),
            (
                "id",
                JsonSchema::string(Some("Stable acceptance-criterion id.".to_string())),
            ),
            (
                "text",
                JsonSchema::string(Some("Required observable outcome.".to_string())),
            ),
        ],
        &["id", "text"],
    );
    let architecture_scope = object_schema(
        [
            (
                "path",
                JsonSchema::string(Some("Repository-relative path.".to_string())),
            ),
            (
                "recursive",
                JsonSchema::boolean(Some(
                    "Whether this scope includes descendants of path.".to_string(),
                )),
            ),
        ],
        &["path", "recursive"],
    );
    let architecture_contract = object_schema(
        [
            (
                "schema_version",
                JsonSchema::integer(Some(
                    "ArchitectureContractV1 version; currently 1.".to_string(),
                )),
            ),
            (
                "objective",
                JsonSchema::string(Some("Authoritative worker objective.".to_string())),
            ),
            (
                "acceptance_criteria",
                JsonSchema::array(
                    architecture_criterion,
                    Some("Authoritative worker acceptance criteria.".to_string()),
                ),
            ),
            (
                "read_scope",
                JsonSchema::array(
                    architecture_scope.clone(),
                    Some("Canonical worker read scope: primary inputs and overlap identity, not a read restriction.".to_string()),
                ),
            ),
            (
                "write_scope",
                JsonSchema::array(
                    architecture_scope.clone(),
                    Some("Canonical worker write scope.".to_string()),
                ),
            ),
            (
                "stop_condition",
                JsonSchema::string(Some("Authoritative worker stop condition.".to_string())),
            ),
            (
                "risk_hints",
                string_array_schema("Canonical worker risk hints."),
            ),
            (
                "required_evidence",
                string_array_schema(
                    "Canonical worker evidence requirements. inspect:<normalized repository-relative file> requests a complete native read_file source_inspection receipt, not a test or semantic correctness claim.",
                ),
            ),
            (
                "prohibited_changes",
                // The worker assignment must equal this sealed list, and a
                // writable worker accepts typed prohibitions only.
                JsonSchema::array(
                    JsonSchema::one_of(
                        vec![
                            object_schema(
                                [
                                    ("kind", enum_schema(["paths"], "Prohibits changes under the listed scopes.")),
                                    ("scopes", JsonSchema::array(architecture_scope, None)),
                                ],
                                &["kind", "scopes"],
                            ),
                            object_schema(
                                [("kind", enum_schema(["create", "delete", "move"], "Prohibits this operation."))],
                                &["kind"],
                            ),
                        ],
                        None,
                    ),
                    Some("Canonical worker prohibitions. Typed entries only, e.g. [{\"kind\":\"delete\"}]; use [] for none. Free-text strings cannot authorize a writable worker.".to_string()),
                ),
            ),
            (
                "contract_claims",
                string_array_schema("Canonical worker contract claims."),
            ),
        ],
        &[
            "schema_version",
            "objective",
            "acceptance_criteria",
            "read_scope",
            "write_scope",
            "stop_condition",
            "risk_hints",
            "required_evidence",
            "prohibited_changes",
            "contract_claims",
        ],
    );
    let criterion_result = object_schema(
        [
            (
                "criterion_id",
                JsonSchema::string(Some(
                    "Acceptance-criterion id from the current effective contract, including original criteria and any additions.".to_string(),
                )),
            ),
            (
                "status",
                enum_schema(
                    ["passed", "failed", "not_run"],
                    "Result for this acceptance criterion.",
                ),
            ),
            (
                "evidence",
                JsonSchema::string(Some(
                    "Optional short explanation when evidence needs interpretation. For each passing criterion without an explicit evidence reference, the harness attaches an unambiguous owned source-inspection or validation call for the required input unless validation_call_ids is explicitly empty. The store still validates freshness and applicability; this does not infer coverage or correctness.".to_string(),
                )).allow_null(),
            ),
            (
                "evidence_ref",
                object_schema([
                    ("call_id", JsonSchema::string(Some("Successful owned validation ID; automatically included in the receipt's validation call list.".to_string()))),
                    ("workspace_id", JsonSchema::string(Some("Omit to use the bound assignment's workspace.".to_string())).allow_null()),
                    ("evidence_epoch", JsonSchema {
                        minimum: Some(0.into()),
                        maximum: Some(u64::MAX.into()),
                        ..JsonSchema::integer(Some("Omit to use the validation call's recorded end_epoch.".into()))
                    }.allow_null()),
                    ("kind", enum_schema(["validation_execution", "source_inspection"], "Omit to use the recorded producer kind. Source inspection proves a complete hash-bound read, not semantic correctness; execution alone does not establish test coverage or deployment.").allow_null()),
                ], &["call_id"]).allow_null(),
            ),
        ],
        &["criterion_id", "status"],
    );
    let declared_change = object_schema(
        [
            (
                "path",
                JsonSchema::string(Some("Repository-relative changed path.".to_string())),
            ),
            (
                "summary",
                JsonSchema::string(Some("Concise description of the change.".to_string())),
            ),
        ],
        &["path", "summary"],
    );

    function_spec(
        SUBMIT_AGENT_RECEIPT_TOOL,
        "Seal the calling typed agent's receipt against its bound assignment and current attempt. \
         The caller cannot select an assignment or attempt, and a sealed receipt is immutable. \
         An abandoned receipt can only report not_run criteria; it does not resolve requirements.",
        object_schema(
            [
                (
                    "status",
                    enum_schema(
                        [
                            "completed",
                            "needs_main",
                            "blocked",
                            "failed",
                            "violated",
                            "abandoned",
                        ],
                        "Agent's terminal status claim.",
                    ),
                ),
                (
                    "summary",
                    JsonSchema::string(Some("Concise final task summary.".to_string())),
                ),
                (
                    "criterion_results",
                    JsonSchema::array(
                        criterion_result,
                        Some("One result for every effective acceptance criterion.".to_string()),
                    ),
                ),
                (
                    "declared_changes",
                    JsonSchema::array(
                        declared_change,
                        Some("Repository changes attributed to this attempt.".to_string()),
                    ),
                ),
                (
                    "validation_call_ids",
                    string_array_schema(
                        "Additional completed validation call IDs owned by this attempt. Omit for automatic citation; a listed ID may disambiguate. An explicit empty list does not infer missing criterion references.",
                    ).allow_null(),
                ),
                (
                    "blockers",
                    string_array_schema("Blockers that prevented completion. Omit when empty."),
                ),
                (
                    "risks",
                    string_array_schema("Known remaining risks or uncertainties. Omit when empty."),
                ),
                (
                    "next_action",
                    JsonSchema::string(Some(
                        "Include only when the root agent needs a concrete follow-up action."
                            .to_string(),
                    )).allow_null(),
                ),
                ("architecture_contract", architecture_contract.allow_null()),
            ],
            &["status", "summary", "criterion_results", "declared_changes"],
        ),
    )
}

fn set_agent_gate_spec() -> ToolSpec {
    function_spec(
        SET_AGENT_GATE_TOOL,
        "Submit an evidence-backed gate verdict. Subagents cannot seal gates; root must independently review their receipts. Use waive_agent_gate for permitted soft-gate waivers.",
        object_schema(
            [
                ("assignment_id", assignment_id_schema()),
                ("expected_attempt_id", JsonSchema::string(Some("Exact target attempt_id from the task or cold review context you evaluated. Stale verdicts are rejected; recover and evaluate the current attempt before retrying.".to_string()))),
                (
                    "gate",
                    enum_schema(
                        ["risk", "review", "verification", "mutation", "ownership"],
                        "Gate kind to evaluate.",
                    ),
                ),
                (
                    "status",
                    enum_schema(
                        [
                            "pending",
                            "passed",
                            "changes_requested",
                            "failed",
                            "violated",
                        ],
                        "Gate verdict. Waived is intentionally unavailable here.",
                    ),
                ),
                (
                    "reason",
                    JsonSchema::string(Some(
                        "Concise evidence-backed reason for the verdict.".to_string(),
                    )),
                ),
            ],
            &["assignment_id", "expected_attempt_id", "gate", "status", "reason"],
        ),
    )
}

fn amend_agent_task_spec() -> ToolSpec {
    let criterion = object_schema(
        [
            (
                "evidence_policy",
                crate::tools::handlers::multi_agents_spec::criterion_evidence_policy_schema(),
            ),
            (
                "id",
                JsonSchema::string(Some("Stable criterion id.".to_string())),
            ),
            (
                "text",
                JsonSchema::string(Some("Required outcome for this criterion.".to_string())),
            ),
        ],
        &["id", "text"],
    );
    function_spec(
        AMEND_AGENT_TASK_TOOL,
        "Create the one allowed correction attempt for a sealed worker assignment \
         after its review gate requests changes. A typed correction adds to the original \
         contract; it cannot revise an original criterion or its evidence policy. This updates \
         the durable binding but does not notify or start the worker. Use followup_task to request \
         the correction; the worker must recover its current attempt and effective contract before acting.",
        object_schema(
            [
                ("assignment_id", assignment_id_schema()),
                (
                    "reason",
                    JsonSchema::string(Some("Why a correction attempt is required.".to_string())),
                ),
                (
                    "objective",
                    JsonSchema::string(Some(
                        "Additional objective detail; the original objective still applies to a typed correction.".to_string(),
                    )),
                ),
                (
                    "acceptance_criteria",
                    JsonSchema::array(
                        criterion,
                        Some(
                            "Additional acceptance criteria for a typed correction; original IDs retain their original text and evidence policy."
                                .to_string(),
                        ),
                    ),
                ),
                (
                    "stop_condition",
                    JsonSchema::string(Some(
                        "Additional stop-condition detail; the original stop condition still applies to a typed correction.".to_string(),
                    )),
                ),
            ],
            &["assignment_id", "reason"],
        ),
    )
}

fn waive_agent_gate_spec() -> ToolSpec {
    function_spec(
        WAIVE_AGENT_GATE_TOOL,
        "Waive a pending soft review or verification gate with an explicit reason. \
         Other gate kinds cannot be waived.",
        object_schema(
            [
                ("assignment_id", assignment_id_schema()),
                (
                    "gate",
                    enum_schema(["review", "verification"], "Pending soft gate to waive."),
                ),
                (
                    "reason",
                    JsonSchema::string(Some("Why the gate is safe to waive.".to_string())),
                ),
            ],
            &["assignment_id", "gate", "reason"],
        ),
    )
}

fn abandon_agent_task_spec() -> ToolSpec {
    function_spec(
        ABANDON_AGENT_TASK_TOOL,
        "Seal the assignment's current active attempt as abandoned and release its \
         task lease. When settling redundant work, supply expected_attempt_id to avoid abandoning a replacement attempt. \
         This releases occupancy only. No evidence is accepted and no original requirement or delegation coverage is resolved.",
        object_schema(
            [
                ("assignment_id", assignment_id_schema()),
                (
                    "expected_attempt_id",
                    JsonSchema::string(Some("Optional exact attempt ID the caller intends to abandon; a changed attempt is refused without abandonment.".to_string())),
                ),
                (
                    "reason",
                    JsonSchema::string(Some("Why the active task is being abandoned.".to_string())),
                ),
            ],
            &["assignment_id", "reason"],
        ),
    )
}

fn function_spec(name: &str, description: &str, parameters: JsonSchema) -> ToolSpec {
    ToolSpec::Function(ResponsesApiTool {
        name: name.to_string(),
        description: description.to_string(),
        strict: false,
        defer_loading: None,
        parameters,
        output_schema: None,
    })
}

fn assignment_id_schema() -> JsonSchema {
    JsonSchema::string(Some(
        "UUIDv7 assignment identifier returned by spawn_agent.".to_string(),
    ))
}

fn string_array_schema(description: &str) -> JsonSchema {
    JsonSchema::array(JsonSchema::string(None), Some(description.to_string()))
}

fn enum_schema<const N: usize>(values: [&str; N], description: &str) -> JsonSchema {
    JsonSchema::string_enum(
        values
            .into_iter()
            .map(|value| JsonValue::String(value.to_string()))
            .collect(),
        Some(description.to_string()),
    )
}

fn object_schema<const N: usize>(
    properties: [(&str, JsonSchema); N],
    required: &[&str],
) -> JsonSchema {
    JsonSchema::object(
        properties
            .into_iter()
            .map(|(name, schema)| (name.to_string(), schema))
            .collect(),
        Some(required.iter().map(|name| (*name).to_string()).collect()),
        Some(false.into()),
    )
}

#[path = "partial_result.rs"]
mod partial_result;


