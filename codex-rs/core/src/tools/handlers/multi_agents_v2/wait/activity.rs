//! Select between queued input, durable agent events and the wait deadlines.

use crate::session::InputQueueActivity;
use codex_agent_task_store::WakeEventId;
use codex_agent_task_store::WakeRead;
use codex_agent_task_store::WakeReadStatus;
use tokio::time::Instant;

pub(super) struct AgentWaitInput<'a> {
    pub(super) session: &'a crate::session::session::Session,
    pub(super) turn_state: Option<&'a tokio::sync::Mutex<crate::state::TurnState>>,
    pub(super) receiver: tokio::sync::watch::Receiver<InputQueueActivity>,
}

impl AgentWaitInput<'_> {
    pub(super) async fn current(&mut self) -> Option<WaitOutcome> {
        self.receiver.borrow_and_update();
        self.session
            .input_queue
            .pending_agent_activity(self.turn_state)
            .await
            .map(input_outcome)
    }

    pub(super) async fn next(&mut self) -> WaitOutcome {
        input_outcome(
            self.session
                .input_queue
                .next_agent_activity(self.turn_state, &mut self.receiver)
                .await,
        )
    }
}

fn input_outcome(activity: InputQueueActivity) -> WaitOutcome {
    match activity {
        InputQueueActivity::Mailbox => WaitOutcome::MailboxActivity,
        InputQueueActivity::Steer => WaitOutcome::Steered,
        InputQueueActivity::InternalCompletion => WaitOutcome::DeferredCompletion,
    }
}

fn input_only_read(cursor: Option<WakeEventId>) -> WakeRead {
    WakeRead {
        status: WakeReadStatus::Unknown,
        reason: None,
        updated_agents: Vec::new(),
        latest_event_id: cursor,
        lost_to_retention_count: 0,
        remaining_count: 0,
        truncated_count: 0,
        timed_out: false,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum WaitOutcome {
    MailboxActivity,
    /// A deferred MCP result is queued for the next request.
    DeferredCompletion,
    DurableActivity,
    MaintenanceActivity,
    Steered,
    BoundaryElapsed,
    TimedOut,
}

pub(super) fn deadline_elapsed(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|deadline| Instant::now() >= deadline)
}

pub(super) async fn wait_until_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) if Instant::now() < deadline => tokio::time::sleep_until(deadline).await,
        Some(_) => {}
        None => std::future::pending().await,
    }
}

pub(super) fn earliest_deadline(first: Option<Instant>, second: Option<Instant>) -> Option<Instant> {
    match (first, second) {
        (Some(first), Some(second)) => Some(std::cmp::min(first, second)),
        (Some(deadline), None) | (None, Some(deadline)) => Some(deadline),
        (None, None) => None,
    }
}

pub(super) async fn read_wake_events(
    store: Option<&std::sync::Arc<codex_agent_task_store::LocalAgentTaskStore>>,
    root_session_id: Option<&str>,
    cursor: Option<WakeEventId>,
) -> codex_agent_task_store::StoreResult<WakeRead> {
    match (store, root_session_id) {
        (Some(store), Some(root_session_id)) => {
            store
                .read_wake_events(root_session_id.to_string(), cursor)
                .await
        }
        _ => Ok(WakeRead {
            status: WakeReadStatus::NoStream,
            reason: None,
            updated_agents: Vec::new(),
            latest_event_id: cursor,
            lost_to_retention_count: 0,
            remaining_count: 0,
            truncated_count: 0,
            timed_out: false,
        }),
    }
}

async fn wait_wake_events(
    store: Option<&std::sync::Arc<codex_agent_task_store::LocalAgentTaskStore>>,
    root_session_id: Option<&str>,
    cursor: Option<WakeEventId>,
) -> codex_agent_task_store::StoreResult<WakeRead> {
    match (store, root_session_id) {
        (Some(store), Some(root_session_id)) => {
            store
                .wait_for_wake_events(root_session_id.to_string(), cursor)
                .await
        }
        _ => std::future::pending().await,
    }
}

// The explicit input, deadline, durable-store, and cursor owners document
// every wake source participating in this private wait state machine.
pub(super) async fn wait_for_activity(
    input: &mut AgentWaitInput<'_>,
    deadline: Option<Instant>,
    maintenance_deadline: Option<Instant>,
    store: Option<&std::sync::Arc<codex_agent_task_store::LocalAgentTaskStore>>,
    root_session_id: Option<&str>,
    cursor: Option<WakeEventId>,
) -> codex_agent_task_store::StoreResult<(WaitOutcome, WakeRead)> {
    let timed_out = || Ok((WaitOutcome::TimedOut, input_only_read(cursor)));
    let activity = if deadline.is_some() {
        tokio::select! {
            biased;
            _ = wait_until_deadline(deadline) => return timed_out(),
            activity = input.current() => activity,
        }
    } else {
        input.current().await
    };
    if let Some(outcome) = activity {
        return Ok((outcome, input_only_read(cursor)));
    }
    if !deadline_elapsed(maintenance_deadline) {
        tokio::select! {
            biased;
            outcome = input.next() => return Ok((outcome, input_only_read(cursor))),
            _ = wait_until_deadline(deadline) => return timed_out(),
            durable = wait_wake_events(store, root_session_id, cursor) => {
                return Ok((WaitOutcome::DurableActivity, durable?));
            },
            _ = wait_until_deadline(maintenance_deadline) => {},
        }
    }
    // Maintenance may sample the stream. The caller's absolute deadline may
    // not: a final read or hydration could block beyond it.
    tokio::select! {
        biased;
        outcome = input.next() => Ok((outcome, input_only_read(cursor))),
        _ = wait_until_deadline(deadline) => timed_out(),
        current = read_wake_events(store, root_session_id, cursor) => {
            let current = current?;
            Ok(if current.updated_agents.is_empty() {
                (WaitOutcome::BoundaryElapsed, current)
            } else {
                (WaitOutcome::DurableActivity, current)
            })
        },
    }
}
