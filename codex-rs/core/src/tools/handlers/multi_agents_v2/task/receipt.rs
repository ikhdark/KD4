//! Seal the bound attempt's receipt with its owned evidence and any unexercised changes.
mod handoff;
mod kept;
mod owed;
mod sources;

pub(crate) use owed::settle_owed_report;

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
use super::require_typed_store;
use super::task_store_error;
use codex_agent_task_store::AgentReceipt;
use crate::turn_diff_tracker::ChangedLines;
use super::projection::bounded_receipt_projection;
use super::projection::bounded_task_projection_metadata;
use super::projection::canonical_task_json;
use super::projection::receipt_projection_json_pointers;
use super::super::*;

const SEALED_AS_SUBMITTED: &str = "Sealed. risks says where it differs from what you submitted; read it back with result_recovery.";
const RECONCILE_CRITERION: &str = concat!(
    "Use agent_task/get with both IDs omitted to read your active task. ",
    "Submit one criterion_results entry per effective criterion in the assignment and current attempt amendment. ",
    "For report_only, include nonblank evidence of the result and inputs. ",
    "For a passed source_inspection criterion, read the final file completely, then omit evidence_ref to cite that read. ",
    "If blocked, report the affected criteria and actual evidence; do not claim a pass.",
);
const RECONCILE_DRAFT: &str =
    "Use agent_task/get with both IDs omitted to read your active contract. Correct the reported draft defect using the repository-relative net-delta paths named in the error. Do not claim paths this attempt did not patch. If scope or attribution remains blocked, report it instead of retrying unchanged.";
const INSPECT_RECEIPT_SCOPE: &str =
    "Use agent_task/get with both IDs omitted to confirm your write_scope. If the assigned scope cannot be sealed within the reported limit, submit status=blocked with the blocker and available evidence instead of retrying unchanged or omitting changes.";
const NOTHING_TO_CITE: &str = concat!(
    "This attempt has no recorded complete read that the criterion can cite. ",
    "If its evidence policy is source_inspection, read that file completely. Then omit evidence_ref.",
);

/// A kept report whose reads were never completed. Root gets it with its results, as needs_main.
const UNCONFIRMED_SOURCES: &str = "The report claimed completion, but these sources do not support it yet:";
const CHECK_SOURCES: &str = "Check the sources listed in risks before relying on the findings that cite them.";

enum SourceCheck<'a> {
    Required,
    /// Seal without it and say which reads are missing.
    Unconfirmed(&'a str),
}

/// A typed worker that hands in, and the call it does that with.
struct Submitter<'a> {
    session: &'a Arc<crate::session::Session>,
    step: &'a crate::session::step_context::StepContext,
    tracker: &'a crate::tools::context::SharedTurnDiffTracker,
    call_id: &'a str,
    cancellation: &'a tokio_util::sync::CancellationToken,
    /// The refusal reaches the model whole, so lines shown in it have been seen.
    shows_lines: bool,
}

pub(super) async fn handle_submit_agent_receipt(
    invocation: ToolInvocation,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    let ToolInvocation {
        session,
        step_context,
        tracker,
        call_id,
        payload,
        cancellation_token,
        source,
        ..
    } = invocation;
    let parsed = crate::tools::handlers::ParsedFunctionArguments::from_payload(&payload)
        .ok_or_else(super::super::schema::unsupported_payload)?;
    let input = parsed.checked_value().map_err(|error| FunctionCallError::structured(error.clone()))?;
    let args = crate::tools::handlers::deserialize_argument_value(input)?;
    let submitter = Submitter {
        session: &session, step: &step_context, tracker: &tracker, call_id: &call_id,
        cancellation: &cancellation_token,
        shows_lines: matches!(source, crate::tools::context::ToolCallSource::Direct),
    };
    let receipt = submitter.seal(args, SourceCheck::Required).await?;
    let changed_lines = tracker.lock().await.changed_lines();
    Ok(boxed_tool_output(SubmitAgentReceiptResult { receipt, changed_lines }))
}

