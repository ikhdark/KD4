//! Owns what the durable store says about the assignments a wait is responsible for.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use crate::agent::control::is_strict_descendant;
use crate::session::turn_execution::AuthoritativeWaitDisposition;
use crate::session::turn_execution::WaitOwnerAdapter;
use codex_agent_task_store::AgentTask;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AttemptState;
use serde_json::json;
use sha2::Digest;
use sha2::Sha256;

use super::AgentPath;
use super::FunctionCallError;
use super::JsonValue;
use super::assignment_local_failure;
use super::result::WaitAgentResult;
use super::task_store_error_detail;

#[derive(Default)]
struct HydratedAssignments {
    revisions: BTreeMap<AssignmentId, String>,
    tasks: BTreeMap<AssignmentId, AgentTask>,
    failures: BTreeMap<AssignmentId, String>,
}

const NOTHING_OPEN: &str =
    "No worker is open or queued, so there is nothing to wait for and another wait returns at once.";
const BLOCKED_WORKERS: &str =
    " Those in `blocked` ended without finishing. Resolve or report what each one names.";

/// The result of a wait for all open workers when there is none: what the ended ones still need.
pub(super) async fn nothing_open(
    session: &crate::session::session::Session,
    caller: &AgentPath,
) -> Result<WaitAgentResult, FunctionCallError> {
    let coordinator = session.services.agent_control.task_coordinator();
    let root = coordinator.root_session_id();
    let owners = hydrate_wait_owner_assignments(
        coordinator, coordinator.store().as_ref(), root.as_deref(), caller.as_str(),
    ).await.map_err(FunctionCallError::RespondToModel)?;
    let blocked = owners.tasks.iter()
        .filter(|(_, task)| task.current_attempt.state == AttemptState::NeedsMain)
        .map(|(assignment_id, task)| {
            let receipt = task.receipt.as_ref();
            json!({
                "task_name": coordinator.binding_for_assignment(*assignment_id).map(|binding| binding.agent_path),
                "state": task.current_attempt.state,
                "blockers": receipt.map(|receipt| &receipt.blockers),
                "next_action": receipt.and_then(|receipt| receipt.next_action.as_ref()),
                "result_recovery": super::super::task::task_recovery(*assignment_id, Some(task.current_attempt.attempt_id)),
            })
        })
        .collect::<Vec<_>>();
    let mut result = WaitAgentResult { message: NOTHING_OPEN.into(), ..Default::default() };
    if !blocked.is_empty() {
        result.message.push_str(BLOCKED_WORKERS);
    }
    result.blocked = blocked;
    if coordinator.unavailable_descendants().is_empty()
        && let Some(states) = authoritative_wait_states(&owners)
    {
        result.authoritative_wait_signal =
            authoritative_wait_signal(root.as_deref(), caller.as_str(), &states, Some(&result.message));
    }
    Ok(result)
}

fn sha256_text(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}
async fn hydrate_assignments(
    coordinator: &crate::agent::task_coordinator::AgentTaskCoordinator,
    assignment_ids: &BTreeSet<AssignmentId>,
) -> Result<HydratedAssignments, String> {
    let mut hydrated = HydratedAssignments::default();
    for assignment_id in assignment_ids {
        let task = match coordinator
            .get_agent_task(*assignment_id, Some(0))
            .await
        {
            Ok(task) => task,
            Err(error) if assignment_local_failure(&error) => {
                // Stable sentinel is not task evidence. Keep this obligation
                // visible on every owner read, including after cursor advance.
                let revision = sha256_text(&format!("unavailable:{assignment_id}"));
                hydrated.revisions.insert(*assignment_id, revision);
                hydrated.failures.insert(*assignment_id, task_store_error_detail("wait_agent", error));
                continue;
            }
            Err(error) => return Err(task_store_error_detail("wait_agent", error)),
        };
        let revision = agent_task_revision(&task)
            .map_err(|error| format!("assignment {assignment_id} revision: {error}"))?;
        hydrated.revisions.insert(*assignment_id, revision);
        hydrated.tasks.insert(*assignment_id, task);
    }
    Ok(hydrated)
}

fn agent_task_revision(task: &AgentTask) -> Result<String, serde_json::Error> {
    serde_json::to_vec(task).map(|bytes| hex::encode(Sha256::digest(bytes)))
}

async fn hydrate_wait_owner_assignments(
    coordinator: &crate::agent::task_coordinator::AgentTaskCoordinator,
    store: Option<&std::sync::Arc<codex_agent_task_store::LocalAgentTaskStore>>,
    root_session_id: Option<&str>,
    consuming_agent_path: &str,
) -> Result<HydratedAssignments, String> {
    let (Some(store), Some(root_session_id)) = (store, root_session_id) else {
        return Ok(HydratedAssignments::default());
    };
    let assignment_ids = store
        .list_agent_task_bindings(root_session_id.to_string())
        .await
        .map_err(|error| {
            format!(
                "agent_team/wait could not list its durable task owners: {}",
                task_store_error_detail("wait_agent", error)
            )
        })?
        .into_iter()
        .filter(|binding| is_strict_descendant(&binding.agent_path, consuming_agent_path))
        .map(|binding| binding.assignment_id)
        .collect::<BTreeSet<_>>();
    hydrate_assignments(coordinator, &assignment_ids).await
}

