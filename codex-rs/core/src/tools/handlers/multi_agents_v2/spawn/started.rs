//! Owns what the parent records about a worker that started.

use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AssignmentKind;
use codex_agent_task_store::AttemptId;
use codex_protocol::AgentPath;
use codex_protocol::items::SubAgentActivityItem;
use codex_protocol::protocol::SubAgentActivityKind;

use crate::agent::control::LiveAgent;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::handlers::multi_agents_v2::emit_sub_agent_activity;

pub(super) struct StartedWorker<'a> {
    pub(super) agent: LiveAgent,
    pub(super) agent_path: &'a AgentPath,
    pub(super) assignment_id: AssignmentId,
    pub(super) attempt_id: AttemptId,
    pub(super) assignment_kind: AssignmentKind,
    pub(super) dispatch_id: String,
    pub(super) coverage_id: &'a str,
}

/// Returns the worker's nickname, if it has one.
pub(super) async fn record_started_worker(
    session: &Session,
    turn: &TurnContext,
    call_id: &str,
    started: StartedWorker<'_>,
) -> Option<String> {
    let StartedWorker { agent, agent_path, assignment_id, attempt_id, assignment_kind, dispatch_id, coverage_id } = started;
    let new_thread_id = agent.thread_id;
    if turn.turn_timing_state.runtime_async_observations_enabled() {
        turn.turn_timing_state.observe_runtime_queued("agent_spawned", call_id, serde_json::json!({
            "parent_thread_id":session.thread_id, "parent_turn_id":turn.sub_id,
            "child_thread_id":new_thread_id, "assignment_id":assignment_id.to_string(),
            "agent_path":agent_path.to_string()}));
    }
    // Publish the parent coverage link before optional metadata can suspend.
    session.record_delegation_dispatch(turn, &dispatch_id, coverage_id, assignment_id);
    if assignment_kind == AssignmentKind::ScopedWrite {
        crate::session::candidate_review::track(turn, assignment_id, attempt_id);
    }
    let agent_snapshot = session
        .services
        .agent_control
        .get_agent_config_snapshot(new_thread_id)
        .await;
    let nickname = agent_snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.session_source.get_nickname())
        .or(agent.metadata.agent_nickname);
    emit_sub_agent_activity(
        session,
        turn,
        SubAgentActivityItem {
            id: dispatch_id,
            agent_thread_id: new_thread_id,
            agent_path: agent_path.clone(),
            kind: SubAgentActivityKind::Started,
        },
    )
    .await;
    turn.session_telemetry.counter(
        "codex.multi_agent.spawn",
        /*inc*/ 1,
        &[("assignment_kind", assignment_kind.as_str()), ("version", "v2")],
    );
    nickname
}
