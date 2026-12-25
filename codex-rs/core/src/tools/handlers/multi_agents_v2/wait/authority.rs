use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::time::Duration;

use crate::agent::control::agent_parent;
use crate::agent::control::is_strict_descendant;
use crate::session::turn_execution::AuthoritativeWaitDisposition;
use crate::session::turn_execution::WaitOwnerAdapter;
use codex_agent_task_store::AgentTask;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AttemptState;
use codex_agent_task_store::WakeRead;
use serde_json::json;
use sha2::Digest;
use sha2::Sha256;

use super::AgentPath;
use super::JsonValue;
use super::assignment_local_failure;
use super::sha256_text;
use super::task_store_error_detail;

#[derive(Clone, Default)]
pub(super) struct HydratedAssignments {
    pub(super) revisions: BTreeMap<AssignmentId, String>,
    pub(super) tasks: BTreeMap<AssignmentId, AgentTask>,
    pub(super) failures: BTreeMap<AssignmentId, String>,
}

pub(super) async fn hydrate_assignments(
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

pub(super) async fn hydrate_wait_owner_assignments(
    coordinator: &crate::agent::task_coordinator::AgentTaskCoordinator,
    store: Option<&std::sync::Arc<codex_agent_task_store::LocalAgentTaskStore>>,
    root_session_id: Option<&str>,
    consuming_agent_path: &str,
) -> Result<HydratedAssignments, String> {
    let (Some(store), Some(root_session_id)) = (store, root_session_id) else {
        return Ok(HydratedAssignments::default());
    };
    let assignment_ids = store
        .list_agent_task_bindings(root_session_id.to_string(), None)
        .await
        .map_err(|error| {
            format!(
                "wait_agent could not list its durable task owners: {}",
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
    states: impl Iterator<Item = (AttemptState, bool)>,
) -> Option<AuthoritativeWaitDisposition> {
    let mut disposition = None;
    for (state, has_pending_gates) in states {
        match state {
            AttemptState::Active => return None,
            AttemptState::Completed if has_pending_gates => return None,
            AttemptState::NeedsMain => disposition = Some(AuthoritativeWaitDisposition::Blocked),
            AttemptState::Completed | AttemptState::Violated | AttemptState::Abandoned => {
                disposition.get_or_insert(AuthoritativeWaitDisposition::Terminal);
            }
        }
    }
    disposition
}

pub(super) fn wait_owner_is_settled(assignments: &HydratedAssignments) -> bool {
    assignments.failures.is_empty()
        && settled_disposition(assignments.tasks.values().map(|task| {
            (task.current_attempt.state, has_pending_required_gates(task))
        })).is_some()
}

fn has_pending_required_gates(task: &AgentTask) -> bool {
    task.workspace_status
        .pending_gates
        .iter()
        .any(|gate| !gate.is_waivable())
}

/// Admission is lifecycle bookkeeping rather than progress
/// (`ObservationKind::is_meaningful_progress`).
/// A page that lost events to retention still carries a deliverable signal.
pub(super) fn is_admission_only(wake_read: &WakeRead) -> bool {
    wake_read.lost_to_retention_count == 0
        && !wake_read.updated_agents.is_empty()
        && wake_read
            .updated_agents
            .iter()
            .all(|event| event.reason == codex_agent_task_store::ObservationKind::Accepted)
}

/// Bounded window for result mail whose completion events already committed.
pub(super) const COMPLETION_MAIL_GRACE: Duration = Duration::from_millis(1_000);

pub(super) enum CompletionMail {
    /// Every completion's result mail already reached this consumer.
    Delivered,
    /// At least one is in flight; the rest were delivered here.
    InFlight,
}

/// Only admission and completion bookkeeping can be folded or given a
/// mail grace period. Keep separate observations across the caller's input
/// and deadline checkpoints: delivery can change between the two passes.
pub(super) async fn is_completion_only(
    store: &codex_agent_task_store::LocalAgentTaskStore,
    wake_read: &WakeRead,
    hydrated: &HydratedAssignments,
    consuming_agent_path: &str,
    expected: CompletionMail,
) -> bool {
    use codex_agent_task_store::ObservationKind;
    if wake_read.lost_to_retention_count != 0 || wake_read.updated_agents.is_empty() {
        return false;
    }
    let is_child = |path: &str| agent_parent(path) == Some(consuming_agent_path);
    let mut checked = HashSet::new();
    let mut any_in_flight = false;
    for event in &wake_read.updated_agents {
        match event.reason {
            ObservationKind::Accepted => continue,
            ObservationKind::HostCompletion
            | ObservationKind::Completed
            | ObservationKind::ReceiptSealed => {}
            _ => return false,
        }
        let Some(task) = hydrated.tasks.get(&event.assignment_id) else {
            return false;
        };
        if task.current_attempt.attempt_id == event.attempt_id
            && (!task.current_attempt.state.is_terminal()
                || has_pending_required_gates(task)
                || task.workspace_status.next_required_action.is_some())
        {
            return false;
        }
        if !checked.insert(event.attempt_id) {
            continue;
        }
        if matches!(expected, CompletionMail::InFlight) {
            match store.undelivered_terminal_outcome_agent_path(event.attempt_id).await {
                Ok(Some(agent_path)) if is_child(&agent_path) => {
                    any_in_flight = true;
                    continue;
                }
                Ok(None) => {}
                _ => return false,
            }
        }
        if !matches!(
            store.delivered_terminal_outcome_agent_path(event.attempt_id).await,
            Ok(Some(agent_path)) if is_child(&agent_path)
        ) {
            return false;
        }
    }
    match expected {
        CompletionMail::Delivered => !checked.is_empty(),
        CompletionMail::InFlight => any_in_flight,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct AuthoritativeWaitState {
    assignment_id: String,
    attempt_id: String,
    state: AttemptState,
    next_required_action: Option<String>,
    receipt_available: bool,
    has_pending_gates: bool,
    task_revision: String,
}

pub(super) fn authoritative_wait_states(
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
        has_pending_gates: has_pending_required_gates(task),
        task_revision,
    }
}

pub(super) fn authoritative_wait_signal(
    root_session_id: Option<&str>,
    consuming_agent_path: &str,
    states: &[AuthoritativeWaitState],
    surfaceable_message: Option<&str>,
) -> Option<JsonValue> {
    let disposition = settled_disposition(
        states.iter().map(|state| (state.state, state.has_pending_gates)),
    )?;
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
