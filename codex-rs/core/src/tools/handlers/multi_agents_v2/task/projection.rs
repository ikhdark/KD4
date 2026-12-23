use std::collections::BTreeSet;

use codex_agent_task_store::AgentReceipt;
use codex_agent_task_store::CriterionEvidenceKind;
use codex_agent_task_store::CriterionStatus;
use codex_agent_task_store::GateStatus;
use serde_json::json;

use super::GetAgentTaskResult;
use super::JsonValue;

const MAX_PROJECTED_CHANGED_PATHS: usize = 8;
const MAX_PROJECTED_PROOF_REFERENCES: usize = 8;
const MAX_PROJECTED_RECENT_OBSERVATIONS: usize = 4;
const MAX_PROJECTED_OBLIGATIONS_PER_KIND: usize = 4;
const MAX_PROJECTED_EXACT_STRING_BYTES: usize = 192;
const MAX_PROJECTED_PROSE_BYTES: usize = 512;
const MAX_PROJECTED_DETAIL_BYTES: usize = 384;
const MAX_PREDETERMINED_JSON_POINTERS: usize = 64;

const HANDOFF: &str = "/cold_review_context/target_receipt_handoff";
const AMENDMENT: &str = "/task/current_attempt/amendment";
const DEPENDENCY_BLOCKERS: &str = "/task/dependency_blockers";
const CRITERION_ASSESSMENTS: &str = "/task/criterion_assessments";

// Keep inline proof selection and the recovery pointers for omitted
// references on the same limits. Task reads give blockers higher priority.
struct ReceiptView {
    pointer_prefix: &'static str,
    id_prefix: &'static str,
    proof_limit: usize,
}

const SUBMITTED: ReceiptView = ReceiptView {
    pointer_prefix: "/receipt",
    id_prefix: "receipt",
    proof_limit: MAX_PROJECTED_PROOF_REFERENCES,
};
const EMBEDDED: ReceiptView = ReceiptView {
    pointer_prefix: "/task/receipt",
    id_prefix: "task-receipt",
    proof_limit: 0,
};

pub(super) fn bounded_receipt_projection(receipt: &AgentReceipt) -> JsonValue {
    bounded_receipt_projection_with_proof_limit(receipt, SUBMITTED.proof_limit)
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
    let mut passed = 0_usize;
    let mut failed = 0_usize;
    let mut executions = 0_usize;
    let mut not_run = 0_usize;
    let mut inspections = 0_usize;
    let mut passed_without_execution = 0_usize;
    let mut passed_without_evidence = 0_usize;
    let mut execution_refs = Vec::new();
    let mut inspection_refs = Vec::new();
    for result in &receipt.criterion_results {
        match result.status {
            CriterionStatus::Passed => passed += 1,
            CriterionStatus::Failed => failed += 1,
            CriterionStatus::NotRun => not_run += 1,
        }
        let reported_pass = result.status == CriterionStatus::Passed;
        let Some(reference) = &result.evidence_ref else {
            passed_without_evidence += usize::from(reported_pass);
            passed_without_execution += usize::from(reported_pass);
            continue;
        };
        let (references, key) = match reference.kind {
            CriterionEvidenceKind::ValidationExecution => {
                executions += 1;
                (&mut execution_refs, "execution")
            }
            CriterionEvidenceKind::SourceInspection => {
                inspections += 1;
                passed_without_execution += usize::from(reported_pass);
                (&mut inspection_refs, "source_inspection")
            }
        };
        if references.len() < proof_limit
            && result.criterion_id.len() <= MAX_PROJECTED_EXACT_STRING_BYTES
            && reference.call_id.len() <= MAX_PROJECTED_EXACT_STRING_BYTES
            && reference.workspace_id.len() <= MAX_PROJECTED_EXACT_STRING_BYTES
        {
            references.push(json!({"criterion_id": result.criterion_id, (key): reference}));
        }
    }
    let mut projection = json!({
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
            "with_evidence_reference": executions + inspections,
            "with_execution_reference": executions,
            "with_source_inspection_reference": inspections,
            "reported_passed_without_execution_reference": passed_without_execution,
            "reported_passed_without_evidence_reference": passed_without_evidence,
            "failed": failed,
            "not_run": not_run,
        },
        "criterion_execution_references": execution_refs,
        "criterion_source_inspection_references": inspection_refs,
        "evidence_scope": "Recorded source acquisitions and validation executions, distinguished by producer kind. Source acquisition is not execution or semantic review; test coverage and current freshness are not established by this receipt alone.",
        "omitted_item_counts": {
            "changed_paths": omitted_changed_paths,
            "proof_references": omitted_proof_references,
            "blockers": receipt.blockers.len(),
            "risks": receipt.risks.len(),
            "criterion_evidence": receipt.criterion_results.len(),
        },
    });
    if let Some(checkpoint) = &receipt.review_checkpoint {
        projection["review_checkpoint"] = json!(checkpoint);
    }
    projection
}

fn retain_exact_string(value: &str, retained: usize, limit: usize) -> bool {
    retained < limit && value.len() <= MAX_PROJECTED_EXACT_STRING_BYTES
}

