//! Owns the advice shown when a task cannot be consumed yet.

use super::super::*;

const MAX_NAMED_CRITERIA: usize = 3;
const HISTORICAL_CONTRACT_NOT_RETAINED: &str =
    "historical receipt did not retain the original assignment contract; reconcile its requirements with current evidence";
const PREREQUISITE_AUTHORITY_CHANGED: &str =
    "prerequisite authority is unavailable or changed; check /task/dependency_blockers in agent_task/get (use its recovery selector if projected) before consuming this result; if needed, admit an authorized replacement against current prerequisites";
const DEPENDENCY_AUTHORITY_STALE: &str = "dependency authority no longer matches admission";
const INSPECT_CRITERION_ASSESSMENTS: &str =
    "check /task/criterion_assessments in agent_task/get (use its recovery selector if projected)";

fn criterion_unmet(assessment: &crate::CriterionAssessment) -> String {
    format!("criterion {} unmet: {}", assessment.criterion_id, assessment.reason)
}

fn more_criteria_unmet(more: usize) -> String {
    format!("{more} more criteria unmet")
}

pub(super) fn recommend_next_action(
    receipt: &Option<AgentReceipt>,
    mut actions: Vec<String>,
    dependency_blockers: &[DependencyBlocker],
    applicable_receipt: Option<&AgentReceipt>,
    criterion_assessments: &[crate::CriterionAssessment],
) -> (Option<String>, Option<String>) {
    if receipt.as_ref().is_some_and(|receipt| receipt.status.is_success()) {
        if applicable_receipt.is_none() {
            actions.push(HISTORICAL_CONTRACT_NOT_RETAINED.into());
        } else {
            let unmet = criterion_assessments.iter().filter(|assessment| !assessment.satisfied);
            actions.extend(unmet.clone().take(MAX_NAMED_CRITERIA).map(criterion_unmet));
            let count = unmet.count();
            if count > MAX_NAMED_CRITERIA {
                actions.push(more_criteria_unmet(count - MAX_NAMED_CRITERIA));
            }
            if count > 0 {
                actions.push(INSPECT_CRITERION_ASSESSMENTS.into());
            }
        }
    }
    if !dependency_blockers.is_empty() {
        actions.push(PREREQUISITE_AUTHORITY_CHANGED.into());
    }
    let next_required_action = (!actions.is_empty()).then(|| actions.join("; "));
    let stale_reason = (!dependency_blockers.is_empty())
        .then(|| DEPENDENCY_AUTHORITY_STALE.to_string());
    (next_required_action, stale_reason)
}
