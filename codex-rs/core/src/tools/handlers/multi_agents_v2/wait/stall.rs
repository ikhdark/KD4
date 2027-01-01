//! Owns the regular look at awaited workers: whether one has something for the root, and whether any of them still works.

use std::time::Duration;

use codex_agent_task_store::AttemptState;
use codex_protocol::ThreadId;
use codex_protocol::protocol::AgentStatus;
use serde_json::Value;
use tokio::time::Instant;

use crate::session::session::Session;

const CHECK_INTERVAL: Duration = Duration::from_secs(2);
/// The store learns within moments that a turn has ended. An attempt that is open for longer was
/// never started: the message for it did not reach the worker.
const UNSTARTED_AFTER: Duration = Duration::from_secs(10);
const STOPPED: &str =
    "None of the pending agents is working. They were stopped and keep their work: followup_task continues one, agent_control/abandon ends its assignment.";
const PARKED: &str =
    "None of the pending agents is working. Those listed here wait until you answer them with send_message:";

const UNSTARTED: &str =
    "None of the pending agents is working. Their last turn has ended, but their current attempt is still open: the message that starts it never reached them. Send it again with followup_task, or end the assignment with agent_control/abandon.";

enum Look {
    Working,
    /// What the root has to do before anything here goes on.
    Idle(String),
    /// No turn runs or is about to, and the attempts are still open.
    Ended(Vec<ThreadId>),
}

pub(super) enum Found {
    /// The names of workers that published something or wait for an answer.
    News(Vec<String>),
    /// None of them works. The sentence says what the root can do.
    Stalled(String),
}

/// Two looks in a row leave a follow-up or message that was just sent the time to start.
/// One timer serves both questions: a second one in the same wait would cut off the looks.
pub(super) struct StallCheck {
    next_look: Instant,
    seen_before: bool,
    ended_since: Option<Instant>,
}

impl StallCheck {
    pub(super) fn new() -> Self {
        Self { next_look: Instant::now(), seen_before: false, ended_since: None }
    }

    /// Ends when a worker has news or none of them works. `None` from `awaited` means that
    /// something can still start by itself. Dropping and calling it again keeps its pace.
    pub(super) async fn watch(
        &mut self,
        session: &Session,
        awaited: impl Fn() -> Option<Vec<ThreadId>>,
        news: impl Fn() -> Vec<String>,
    ) -> Found {
        loop {
            tokio::time::sleep_until(self.next_look).await;
            // A worker that begins to wait writes no event.
            let workers = news();
            if !workers.is_empty() {
                return Found::News(workers);
            }
            let look = look(session, awaited()).await;
            self.next_look = Instant::now() + CHECK_INTERVAL;
            let found = match look {
                Look::Ended(threads) => {
                    let since = *self.ended_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= UNSTARTED_AFTER && attempts_are_open(session, &threads).await {
                        return Found::Stalled(UNSTARTED.to_string());
                    }
                    self.seen_before = false;
                    continue;
                }
                Look::Idle(found) => Some(found),
                Look::Working => None,
            };
            self.ended_since = None;
            let seen_before = std::mem::replace(&mut self.seen_before, found.is_some());
            if let Some(found) = found && seen_before {
                return Found::Stalled(found);
            }
        }
    }
}

async fn attempts_are_open(session: &Session, threads: &[ThreadId]) -> bool {
    let coordinator = session.services.agent_control.task_coordinator();
    let bindings = coordinator.bindings_for_recovery();
    for thread in threads {
        let thread = thread.to_string();
        let Some(binding) = bindings.iter().find(|binding| binding.thread_id.as_deref() == Some(thread.as_str())) else {
            return false;
        };
        match coordinator.get_agent_task_authorization(binding.assignment_id).await {
            Ok(task) if task.current_attempt.state == AttemptState::Active => {}
            _ => return false,
        }
    }
    true
}

async fn look(session: &Session, awaited: Option<Vec<ThreadId>>) -> Look {
    let Some(threads) = awaited.filter(|threads| !threads.is_empty()) else {
        return Look::Working;
    };
    let control = &session.services.agent_control;
    let coordinator = control.task_coordinator();
    let parked = coordinator.parked_among(&threads);
    let mut stopped = false;
    for thread in threads.iter().filter(|thread| !parked.contains(thread)) {
        match control.get_status(*thread).await {
            AgentStatus::Running => return Look::Working,
            // A finished worker that was only loaded again looks the same as one that starts.
            AgentStatus::PendingInit if control.has_turn_or_start(*thread).await => return Look::Working,
            // Without a live or retained runtime only a follow-up can continue it.
            AgentStatus::Interrupted | AgentStatus::NotFound => stopped = true,
            // Its turn has ended.
            _ => {}
        }
    }
    if !parked.is_empty() {
        return Look::Idle(format!("{PARKED} {}", Value::from(coordinator.describe_parked(&threads))));
    }
    if stopped { Look::Idle(STOPPED.to_string()) } else { Look::Ended(threads) }
}
