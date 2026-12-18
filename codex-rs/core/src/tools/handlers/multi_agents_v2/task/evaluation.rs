use std::collections::BTreeSet;
use std::path::Path;

use crate::agent::task_capabilities::ColdReviewContext;
use crate::agent::task_capabilities::ColdReviewContextInput;
use crate::agent::task_capabilities::build_cold_review_context;
use codex_agent_task_store::AssignmentKind;
use codex_agent_task_store::AgentTask;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::RelationKind;
use codex_agent_task_store::RiskDomain;
use codex_git_utils::get_git_repo_root;

use super::FunctionCallError;
use super::GET_AGENT_TASK_TOOL;
use super::TaskReceiptHandoff;
use super::task_store_error;

pub(super) async fn build_evaluation_context(
    session: &crate::session::session::Session,
    cwd: &Path,
    task: &AgentTask,
) -> Result<(Option<ColdReviewContext>, Vec<TaskReceiptHandoff>), FunctionCallError> {
    if task.assignment.assignment_kind != AssignmentKind::Review {
        return Ok((None, Vec::new()));
    }
    let relation = task.assignment.relation.as_ref().ok_or_else(|| {
        FunctionCallError::RespondToModel(format!(
            "{GET_AGENT_TASK_TOOL}: review assignment is missing its evaluation target"
        ))
    })?;
    if relation.kind != RelationKind::Review
        || relation.target_assignment_ids.len() != 1
        || relation.target_assignment_ids.iter().any(|target| {
            !task.assignment.dependencies.contains(target)
        })
    {
        return Err(FunctionCallError::RespondToModel(format!(
            "{GET_AGENT_TASK_TOOL}: review assignment has an invalid evaluation relation"
        )));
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
    let relevant_contracts = parse_risk_hint_contracts(&target.assignment.risk_hints);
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
        assignment_kind: target.assignment.assignment_kind,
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
