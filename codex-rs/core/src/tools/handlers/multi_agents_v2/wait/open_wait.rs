//! Owns what ends any wait early: new input, cancellation or the deadline of the cell around it.

use std::sync::Arc;

use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::session::InputQueueActivity;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::state::TurnState;

/// One admitted wait.
pub(super) struct OpenWait<'a> {
    pub(super) session: &'a Arc<Session>,
    pub(super) turn: &'a Arc<TurnContext>,
    pub(super) cancellation_token: &'a CancellationToken,
    /// Only an enclosing cell sets one for a worker. A root also has the ceiling of a wait.
    pub(super) deadline: Option<Instant>,
    pub(super) input: AgentWaitInput<'a>,
}

pub(super) struct AgentWaitInput<'a> {
    pub(super) session: &'a Session,
    pub(super) turn_state: Option<&'a tokio::sync::Mutex<TurnState>>,
    pub(super) receiver: tokio::sync::watch::Receiver<InputQueueActivity>,
}

impl AgentWaitInput<'_> {
    /// New user input. Mail does not end a wait for workers: their results are its outcomes.
    pub(super) async fn steered(&mut self) {
        loop {
            self.receiver.borrow_and_update();
            let pending = self.session.input_queue.pending_agent_activity(self.turn_state).await;
            if pending == Some(InputQueueActivity::Steer) {
                return;
            }
            if self.receiver.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    pub(super) async fn next(&mut self) -> InputQueueActivity {
        self.session
            .input_queue
            .next_agent_activity(self.turn_state, &mut self.receiver)
            .await
    }
}

pub(super) fn deadline_elapsed(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|deadline| Instant::now() >= deadline)
}

pub(super) async fn wait_until_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

pub(super) fn earliest_deadline(first: Option<Instant>, second: Option<Instant>) -> Option<Instant> {
    match (first, second) {
        (Some(first), Some(second)) => Some(first.min(second)),
        (first, second) => first.or(second),
    }
}
