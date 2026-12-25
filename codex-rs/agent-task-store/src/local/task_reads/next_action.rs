//! Owns the advice shown when a task cannot be consumed yet.

use super::super::*;

const MAX_NAMED_CRITERIA: usize = 3;

pub(super) fn recommend_next_action(
    receipt: &Option<AgentReceipt>,
    mut actions: Vec<String>,
    dependency_blockers: &[DependencyBlocker],
    applicable_receipt: Option<&AgentReceipt>,
    criterion_assessments: &[crate::CriterionAssessment],
) -> (Option<String>, Option<String>) {
    if receipt.as_ref().is_some_and(|receipt| receipt.status.is_success()) {
        if applicable_receipt.is_none() {
            actions.push("historical receipt did not retain the original assignment contract; reconcile its requirements with current evidence".into());
        } else {
            let unmet = criterion_assessments.iter().filter(|assessment| !assessment.satisfied);
            actions.extend(unmet.clone().take(MAX_NAMED_CRITERIA).map(|assessment| {
                format!("criterion {} unmet: {}", assessment.criterion_id, assessment.reason)
            }));
            if let Some(more) = unmet.count().checked_sub(MAX_NAMED_CRITERIA).filter(|more| *more > 0) {
                actions.push(format!("{more} more unmet in criterion_assessments"));
            }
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