fn bounded_exact_strings<'a>(
    values: impl IntoIterator<Item = &'a str>,
    limit: usize,
) -> (Vec<String>, usize) {
    let mut retained = Vec::new();
    let mut omitted = 0;
    for value in values {
        if retain_exact_string(value, retained.len(), limit) {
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

fn recent_observations(len: usize) -> std::ops::Range<usize> {
    len.saturating_sub(MAX_PROJECTED_RECENT_OBSERVATIONS)..len
}

fn unresolved_gate(status: GateStatus) -> bool {
    !matches!(status, GateStatus::Passed | GateStatus::Waived)
}

pub(super) fn task_projection(result: &GetAgentTaskResult) -> JsonValue {
    let task = &result.task;
    let recent_observations = task.observations[recent_observations(task.observations.len())]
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
    let handoffs = result.receipt_handoffs.iter()
        .map(|handoff| {
            let pointer = HANDOFF;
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
            "policy": "Review target summaries, not verified proof. A null receipt means unavailable. Recover only the contract, receipt fields or captured evidence needed for the decision with read_tool_output JSON pointers. Same-team task reads remain available; workspace freshness is unverified.",
            "summaries": handoffs,
            "omitted_summaries": result.receipt_handoffs.len().saturating_sub(handoffs.len()),
            "context_recovery_json_pointers": result.cold_review_context.as_ref().map(|_| [
                "/cold_review_context/effective_contract",
                "/cold_review_context/applicable_instructions",
                "/cold_review_context/attempt_specific_diff",
                "/cold_review_context/relevant_contracts",
                "/cold_review_context/nearest_tests",
            ]),
            "recovery_json_pointer": result.cold_review_context.as_ref()
                .map(|_| HANDOFF),
        },
        "assignment_id": task.assignment.assignment_id,
        "attempt_id": task.current_attempt.attempt_id,
        "contract_recovery_json_pointers": ["/task/assignment", AMENDMENT],
        "bootstrap_recovery": result.bootstrap_recovery,
        "assignment_kind": task.assignment.assignment_kind,
        "attempt_state": task.current_attempt.state,
        "dependency_provenance": {
            "policy": "pin_at_admission; current durable authority checked separately; not a filesystem-freshness claim",
            "captured": task.dependency_admissions.len(),
            "recovery_json_pointer": "/task/dependency_admissions",
            "current_blockers": task.dependency_blockers.len(),
            "blockers_recovery_json_pointer": DEPENDENCY_BLOCKERS,
        },
        "gates": task.gates.iter().map(|gate| json!({
            "kind": gate.kind,
            "status": gate.status,
        })).collect::<Vec<_>>(),
        "unresolved_gates": task.gates.iter().filter(|gate| unresolved_gate(gate.status)).map(|gate| json!({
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
            "recovery_json_pointer": CRITERION_ASSESSMENTS,
        },
        "recent_observations": recent_observations,
        "receipt": task.receipt.as_ref().map(|receipt| bounded_receipt_projection_with_proof_limit(receipt, EMBEDDED.proof_limit)),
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

fn append_blocker_pointers(
    selectors: &mut Vec<codex_tools::ToolOutputProjectionJsonPointer>,
    receipt: &AgentReceipt,
    view: &ReceiptView,
) {
    for index in 0..receipt.blockers.len() {
        if selectors.len() == MAX_PREDETERMINED_JSON_POINTERS {
            return;
        }
        push_predetermined_json_pointer(
            selectors,
            format!("{}:blocker:{index}", view.id_prefix),
            format!("{}/blockers/{index}", view.pointer_prefix),
        );
    }
}

fn append_receipt_details(
    selectors: &mut Vec<codex_tools::ToolOutputProjectionJsonPointer>,
    receipt: &AgentReceipt,
    view: &ReceiptView,
) {
    let ReceiptView { pointer_prefix, id_prefix, proof_limit } = *view;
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
        if retain_exact_string(call_id, retained_proofs, proof_limit) {
            retained_proofs = retained_proofs.saturating_add(1);
        } else {
            push_predetermined_json_pointer(
                selectors,
                format!("{id_prefix}:proof:{call_id}"),
                format!("{pointer_prefix}/validation_call_ids/{index}"),
            );
        }
    }
}

pub(super) fn receipt_projection_json_pointers(
    receipt: &AgentReceipt,
) -> Vec<codex_tools::ToolOutputProjectionJsonPointer> {
    let mut selectors = Vec::new();
    append_blocker_pointers(&mut selectors, receipt, &SUBMITTED);
    append_receipt_details(&mut selectors, receipt, &SUBMITTED);
    selectors
}

pub(super) fn task_projection_json_pointers(
    result: &GetAgentTaskResult,
) -> Vec<codex_tools::ToolOutputProjectionJsonPointer> {
    let task = &result.task;
    let mut selectors = Vec::new();
    if !task.dependency_blockers.is_empty() {
        push_predetermined_json_pointer(&mut selectors, "task:dependency-blockers", DEPENDENCY_BLOCKERS);
    }
    if !task.criterion_assessments.is_empty() {
        push_predetermined_json_pointer(&mut selectors, "task:criterion-assessments", CRITERION_ASSESSMENTS);
    }
    if result.cold_review_context.is_some() {
        push_predetermined_json_pointer(
            &mut selectors,
            "task:target-receipt-handoff",
            HANDOFF,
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
        append_blocker_pointers(&mut selectors, receipt, &EMBEDDED);
    }
    for (index, gate) in task.gates.iter().enumerate() {
        if !unresolved_gate(gate.status) {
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
            push_predetermined_json_pointer(
                &mut selectors,
                format!("task:unresolved-criterion:{}", criterion.id),
                format!("{criteria_pointer}/{index}"),
            );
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
            AMENDMENT,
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
    if result.cold_review_context.is_some() {
        push_predetermined_json_pointer(
            &mut selectors,
            "task:cold-review-context",
            "/cold_review_context",
        );
    }
    for index in recent_observations(task.observations.len()) {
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
        append_receipt_details(&mut selectors, receipt, &EMBEDDED);
    }
    selectors
}
