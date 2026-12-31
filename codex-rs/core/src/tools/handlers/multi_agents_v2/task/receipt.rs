//! Seal the bound attempt's receipt with its owned evidence and any unexercised changes.
mod correction;
mod sources;

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::agent::attempt_result::stored_attempt_locator;
use crate::agent::receipt_text::receipt_handoff;
use codex_agent_task_store::AgentStatusClaim;
use codex_agent_task_store::AgentTask;
use codex_agent_task_store::CriterionEvidencePolicy;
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
    "For report_only, include nonblank evidence of the result and inputs. ",
    "For a passed source_inspection criterion, read the final file completely, then omit evidence_ref to cite that read. ",
    "If blocked, report the affected criteria and actual evidence; do not claim a pass.",
);
const RECONCILE_DRAFT: &str =
    "Use agent_task/get with both IDs omitted to read your active contract. Correct the reported draft defect using the repository-relative net-delta paths named in the error. Do not claim changes attributed to another writer. If scope or attribution remains blocked, report it instead of retrying unchanged.";
const INSPECT_RECEIPT_SCOPE: &str =
    "Use agent_task/get with both IDs omitted to confirm your write_scope. If the assigned scope cannot be sealed within the reported limit, submit status=blocked with the blocker and available evidence instead of retrying unchanged or omitting changes.";
const NOTHING_TO_CITE: &str = concat!(
    "This attempt has no recorded complete read that the criterion can cite. ",
    "If its evidence policy is source_inspection, read that file completely. Then omit evidence_ref.",
);

pub(super) async fn handle_submit_agent_receipt(
    invocation: ToolInvocation,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    let ToolInvocation {
        session,
        step_context,
        tracker,
        payload,
        cancellation_token,
        ..
    } = invocation;
    let turn = Arc::clone(&step_context.turn);
    let submission = correction::decode(&payload)?;
    let mut arguments = function_arguments(payload)?;
    let coordinator = session.services.agent_control.task_coordinator();
    let binding = coordinator.binding_for_turn(&turn).ok_or_else(|| {
        FunctionCallError::RespondToModel(super::refusal(
            SUBMIT_AGENT_RECEIPT_TOOL, "the caller is not a typed agent with a bound task",
        ))
    })?;
    // The binding proves both assignment and attempt ownership. Never retarget a stale worker
    // binding to a newer correction attempt: the root must first refresh the binding explicitly.
    let task = coordinator
        .get_agent_task(binding.assignment_id, Some(0))
        .await
        .map_err(|error| task_store_error(SUBMIT_AGENT_RECEIPT_TOOL, error))?;
    if binding.attempt_id != task.current_attempt.attempt_id {
        return Err(FunctionCallError::RespondToModel(super::refusal(SUBMIT_AGENT_RECEIPT_TOOL, format_args!(
            "bound attempt {}, current attempt {}. {}",
            binding.attempt_id, task.current_attempt.attempt_id,
            receipt_attempt_recovery(binding.assignment_id, binding.attempt_id),
        ))));
    }
    let store = require_typed_store(coordinator, SUBMIT_AGENT_RECEIPT_TOOL)?;
    let args = correction::resolve(submission, &turn, &task, &mut arguments)?;
    let mut draft = args.into_receipt_draft(&task)?;
    // Plan publication is session-local and can run outside workspace admission.
    // Order completed admission with that owner through the durable seal; a
    // durable plan update in flight must not be mistaken for an empty plan.
    let admission_cancelled = || FunctionCallError::RespondToModel(
        "receipt cancelled before completed admission".into(),
    );
    let plan_store = &session.services.plan_store;
    let plan_publication = if draft.status == AgentStatusClaim::Completed {
        let publication = tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => return Err(admission_cancelled()),
            guard = plan_store.publication_guard() => guard,
        };
        if let Some(plan) = plan_store.execution_snapshot().await {
            // Persisted debt can refuse before waiting for workspace admission.
            cancellation_token.run_until_cancelled(require_resolved_receipt_plan(&session, &plan))
                .await.ok_or_else(admission_cancelled)??;
        }
        Some(publication)
    } else {
        None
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
                    super::refusal(SUBMIT_AGENT_RECEIPT_TOOL, format_args!("no receipt was sealed. {busy}")),
                )))?,
        })
    } else { None };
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
    // The store validates declarations at the seal. Don't open worker-supplied paths
    // before then: prefer the host ledger, and confine any fallback to this assignment.
    let fallback = if draft.host_written_paths.is_none()
        && !draft.declared_changes.is_empty()
        && !task.assignment.write_scope.is_empty()
    {
        let owner = coordinator.get_agent_task_authorization(binding.assignment_id).await
            .map_err(|error| task_store_error(SUBMIT_AGENT_RECEIPT_TOOL, error))?;
        let names = draft.declared_changes.iter().map(|change| change.path.clone()).collect::<Vec<_>>();
        tokio::task::spawn_blocking(move || {
            let root = std::path::Path::new(&owner.repo_root);
            names.into_iter()
                .filter_map(|name| codex_agent_task_store::normalize_repo_path(root, &name).ok())
                .filter(|name| owner.assignment.write_scope.iter().any(|scope| scope.covers_path(name)))
                .collect::<Vec<_>>()
        }).await.unwrap_or_default()
    } else {
        Vec::new()
    };
    let changed = draft.host_written_paths.as_ref().unwrap_or(&fallback);
    if !changed.is_empty() {
        let (uncovered, layouts) = crate::session::candidate::worker_handoff(
            &session, &turn, &tracker, &task, changed,
        ).await;
        draft.host_layouts = layouts;
        if let Some(files) = uncovered {
            draft.risks.push(files.record());
        }
    }
    if draft.needs_report_reads(&task.assignment, task.current_attempt.amendment.as_ref()) {
        let owner = coordinator.get_agent_task_authorization(binding.assignment_id).await
            .map_err(|error| task_store_error(SUBMIT_AGENT_RECEIPT_TOOL, error))?;
        draft.report_reads = Some(cancellation_token.run_until_cancelled(sources::reconcile(
            &session, &step_context, &task, &owner.repo_root, &draft, &arguments,
        )).await.ok_or_else(admission_cancelled)??);
    }
    let receipt = store
        .submit_agent_receipt(binding.attempt_id, draft)
        .await
        .map_err(|error| receipt_store_error(error, binding.assignment_id, binding.attempt_id))?;
    turn.extension_data.remove::<correction::Pending>();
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

