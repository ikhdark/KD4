//! What a new worker is given of the results that it depends on.

use codex_agent_task_store::AssignmentId;
use codex_utils_string::truncate_middle_chars;
use serde_json::Value;
use serde_json::json;

use crate::session::session::Session;

use super::handoff::TEXT_LIMITS;
use super::handoff::listed;

pub(super) const DEPENDENCY_RESULTS: &str = "dependency_results";

/// The member to add to the launch payload, the most complete version first. The pins stay in the
/// capsule either way, so a result that does not fit can still be read.
pub(super) async fn for_new_worker(session: &Session, dependencies: &[AssignmentId]) -> Vec<Value> {
    let coordinator = session.services.agent_control.task_coordinator();
    let mut tasks = Vec::with_capacity(dependencies.len());
    for dependency in dependencies {
        match coordinator.get_agent_task(*dependency, Some(0)).await {
            Ok(task) => tasks.push((coordinator.binding_for_assignment(*dependency), task)),
            Err(error) => tracing::warn!(%error, %dependency, "could not read a result that a new worker depends on"),
        }
    }
    if tasks.is_empty() {
        return Vec::new();
    }
    TEXT_LIMITS.into_iter().map(|limit| {
        let short = |text: &str| truncate_middle_chars(text.trim(), limit);
        tasks.iter().filter_map(|(binding, task)| {
            let receipt = task.receipt.as_ref()?;
            let changed = receipt.declared_changes.iter().map(|change| change.path.clone()).collect::<Vec<_>>();
            Some(json!({
                "agent": binding.as_ref().map(|binding| &binding.agent_path),
                "assignment_id": receipt.assignment_id,
                "attempt_id": receipt.attempt_id,
                "status": receipt.status,
                "summary": short(&receipt.summary),
                "criterion_results": receipt.criterion_results.iter().map(|row| json!({
                    "criterion_id": row.criterion_id,
                    "status": row.status,
                    "evidence": row.evidence.as_deref().map(short),
                })).collect::<Vec<_>>(),
                "changed_files": listed(&changed),
                "risks": receipt.risks.iter().map(|row| short(row)).collect::<Vec<_>>(),
                "next_action": receipt.next_action.as_deref().map(short),
            }))
        }).collect()
    }).collect()
}
