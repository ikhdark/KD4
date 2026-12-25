//! Owns which thread and session a start belongs to.

use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::protocol::InitialHistory;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::SessionSource;

use crate::agent::AgentControl;
use crate::session::session::SessionConfiguration;

/// The started thread, and the threads it descends from.
pub(super) struct ThreadLineage {
    pub(super) thread_id: ThreadId,
    pub(super) forked_from_id: Option<ThreadId>,
    pub(super) parent_thread_id: Option<ThreadId>,
    /// The thread whose completed-tool history a fork starts from.
    pub(super) tool_history_fork_source: Option<ThreadId>,
}

/// Also records the resolved ancestry in `session_configuration`.
pub(super) fn resolve_thread_lineage(
    session_configuration: &mut SessionConfiguration,
    initial_history: &InitialHistory,
) -> ThreadLineage {
    let forked_from_id = session_configuration
        .forked_from_thread_id
        .or_else(|| initial_history.forked_from_id());
    session_configuration.forked_from_thread_id = forked_from_id;
    let tool_history_fork_source = matches!(initial_history, InitialHistory::Forked(_))
        .then_some(forked_from_id)
        .flatten();
    let parent_thread_id = session_configuration
        .parent_thread_id
        .or_else(|| initial_history.get_resumed_parent_thread_id());
    session_configuration.parent_thread_id = parent_thread_id;
    let thread_id = match initial_history {
        InitialHistory::New | InitialHistory::Cleared | InitialHistory::Forked(_) => {
            ThreadId::default()
        }
        InitialHistory::Resumed(resumed_history) => resumed_history.conversation_id,
    };
    ThreadLineage {
        thread_id,
        forked_from_id,
        parent_thread_id,
        tool_history_fork_source,
    }
}

pub(super) fn resolve_session_id(
    initial_history: &InitialHistory,
    session_source: &SessionSource,
    agent_control: &AgentControl,
    thread_id: ThreadId,
) -> SessionId {
    let resumed_session_id = match initial_history {
        InitialHistory::Resumed(resumed) => {
            resumed.history.iter().find_map(|item| match item {
                RolloutItem::SessionMeta(meta_line) => Some(meta_line.meta.session_id),
                _ => None,
            })
        }
        InitialHistory::New | InitialHistory::Cleared | InitialHistory::Forked(_) => None,
    };
    // Legacy subagent rollouts synthesize session_id from their own thread id.
    let resumed_session_id = resumed_session_id.filter(|session_id| {
        !session_source.is_non_root_agent()
            || *session_id != SessionId::from(thread_id)
    });
    resumed_session_id.unwrap_or_else(|| {
        if session_source.is_non_root_agent() {
            agent_control.session_id()
        } else {
            SessionId::from(thread_id)
        }
    })
}
