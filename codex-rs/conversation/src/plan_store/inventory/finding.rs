//! The recorded worker finding that earlier versions bound to an inventory item.

use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AttemptId;
use serde::Deserialize;
use serde::Serialize;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::plan_store) struct FindingSource {
    assignment_id: AssignmentId,
    attempt_id: AttemptId,
    criterion_id: String,
    quote: String,
}