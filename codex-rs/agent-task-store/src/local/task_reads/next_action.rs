//! Owns the advice shown when a task cannot be consumed yet.

use super::super::*;

pub(super) fn recommend_next_action(
    receipt: &Option<AgentReceipt>,
    mut actions: Vec<String>,
    dependency_blockers: &Vec<DependencyBlocker>,
    applicable_receipt: Option<&AgentReceipt>,
    criterion_assessments: &Vec<crate::CriterionAssessment>,
) -> (Option<String>, Option<String>) {
    if receipt.as_ref().is_some_and(|receipt| receipt.status.is_success()) {
        if applicable_receipt.is_none() {
            actions.push("historical receipt did not retain the original assignment contract; reconcile its requirements with current evidence".into());
        } else if let Some(index) = criterion_assessments.iter().position(|assessment| !assessment.satisfied) {
            actions.push(format!(
                "criterion evidence is not applicable; inspect /task/criterion_assessments/{index} and any other unsatisfied assessments before consuming this result",
            ));
        }
    }
    if !dependency_blockers.is_empty() {
        actions.push("prerequisite authority is unavailable or changed; recover dependency_blockers before consuming this result or create a replacement assignment against current prerequisites".into());
    }
    let next_required_action = (!actions.is_empty()).then(|| actions.join("; "));
    let stale_reason = (!dependency_blockers.is_empty())
        .then(|| "dependency authority no longer matches admission".to_string());
    (next_required_action, stale_reason)
}
