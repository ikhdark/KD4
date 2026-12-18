use std::collections::BTreeSet;
use std::sync::Arc;

use codex_agent_task_store::AgentReceipt;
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
use serde::Serialize;

use super::FunctionCallError;
use super::SUBMIT_AGENT_RECEIPT_TOOL;
use super::SubmitAgentReceiptResult;
use super::ToolInvocation;
use super::ToolOutput;
use super::boxed_tool_output;
use super::function_arguments;
use super::parse_arguments;
use super::task_store_error;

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
        "Continue any unmet work. For a fulfilled original requirement or pin, complete all mapped steps and pass that exact requirement ID in update_plan resolve with the current expected_revision. Combine resolve with final status changes, or send only resolve and expected_revision for unchanged stored rows, including unmapped fulfilled pins. For an inventory ID, use update_plan inventory.dispositions instead of resolve. Resubmit completed only after the unresolved requirements are cleared. If genuinely blocked, keep the outstanding requirements open and submit a truthful blocked receipt.".into(),
    ];
    if !plan.stale_validation_ids.is_empty() {
        failure.safe_next_actions.insert(
            0,
            "Recover any matching current native receipt for the stale inventory IDs first. Run the exact validation only if authorized and needed for missing proof; record current receipts in update_plan inventory.dispositions.".into(),
        );
    }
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

impl DeclaredChangeArgs {
    fn into_declared_change(self) -> DeclaredChange {
        DeclaredChange {
            path: self.path,
            summary: self.summary,
        }
    }
}
