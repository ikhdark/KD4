//! Only the active root owns user-configured subagent lifecycle hooks.
//! Never install its registry or execution privileges as worker tool hooks.
use std::sync::{Arc, Weak};

use codex_protocol::protocol::{SessionSource, SubAgentSource};
use tokio_util::sync::CancellationToken;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::context::SharedTurnDiffTracker;

struct Parent {
    session: Weak<Session>,
    turn: Weak<TurnContext>,
    cancel: CancellationToken,
}

pub(crate) struct LifecycleOwner {
    pub(crate) session: Arc<Session>,
    pub(crate) turn: Arc<TurnContext>,
    pub(crate) tracker: SharedTurnDiffTracker,
    pub(crate) cancel: CancellationToken,
}

pub(super) async fn bind_parent(session: &Session, turn: &TurnContext) {
    let SessionSource::SubAgent(SubAgentSource::ThreadSpawn { parent_thread_id, .. }) = &turn.session_source else { return; };
    let Some(parent) = session.services.agent_control.root_session_for_permissions(session.thread_id).await else { return; };
    if parent.thread_id != *parent_thread_id { return; }
    let active = parent.active_turn.lock().await;
    let Some(task) = active.as_ref().and_then(|t| t.task.as_ref()) else { return; };
    if task.turn_context.validation_root_turn == turn.validation_root_turn
        && Arc::ptr_eq(&task.turn_context.full_suite_budget, &turn.full_suite_budget)
        && !task.turn_context.session_source.is_non_root_agent()
    {
        turn.extension_data.insert(Parent {
            session: Arc::downgrade(&parent), turn: Arc::downgrade(&task.turn_context),
            cancel: task.cancellation_token.clone(),
        });
    }
}

pub(crate) fn lifecycle_owner(turn: &TurnContext) -> Option<LifecycleOwner> {
    let parent = turn.extension_data.get::<Parent>()?;
    if parent.cancel.is_cancelled() { return None; }
    let root = parent.turn.upgrade()?;
    let tracker = root.extension_data.get::<SharedTurnDiffTracker>()?;
    Some(LifecycleOwner {
        session: parent.session.upgrade()?, turn: root, tracker: Arc::clone(&*tracker),
        cancel: parent.cancel.clone(),
    })
}

pub(crate) fn lifecycle_hooks(turn: &TurnContext) -> Option<Arc<codex_hooks::Hooks>> {
    turn.extension_data.get::<Parent>()?.session.upgrade().map(|parent| parent.hooks())
}
