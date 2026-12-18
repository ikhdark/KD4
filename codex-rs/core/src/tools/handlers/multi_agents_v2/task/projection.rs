use std::collections::BTreeSet;

use codex_agent_task_store::AgentReceipt;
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

pub(super) fn bounded_receipt_projection(receipt: &AgentReceipt) -> JsonValue {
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


pub(super) fn task_projection(result: &GetAgentTaskResult) -> JsonValue {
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
    let handoffs = result.receipt_handoffs.iter()
        .map(|handoff| {
            let pointer = "/cold_review_context/target_receipt_handoff";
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
                .map(|_| "/cold_review_context/target_receipt_handoff"),
        },
        "assignment_id": task.assignment.assignment_id,
        "attempt_id": task.current_attempt.attempt_id,
        "contract_recovery_json_pointers": ["/task/assignment", "/task/current_attempt/amendment"],
        "bootstrap_recovery": result.bootstrap_recovery,
        "assignment_kind": task.assignment.assignment_kind,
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
}

pub(super) fn receipt_projection_json_pointers(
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

pub(super) fn task_projection_json_pointers(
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
