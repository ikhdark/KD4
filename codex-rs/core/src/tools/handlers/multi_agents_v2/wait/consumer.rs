//! Owns the identity an agent waits as: its bound attempt, or its path in the durable task tree.

use std::sync::Arc;

use codex_agent_task_store::AgentTaskBinding;
use codex_agent_task_store::LocalAgentTaskStore;
use codex_protocol::AgentPath;

use crate::agent::task_coordinator::AgentTaskCoordinator;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

pub(super) struct WaitConsumer<'a> {
    pub(super) coordinator: &'a AgentTaskCoordinator,
    pub(super) store: Option<Arc<LocalAgentTaskStore>>,
    pub(super) root_session_id: Option<String>,
    pub(super) agent_path: String,
}

impl<'a> WaitConsumer<'a> {
    pub(super) fn for_turn(session: &'a Session, turn: &TurnContext) -> Self {
        let coordinator = session.services.agent_control.task_coordinator();
        Self {
            coordinator,
            store: coordinator.store(),
            root_session_id: coordinator.root_session_id(),
            agent_path: turn
                .session_source
                .get_agent_path()
                .unwrap_or_else(AgentPath::root)
                .to_string(),
        }
    }
}

pub(super) fn bound_attempt(session: &Session, turn: &TurnContext) -> Option<AgentTaskBinding> {
    session
        .services
        .agent_control
        .task_coordinator()
        .binding_for_turn(turn)
        .filter(|binding| binding.thread_id.as_deref() == Some(session.thread_id.to_string().as_str()))
}
