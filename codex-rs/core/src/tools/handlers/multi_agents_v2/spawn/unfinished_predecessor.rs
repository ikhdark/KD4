//! Finds the ended worker whose unfinished work a new spawn asks for again.

use std::collections::BTreeSet;

use codex_agent_task_store::AttemptState;
use codex_agent_task_store::RepoScope;

use crate::session::session::Session;

use super::super::criteria::CriterionArgs;
use super::arguments::AssignmentRequest;
use super::unstarted::UnstartedSpawns;
use super::write_order::Footprint;

fn paths(scopes: &[RepoScope]) -> BTreeSet<String> {
    scopes.iter().map(|scope| scope.path.to_lowercase()).collect()
}

/// The same files and the same criteria, word for word: callers reuse short IDs for other work. Its
/// record then goes to the new worker, as if the caller had named it in `takes_over`.
pub(super) async fn find(session: &Session, request: &AssignmentRequest, own: &Footprint) -> Option<String> {
    if request.takes_over.is_some() || request.reviews.is_some() {
        return None;
    }
    let criteria = request.acceptance_criteria.iter().flatten().map(|row: &CriterionArgs| (row.id(), row.text())).collect::<BTreeSet<_>>();
    let coordinator = session.services.agent_control.task_coordinator();
    let store = coordinator.store()?;
    let mut bindings = coordinator.bindings_for_recovery();
    bindings.sort_by_key(|binding| std::cmp::Reverse(binding.bound_at));
    for binding in bindings {
        let Ok(task) = coordinator.get_agent_task_authorization(binding.assignment_id).await else { continue };
        let assignment = &task.assignment;
        let state = task.current_attempt.state;
        if state.is_terminal() && state != AttemptState::Completed
            && assignment.workspace_id == own.workspace_id
            && !assignment.relation.is_some_and(|relation| relation.is_review())
            && paths(&assignment.write_scope) == paths(&own.scopes)
            && assignment.acceptance_criteria.iter().map(|row| (row.id.as_str(), row.text.as_str())).collect::<BTreeSet<_>>() == criteria
            && UnstartedSpawns::of(session).successor_of(binding.assignment_id).is_none()
            && matches!(store.successor_of(binding.assignment_id).await, Ok(None))
        {
            return Some(binding.assignment_id.to_string());
        }
    }
    None
}