fn settled_disposition(
    states: impl Iterator<Item = AttemptState>,
) -> Option<AuthoritativeWaitDisposition> {
    let mut disposition = None;
    for state in states {
        match state {
            AttemptState::Active => return None,
            AttemptState::NeedsMain => disposition = Some(AuthoritativeWaitDisposition::Blocked),
            AttemptState::Completed | AttemptState::Violated | AttemptState::Abandoned => {
                disposition.get_or_insert(AuthoritativeWaitDisposition::Terminal);
            }
        }
    }
    disposition
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct AuthoritativeWaitState {
    assignment_id: String,
    attempt_id: String,
    state: AttemptState,
    next_required_action: Option<String>,
    receipt_available: bool,
    task_revision: String,
}

fn authoritative_wait_states(
    assignments: &HydratedAssignments,
) -> Option<Vec<AuthoritativeWaitState>> {
    if !assignments.failures.is_empty() {
        // Suppress automatic terminal delivery, not healthy sibling progress.
        return Some(Vec::new());
    }
    let mut states = assignments
        .tasks
        .iter()
        .map(|(assignment_id, task)| {
            Some(authoritative_wait_state(
                task,
                assignments.revisions.get(assignment_id)?.clone(),
            ))
        })
        .collect::<Option<Vec<_>>>()?;
    // The wait signal and its later owner-revision check must bind the
    // complete assignment set in the same order.
    states.sort_by(|left, right| {
        left.assignment_id
            .cmp(&right.assignment_id)
            .then_with(|| left.attempt_id.cmp(&right.attempt_id))
    });
    Some(states)
}

fn authoritative_wait_state(task: &AgentTask, task_revision: String) -> AuthoritativeWaitState {
    AuthoritativeWaitState {
        assignment_id: task.assignment.assignment_id.to_string(),
        attempt_id: task.current_attempt.attempt_id.to_string(),
        state: task.current_attempt.state,
        next_required_action: task.workspace_status.next_required_action.clone(),
        receipt_available: task.receipt.is_some(),
        task_revision,
    }
}

fn authoritative_wait_signal(
    root_session_id: Option<&str>,
    consuming_agent_path: &str,
    states: &[AuthoritativeWaitState],
    surfaceable_message: Option<&str>,
) -> Option<JsonValue> {
    let disposition = settled_disposition(states.iter().map(|state| state.state))?;
    let snapshot = authoritative_wait_snapshot(root_session_id, consuming_agent_path, states)?;
    let receipt_identity = sha256_text(
        &serde_json::to_string(
            &states
                .iter()
                .map(|state| {
                    json!({
                        "assignment_id": state.assignment_id,
                        "attempt_id": state.attempt_id,
                        "receipt_available": state.receipt_available,
                    })
                })
                .collect::<Vec<_>>(),
        )
        .ok()?,
    );
    let mut proof = json!({
        "adapter": WaitOwnerAdapter::MultiAgentV2.as_str(),
        "disposition": disposition.as_str(),
        "owner": snapshot.owner,
        "state_revision": snapshot.state_revision,
        "receipt_identity": receipt_identity,
        "assignment_ids": states.iter().map(|state| &state.assignment_id).collect::<Vec<_>>(),
    });
    if disposition == AuthoritativeWaitDisposition::Terminal
        && let Some(message) = surfaceable_message.filter(|message| !message.trim().is_empty())
    {
        proof["surfaceable_message"] = JsonValue::String(message.to_string());
    }
    Some(json!({ "authoritative_wait_owner_v1": proof }))
}

fn authoritative_wait_snapshot(
    root_session_id: Option<&str>,
    consuming_agent_path: &str,
    states: &[AuthoritativeWaitState],
) -> Option<AuthoritativeWaitSnapshot> {
    if states.is_empty() {
        return None;
    }
    let owner_revision_state = states
        .iter()
        .map(|state| {
            json!({
                "assignment_id": state.assignment_id,
                "task_revision": state.task_revision,
            })
        })
        .collect::<Vec<_>>();
    Some(AuthoritativeWaitSnapshot {
        owner: sha256_text(&format!(
            "multi-agent-v2-wait\0{}\0{}",
            root_session_id.unwrap_or_default(),
            consuming_agent_path,
        )),
        state_revision: sha256_text(&serde_json::to_string(&owner_revision_state).ok()?),
    })
}

pub(crate) async fn inspect_authoritative_wait_snapshot(
    session: &crate::session::session::Session,
    turn: &crate::session::turn_context::TurnContext,
    assignment_ids: &[String],
) -> Option<AuthoritativeWaitSnapshot> {
    if assignment_ids.is_empty() {
        return None;
    }
    let coordinator = session.services.agent_control.task_coordinator();
    let root_session_id = coordinator.root_session_id()?;
    let consuming_agent_path = turn
        .session_source
        .get_agent_path()
        .unwrap_or_else(AgentPath::root)
        .to_string();
    let guarded_assignment_ids = assignment_ids
        .iter()
        .map(|assignment_id| AssignmentId::parse(assignment_id).ok())
        .collect::<Option<BTreeSet<_>>>()?;
    let store = coordinator.store()?;
    let assignments = hydrate_wait_owner_assignments(
        coordinator,
        Some(&store),
        Some(&root_session_id),
        &consuming_agent_path,
    )
    .await
    .ok()?;
    // The saved revision describes the complete owner set, not just the last
    // delivered deltas. Never discard new recovery children before comparing it.
    if !guarded_assignment_ids
        .iter()
        .all(|id| assignments.tasks.contains_key(id))
    {
        return None;
    }
    let states = authoritative_wait_states(&assignments)?;
    authoritative_wait_snapshot(Some(&root_session_id), &consuming_agent_path, &states)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AuthoritativeWaitSnapshot {
    pub(crate) owner: String,
    pub(crate) state_revision: String,
}