const UNRESOLVED_RECEIPT_PLAN: &str =
    "no receipt was sealed. The worker's current plan still has unresolved obligations.";
const RESOLVE_BEFORE_SEALING: &str = concat!(
    "Finish the plan first: complete its unfinished steps, follow owner, evidence and operation of each open row, then submit again. ",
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
        super::refusal(SUBMIT_AGENT_RECEIPT_TOOL, UNRESOLVED_RECEIPT_PLAN),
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
        super::refusal(SUBMIT_AGENT_RECEIPT_TOOL, message),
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
            return FunctionCallError::RespondToModel(super::refusal(SUBMIT_AGENT_RECEIPT_TOOL, format_args!(
                "{error}. {}", receipt_attempt_recovery(assignment_id, attempt_id),
            )));
        }
        _ => return task_store_error(SUBMIT_AGENT_RECEIPT_TOOL, error),
    };
    receipt_validation_refusal(reason, error.to_string(), correction)
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SubmitAgentReceiptArgs {
    status: AgentStatusClaim,
    summary: String,
    criterion_results: Vec<ReceiptCriterionArgs>,
    #[serde(default)]
    declared_changes: Vec<DeclaredChangeArgs>,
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
        if matches!(
            self.status,
            AgentStatusClaim::Completed | AgentStatusClaim::NeedsMain
        ) {
            for result in &mut criterion_results {
                if result.status == CriterionStatus::Passed && result.evidence_ref.is_none() {
                    result.evidence_ref = citable_read(task, &result.criterion_id)
                        .map(|call| CriterionEvidenceRef { call_id: call.call_id.clone() });
                }
            }
        }
        // The store still validates ownership, success and current applicability at the seal.
        let validation_call_ids: BTreeSet<_> = criterion_results
            .iter()
            .filter_map(|criterion| criterion.evidence_ref.as_ref())
            .map(|reference| reference.call_id.clone())
            .collect();
        Ok(ReceiptDraft {
            report_reads: None,
            status: self.status,
            summary: self.summary,
            criterion_results,
            declared_changes: self
                .declared_changes
                .into_iter()
                .map(DeclaredChangeArgs::into_declared_change)
                .collect(),
            validation_call_ids: validation_call_ids.into_iter().collect(),
            blockers: self.blockers,
            risks: self.risks,
            next_action: self.next_action,
            host_written_paths: None,
            host_layouts: Default::default(),
        })
    }
}

/// The attempt's latest read of the file that the criterion requires, if that record is intact.
fn citable_read<'a>(task: &'a AgentTask, criterion_id: &str) -> Option<&'a ValidationCall> {
    let attempt = &task.current_attempt;
    let criteria = task.assignment.effective_criteria(attempt.amendment.as_ref());
    let CriterionEvidencePolicy { kind: CriterionEvidenceRequirement::SourceInspection, required_evidence } =
        &criteria.iter().find(|criterion| criterion.id == criterion_id)?.evidence_policy
    else {
        return None;
    };
    task.validation_calls
        .iter()
        .rfind(|call| {
            call.attempt_id == attempt.attempt_id && required_evidence.as_ref() == Some(&call.command_summary)
        })
        .filter(|call| call.is_intact_inspection())
}

#[derive(Debug, Deserialize, Serialize)]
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
                .map(|reference| reference.resolve(task, &self.criterion_id))
                .transpose()?,
            criterion_id: self.criterion_id,
            status: self.status,
            evidence: self.evidence,
        })
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ReceiptEvidenceRefArgs {
    call_id: String,
}

impl ReceiptEvidenceRefArgs {
    fn resolve(
        self,
        task: &AgentTask,
        criterion_id: &str,
    ) -> Result<CriterionEvidenceRef, FunctionCallError> {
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
        if let Some(call) = call {
            return Ok(CriterionEvidenceRef { call_id: call.call_id.clone() });
        }
        let correction = match citable_read(task, criterion_id) {
            Some(read) => format!(
                "Omit evidence_ref to cite the latest read of {} automatically, or cite its exact call_id {}.",
                read.command_summary, read.call_id,
            ),
            None => NOTHING_TO_CITE.into(),
        };
        Err(receipt_validation_refusal(
            "receipt_evidence_reference",
            format!(
                "criterion {criterion_id} cites {}, which is not a recorded source inspection of the bound attempt {attempt_id}",
                self.call_id,
            ),
            &correction,
        ))
    }
}

#[derive(Debug, Deserialize, Serialize)]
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
