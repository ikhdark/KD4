use std::collections::BTreeSet;
use std::sync::Arc;

use crate::agent::attempt_result::stored_attempt_locator;
use crate::agent::receipt_text::receipt_handoff;
use codex_agent_task_store::AgentStatusClaim;
use codex_agent_task_store::AgentTask;
use codex_agent_task_store::CriterionEvidenceKind;
use codex_agent_task_store::CriterionEvidenceRef;
use codex_agent_task_store::CriterionEvidenceRequirement;
use codex_agent_task_store::CriterionResult;
use codex_agent_task_store::CriterionStatus;
use codex_agent_task_store::DeclaredChange;
use codex_agent_task_store::ReceiptDraft;
use codex_agent_task_store::StoreError;
use codex_agent_task_store::ValidationCall;
use serde::Deserialize;

use super::FunctionCallError;
use super::SUBMIT_AGENT_RECEIPT_TOOL;
use super::ToolInvocation;
use super::ToolOutput;
use super::boxed_tool_output;
use super::function_arguments;
use super::parse_arguments;
use super::require_typed_store;
use super::task_store_error;
use codex_agent_task_store::AgentReceipt;
use super::projection::bounded_receipt_projection;
use super::projection::bounded_task_projection_metadata;
use super::projection::canonical_task_json;
use super::projection::receipt_projection_json_pointers;
use super::super::*;

const SEALED_AS_SUBMITTED: &str = "Sealed as submitted; read it back with result_recovery.";
const UNLISTED_CHANGES_RISK: &str =
    "Files changed by this attempt may be missing: neither the worker nor a complete host record lists them.";
const RECONCILE_CRITERION: &str = concat!(
    "Use agent_task/get with both IDs omitted to read your active task. ",
    "Submit one criterion_results entry per effective criterion in the assignment and current attempt amendment. ",
    "For a passed criterion that requires native proof, cite the applicable owned call's criterion_evidence.call_id as evidence_ref.call_id when automatic citation cannot resolve it. ",
    "If blocked, report the affected criteria and actual evidence; do not claim a pass.",
);
const RECONCILE_DRAFT: &str =
    "Use agent_task/get with both IDs omitted to read your active contract. Correct the reported draft defect using the repository-relative net-delta paths named in the error. Do not claim changes attributed to another writer. If scope or attribution remains blocked, report it instead of retrying unchanged.";
const INSPECT_RECEIPT_SCOPE: &str =
    "Use agent_task/get with both IDs omitted to confirm your write_scope. If the assigned scope cannot be sealed within the reported limit, submit status=blocked with the blocker and available evidence instead of retrying unchanged or omitting changes.";
const CITE_RECORDED_CALL: &str =
    "Cite evidence_ref.call_id exactly as returned in the call's criterion_evidence.";
const CITE_EXACT_CALL: &str =
    "Use the exact call ID returned in the successful owned call's criterion_evidence.";
const CITE_ENDED_CALL: &str =
    "Use evidence from a successful owned call with a recorded end epoch.";

pub(super) async fn handle_submit_agent_receipt(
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
            "{SUBMIT_AGENT_RECEIPT_TOOL}: bound attempt {}, current attempt {}. {}",
            binding.attempt_id, task.current_attempt.attempt_id,
            receipt_attempt_recovery(binding.assignment_id, binding.attempt_id),
        )));
    }
    let store = require_typed_store(coordinator, SUBMIT_AGENT_RECEIPT_TOOL)?;
    let mut draft = args.into_receipt_draft(&task)?;
    // Plan publication is session-local and can run outside workspace admission.
    // Order completed admission with that owner through the durable seal; a
    // durable plan update in flight must not be mistaken for an empty plan.
    let admission_cancelled = || FunctionCallError::RespondToModel(
        "receipt cancelled before completed admission".into(),
    );
    let plan_store = &session.services.plan_store;
    let (plan_publication, mut completed_plan) = if draft.status == AgentStatusClaim::Completed {
        let publication = tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => return Err(admission_cancelled()),
            guard = plan_store.publication_guard() => guard,
        };
        let plan = plan_store.execution_snapshot().await;
        if let Some(plan) = &plan {
            // Persisted debt can refuse before waiting for workspace admission.
            cancellation_token.run_until_cancelled(require_resolved_receipt_plan(&session, plan))
                .await.ok_or_else(admission_cancelled)??;
        }
        (Some(publication), plan)
    } else {
        (None, None)
    };
    // Same order as patch publication: workspace lease, then SQLite writer.
    // Cancellation/timeout withdraws this wait only; no other writer is interrupted.
    let _handoff_lease = if !task.assignment.write_scope.is_empty() {
        let primary = crate::tools::handlers::wait_for_observed_tool_environment(
            &step_context.environments, &cancellation_token,
        ).await?.ok_or_else(|| FunctionCallError::RequiredOperationBlocked("receipt: local source environment unavailable".into()))?;
        Some(tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => return Err(FunctionCallError::RespondToModel("receipt cancelled before handoff capture".into())),
            // Nothing was written, and a busy workspace does not establish that this
            // turn cannot proceed. The worker decides whether and when to submit again.
            result = crate::workspace_operation_gate::acquire_patch_operation_with_timeout(primary.native_cwd()) =>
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
            _ = cancellation_token.cancelled() => return Err(admission_cancelled()),
            () = crate::session::turn_execution::observe_plan_validation(&session, &turn, plan) => {}
        }
        cancellation_token.run_until_cancelled(require_resolved_receipt_plan(&session, plan))
            .await.ok_or_else(admission_cancelled)??;
    }
    // A patch can finish while we wait for the workspace. Read its ledger
    // under the same lease that protects the dispatch-to-handoff comparison.
    draft.host_written_paths = coordinator.attempt_written_paths(binding.attempt_id);
    if draft.host_written_paths.is_none()
        && draft.status != AgentStatusClaim::Completed
        && draft.declared_changes.is_empty()
        && !task.assignment.write_scope.is_empty()
    {
        draft.risks.push(UNLISTED_CHANGES_RISK.into());
    }
    let receipt = store
        .submit_agent_receipt(binding.attempt_id, draft)
        .await
        .map_err(|error| receipt_store_error(error, binding.assignment_id, binding.attempt_id))?;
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

