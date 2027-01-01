use crate::FunctionCallError;
use crate::agent::control::AgentReferenceError;
use crate::agent::control::agent_parent;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use std::sync::Arc;

fn not_started_yet(path: &str) -> String {
    format!("{path} is queued and has not started, so it cannot receive anything. Withdraw it with interrupt and spawn the changed assignment, or wait for it.")
}

pub(super) fn require_agent_path(
    path: Option<codex_protocol::AgentPath>,
) -> Result<codex_protocol::AgentPath, FunctionCallError> {
    path.ok_or_else(|| FunctionCallError::RespondToModel("target agent is missing an agent_path".into()))
}

/// Resolves a message recipient. Assignments name workers as the root does, so
/// a name with no agent below the calling worker can also mean its peer.
pub(super) async fn resolve_message_target(
    session: &Arc<Session>,
    turn: &Arc<TurnContext>,
    target: &str,
) -> Result<ThreadId, FunctionCallError> {
    let peer = peer_path(session, turn, target);
    resolve_agent_target(session, turn, peer.as_deref().unwrap_or(target)).await
}

/// The agent next to the calling worker that `target` names, unless the name
/// already selects an agent in the worker's own scope. An absolute path means
/// the same in both scopes and is left to the ordinary resolution.
fn peer_path(session: &Session, turn: &TurnContext, target: &str) -> Option<AgentPath> {
    let caller = turn
        .session_source
        .get_agent_path()
        .filter(|path| !path.is_root())?;
    if is_registered(session, &caller.resolve(target).ok()?) {
        return None;
    }
    let parent = agent_parent(caller.as_str())?;
    let peer = AgentPath::try_from(parent).ok()?.resolve(target).ok()?;
    (peer != caller && is_registered(session, &peer)).then_some(peer)
}

fn is_registered(session: &Session, path: &AgentPath) -> bool {
    let control = &session.services.agent_control;
    control
        .task_coordinator()
        .binding_for_agent_path(path)
        .is_some()
        || control.get_agent_id_for_path(path).is_some()
}

/// Resolves a single tool-facing agent target to a thread id.
pub(super) async fn resolve_agent_target(
    session: &Arc<Session>,
    turn: &Arc<TurnContext>,
    target: &str,
) -> Result<ThreadId, FunctionCallError> {
    // Reject malformed named paths before root registration or any durable
    // agent rehydration. Runtime/rehydration failures below stay uncertain.
    let thread_id = ThreadId::from_string(target);
    if thread_id.is_err() {
        turn.session_source.get_agent_path()
            .unwrap_or_else(codex_protocol::AgentPath::root)
            .resolve(target)
            .map_err(|message| FunctionCallError::structured(
                codex_protocol::tool_failure::ToolFailure::no_effects(
                    codex_protocol::tool_failure::ToolFailureCode::Failed, message,
                ),
            ))?;
    }
    register_session_root(session, turn);
    // Compact UUIDs overlap the valid task-name grammar. Named aliases win in
    // the caller's scope; a hyphenated UUID always selects the concrete ID.
    if target.len() == 32
        && target
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        let control = &session.services.agent_control;
        let path = turn
            .session_source
            .get_agent_path()
            .unwrap_or_else(codex_protocol::AgentPath::root)
            .join(target)
            .map_err(FunctionCallError::RespondToModel)?;
        if is_registered(session, &path) {
            return control
                .resolve_agent_reference(&turn.session_source, target)
                .await
                .map_err(reference_error);
        }
    }
    if let Ok(thread_id) = thread_id {
        if session
            .services
            .agent_control
            .ensure_agent_known(thread_id)
            .is_err()
        {
            session
                .services
                .agent_control
                .rehydrate_bound_agent(thread_id)
                .await
                .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
        }
        return Ok(thread_id);
    }

    if let Ok(path) = turn.session_source.get_agent_path().unwrap_or_else(AgentPath::root).resolve(target)
        && super::spawn::unstarted::UnstartedSpawns::of(session).stage_of(path.as_str()).is_some()
    {
        return Err(FunctionCallError::structured(ToolFailure::handler_refusal(
            ToolFailureCode::Failed,
            not_started_yet(path.as_str()),
            "agent_target",
        )));
    }
    session
        .services
        .agent_control
        .resolve_agent_reference(&turn.session_source, target)
        .await
        .map_err(reference_error)
}

fn reference_error(error: AgentReferenceError) -> FunctionCallError {
    let message = match error {
        AgentReferenceError::InvalidPath(message) => message,
        AgentReferenceError::NotFound(path) => format!("live agent path `{}` not found", path.as_str()),
        AgentReferenceError::Rehydration(error) => {
            return FunctionCallError::RespondToModel(error.to_string());
        }
    };
    FunctionCallError::structured(ToolFailure::handler_refusal(
        ToolFailureCode::Failed,
        message,
        "agent_target",
    ))
}

pub(super) fn register_session_root(session: &Arc<Session>, turn: &Arc<TurnContext>) {
    session
        .services
        .agent_control
        .register_session_root(session.thread_id, turn.parent_thread_id);
}
