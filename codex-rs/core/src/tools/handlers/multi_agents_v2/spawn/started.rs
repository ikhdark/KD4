//! Owns what the parent records about a worker that started.

use std::sync::Arc;

use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AssignmentKind;
use codex_agent_task_store::AttemptId;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::items::SubAgentActivityItem;
use codex_protocol::protocol::SubAgentActivityKind;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::handlers::multi_agents_v2::emit_sub_agent_activity;

pub(super) struct StartedWorker<'a> {
    pub(super) thread_id: ThreadId,
    pub(super) agent_path: &'a AgentPath,
    pub(super) assignment_id: AssignmentId,
    pub(super) attempt_id: AttemptId,
    pub(super) assignment_kind: AssignmentKind,
    pub(super) dispatch_id: String,
    pub(super) coverage_id: &'a str,
}

pub(super) async fn record_started_worker(
    session: &Arc<Session>,
    turn: &TurnContext,
    call_id: &str,
    started: StartedWorker<'_>,
) {
    let StartedWorker { thread_id: new_thread_id, agent_path, assignment_id, attempt_id, assignment_kind, dispatch_id, coverage_id } = started;
    if turn.turn_timing_state.runtime_async_observations_enabled() {
        turn.turn_timing_state.observe_runtime_queued("agent_spawned", call_id, serde_json::json!({
            "parent_thread_id":session.thread_id, "parent_turn_id":turn.sub_id,
            "child_thread_id":new_thread_id, "assignment_id":assignment_id.to_string(),
            "agent_path":agent_path.to_string()}));
    }
    session.services.agent_control.start_upkeep(session, turn);
    // Publish the parent coverage link before optional metadata can suspend.
    session.record_delegation_dispatch(turn, &dispatch_id, coverage_id, assignment_id);
    if assignment_kind == AssignmentKind::ScopedWrite {
        crate::session::candidate::track(turn, assignment_id, attempt_id);
    }
    crate::tools::handlers::plan::report_points::note_worker(turn);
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
}