impl Submitter<'_> {
async fn seal(&self, args: SubmitAgentReceiptArgs, check: SourceCheck<'_>) -> Result<AgentReceipt, FunctionCallError> {
    let &Self { session, step: step_context, tracker, call_id, cancellation: cancellation_token, shows_lines } = self;
    let turn = Arc::clone(&step_context.turn);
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
    kept::withdraw(&turn);
    let mut draft = args.clone().into_receipt_draft(&task)?;
    draft.risks.extend(super::refused_patches::kept(session).await);
    if let SourceCheck::Unconfirmed(gaps) = check {
        draft.status = AgentStatusClaim::NeedsMain;
        draft.risks.push(format!("{UNCONFIRMED_SOURCES}{gaps}"));
        draft.next_action.get_or_insert_with(|| CHECK_SOURCES.into());
    }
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
            cancellation_token.run_until_cancelled(require_resolved_receipt_plan(session, &plan))
                .await.ok_or_else(admission_cancelled)??;
        }
        Some(publication)
    } else {
        None
    };
    // Same order as patch publication: workspace lease, then SQLite writer.
    let handoff_lease = if task.assignment.write_scope.is_empty() {
        None
    } else {
        let handoff = handoff::Handoff {
            session, step: step_context, tracker, store: &store, task: &task,
            draft: &draft, call_id, cancellation: cancellation_token,
        };
        let (lease, check) = handoff.admit().await?;
        draft.risks.extend(check.risks());
        draft.host_layouts = check.layouts;
        Some(lease)
    };
    if draft.needs_report_reads(&task.assignment, task.current_attempt.amendment.as_ref()) {
        let owner = coordinator.get_agent_task_authorization(binding.assignment_id).await
            .map_err(|error| task_store_error(SUBMIT_AGENT_RECEIPT_TOOL, error))?;
        let seen = kept::shown(&turn, binding.attempt_id);
        let reads = cancellation_token.run_until_cancelled(sources::reconcile(
            session, step_context, &task, &owner.repo_root, &draft, &seen, shows_lines,
        )).await.ok_or_else(admission_cancelled)?;
        draft.report_reads = Some(reads.map_err(|refusal| {
            kept::keep(&turn, binding.attempt_id, args, &refusal);
            receipt_validation_refusal(refusal.kind, refusal.message, refusal.next_action)
        })?);
    }
    if let Some(lease) = &handoff_lease {
        lease.set_phase(crate::scoped_workspace_gate::OperationPhase::HandoffSeal);
    }
    let receipt = store
        .submit_agent_receipt(binding.attempt_id, draft)
        .await
        .map_err(|error| receipt_store_error(error, binding.assignment_id, binding.attempt_id))?;
    kept::clear(&turn);
    turn.extension_data
        .insert(crate::agent::task_coordinator::AuthoredReceiptSealed {
            handoff: receipt_handoff(&receipt),
        });
    coordinator.mark_task_inactive(receipt.assignment_id, receipt.attempt_id);
    drop(plan_publication);
    coordinator
        .maybe_emit_terminal_metrics(binding.assignment_id, &turn.session_telemetry)
        .await;
    Ok(receipt)
}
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

const NOT_REPORTED: &str = "The report has no row for this criterion.";
const CLAIM_LOWERED: &str = "Submitted as completed, sealed as needs_main because of:";

#[derive(Clone, Debug, Deserialize)]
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
    fn into_receipt_draft(mut self, task: &AgentTask) -> Result<ReceiptDraft, FunctionCallError> {
        self.settle_claim(task);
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
            host_layouts: Default::default(),
        })
    }
}

impl SubmitAgentReceiptArgs {
    /// Adds a row for each criterion that the report leaves out, and lowers a claimed completion
    /// that its own rows or blockers contradict. A claim is never raised.
    fn settle_claim(&mut self, task: &AgentTask) {
        let assignment = &task.assignment;
        for criterion in assignment.effective_criteria(task.current_attempt.amendment.as_ref()).iter() {
            if self.criterion_results.iter().all(|row| row.criterion_id != criterion.id) {
                self.criterion_results.push(ReceiptCriterionArgs {
                    criterion_id: criterion.id.clone(),
                    status: CriterionStatus::NotRun,
                    evidence: Some(NOT_REPORTED.into()),
                    evidence_ref: None,
                });
            }
        }
        if self.status != AgentStatusClaim::Completed {
            return;
        }
        let mut reasons = self.criterion_results.iter()
            .filter(|row| !assignment.completes_with(row.status))
            .map(|row| format!("{} {}", row.criterion_id, row.status.as_str()))
            .collect::<Vec<_>>();
        if !self.blockers.is_empty() {
            reasons.push("blockers".into());
        }
        if !reasons.is_empty() {
            self.status = AgentStatusClaim::NeedsMain;
            self.risks.push(format!("{CLAIM_LOWERED} {}.", reasons.join(", ")));
        }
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

#[derive(Clone, Debug, Deserialize)]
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

#[derive(Clone, Debug, Deserialize)]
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
                // An inspection id is `<sequence>/inspection:<attempt>:<call>`.
                let mut calls = recorded().filter(|call| call.call_id.strip_suffix(self.call_id.as_str())
                    .is_some_and(|prefix| prefix.ends_with([':', '/'])));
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

#[derive(Clone, Debug, Deserialize)]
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
    changed_lines: Vec<ChangedLines>,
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
    /// What this turn changed, for a last look before the answer.
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    changed_lines: &'a [ChangedLines],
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
            changed_lines: &self.changed_lines,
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