const RESOLVE_BEFORE_SEALING: &str = concat!(
    "Follow the exact owner, evidence and operation on each open row. After the plan is resolved, submit again. ",
    "If blocked, leave the affected IDs open and submit status=blocked with blockers and criterion_results.",
);

async fn require_resolved_receipt_plan(
    session: &crate::session::Session,
    plan: &crate::plan_store::PlanExecutionSnapshot,
) -> Result<(), FunctionCallError> {
    if plan.obligations.unresolved.is_empty() {
        return Ok(());
    }
    let mut failure = codex_protocol::tool_failure::ToolFailure::no_effects(
        codex_protocol::tool_failure::ToolFailureCode::InvalidInput,
        format!("{SUBMIT_AGENT_RECEIPT_TOOL}: no receipt was sealed. The worker's current plan still has unresolved obligations."),
    );
    let obligations = session.open_work_repair(plan).await;
    failure.safe_next_actions = vec![format!("{RESOLVE_BEFORE_SEALING}\n{obligations}")];
    Err(FunctionCallError::structured(failure))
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

fn receipt_attempt_recovery(
    assignment_id: codex_agent_task_store::AssignmentId,
    attempt_id: codex_agent_task_store::AttemptId,
) -> String {
    format!(
        "Use agent_task/get with assignment_id={assignment_id}, attempt_id={attempt_id} to read the original attempt and any sealed receipt. Do not resubmit from this turn; only the root can authorize a correction."
    )
}

fn receipt_store_error(
    error: StoreError,
    assignment_id: codex_agent_task_store::AssignmentId,
    attempt_id: codex_agent_task_store::AttemptId,
) -> FunctionCallError {
    // These contract rejections cannot reach the receipt transaction's COMMIT.
    // A storage error, including from COMMIT itself, retains unknown effects.
    let (reason, correction) = match &error {
        StoreError::CriterionResultsInvalid(_) => (
            "receipt_criteria",
            RECONCILE_CRITERION,
        ),
        StoreError::InvalidAssignment(_) => (
            "receipt_assignment",
            RECONCILE_DRAFT,
        ),
        StoreError::InvalidScope(_) => (
            "receipt_scope",
            INSPECT_RECEIPT_SCOPE,
        ),
        StoreError::AttemptSealed(_) | StoreError::AttemptNotActive(_) | StoreError::ReceiptAlreadySealed(_) => {
            return FunctionCallError::RespondToModel(format!(
                "{SUBMIT_AGENT_RECEIPT_TOOL}: {error}. {}",
                receipt_attempt_recovery(assignment_id, attempt_id),
            ));
        }
        _ => return task_store_error(SUBMIT_AGENT_RECEIPT_TOOL, error),
    };
    receipt_validation_refusal(reason, error.to_string(), correction)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SubmitAgentReceiptArgs {
    status: AgentStatusClaim,
    summary: String,
    criterion_results: Vec<ReceiptCriterionArgs>,
    #[serde(default)]
    declared_changes: Vec<DeclaredChangeArgs>,
    validation_call_ids: Option<Vec<String>>,
    #[serde(default)]
    blockers: Vec<String>,
    #[serde(default)]
    risks: Vec<String>,
    next_action: Option<String>,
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
                    .map(|criterion| &criterion.evidence_policy)
                else { continue; };
                let kind = match policy.kind {
                    CriterionEvidenceRequirement::SourceInspection => CriterionEvidenceKind::SourceInspection,
                    CriterionEvidenceRequirement::ValidationExecution
                        if self.status == AgentStatusClaim::Completed
                            && policy.freshness == codex_agent_task_store::EvidenceFreshness::Current =>
                        CriterionEvidenceKind::ValidationExecution,
                    _ => continue,
                };
                let matching = || task.validation_calls.iter().filter(|call| {
                    call.attempt_id == attempt.attempt_id && policy.matches_summary(&call.command_summary)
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
        let attempt_id = &task.current_attempt.attempt_id;
        let recorded = || {
            task.validation_calls
                .iter()
                .filter(|call| &call.attempt_id == attempt_id)
        };
        // Recorded ids carry a prefix that workers drop. The one recorded call
        // with this ending is the cited call; the store still validates it.
        let call = recorded()
            .find(|call| call.call_id == self.call_id)
            .or_else(|| {
                let suffix = format!(":{}", self.call_id);
                let mut calls = recorded().filter(|call| call.call_id.ends_with(&suffix));
                calls.next().filter(|_| calls.next().is_none())
            });
        let evidence_epoch = match self.evidence_epoch {
            Some(epoch) => epoch,
            None => {
                let Some(call) = call else {
                    // An id that is not a recorded call has no epoch to be missing.
                    return Err(receipt_validation_refusal(
                        "receipt_evidence_reference",
                        format!(
                            "{} is not a recorded validation or source-inspection call of the bound attempt {attempt_id}. {CITE_RECORDED_CALL}",
                            self.call_id,
                        ),
                        CITE_EXACT_CALL,
                    ));
                };
                call.evidence.end_epoch.ok_or_else(|| {
                    receipt_validation_refusal(
                        "receipt_evidence_reference",
                        format!(
                            "validation call {} has no recorded end epoch in the bound attempt",
                            self.call_id,
                        ),
                        CITE_ENDED_CALL,
                    )
                })?
            }
        };
        let kind = self
            .kind
            .or_else(|| {
                call.or_else(|| {
                    task.validation_calls
                        .iter()
                        .find(|call| call.call_id == self.call_id)
                })
                .and_then(ValidationCall::verified_evidence_kind)
            })
            .unwrap_or(codex_agent_task_store::CriterionEvidenceKind::ValidationExecution);
        Ok(codex_agent_task_store::CriterionEvidenceRef {
            call_id: call.map_or(self.call_id, |call| call.call_id.clone()),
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

impl DeclaredChangeArgs {
    fn into_declared_change(self) -> DeclaredChange {
        DeclaredChange {
            path: self.path,
            summary: self.summary,
        }
    }
}

#[derive(Debug)]
pub(super) struct SubmitAgentReceiptResult {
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

/// The worker wrote the receipt in this very call. Its direct reply carries what the host
/// recorded; scripts and the retained result keep the whole receipt.
#[derive(Serialize)]
struct SealedReceiptReply<'a> {
    receipt: &'static str,
    completion_evidence: JsonValue,
    /// Differs from the submission when the host added or resolved entries.
    risks: &'a [String],
    result_recovery: JsonValue,
}

impl ToolOutput for SubmitAgentReceiptResult {
    fn log_preview(&self) -> String {
        tool_output_json_text(self, SUBMIT_AGENT_RECEIPT_TOOL)
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        let reply = SealedReceiptReply {
            receipt: SEALED_AS_SUBMITTED,
            completion_evidence: bounded_receipt_projection(&self.receipt),
            risks: &self.receipt.risks,
            result_recovery: stored_attempt_locator(self.receipt.assignment_id, Some(self.receipt.attempt_id)),
        };
        tool_output_response_item(call_id, payload, &reply, Some(true), SUBMIT_AGENT_RECEIPT_TOOL)
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        tool_output_code_mode_result(self, SUBMIT_AGENT_RECEIPT_TOOL)
    }

    fn projection_metadata(&self) -> Option<codex_tools::ToolOutputProjectionMetadata> {
        bounded_task_projection_metadata(
            self,
            bounded_receipt_projection(&self.receipt),
            receipt_projection_json_pointers(&self.receipt),
        )
    }

    fn canonical_result(&self, _payload: &ToolPayload) -> Option<codex_tools::CanonicalToolResult> {
        canonical_task_json(self)
    }
}
