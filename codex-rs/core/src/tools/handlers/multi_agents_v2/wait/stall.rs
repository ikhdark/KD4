//! Owns noticing that nothing can complete a wait any more, because no awaited worker works.

use std::time::Duration;

use codex_protocol::ThreadId;
use codex_protocol::protocol::AgentStatus;
use serde_json::Value;
use tokio::time::Instant;

use crate::session::session::Session;

const CHECK_INTERVAL: Duration = Duration::from_secs(2);
const STOPPED: &str =
    "None of the pending agents is working. They were stopped and keep their work: followup_task continues one, agent_control/abandon ends its assignment.";
const PARKED: &str =
    "None of the pending agents is working. Those listed here wait until you answer them with send_message:";

/// Two looks in a row leave a follow-up or message that was just sent the time to start.
pub(super) struct StallCheck {
    next_look: Instant,
    seen_before: bool,
}

impl StallCheck {
    pub(super) fn new() -> Self {
        Self { next_look: Instant::now(), seen_before: false }
    }

    /// Ends with what to do when none of the awaited workers works. `None` from `awaited` means
    /// that something can still start by itself. Dropping and calling it again keeps its pace.
    pub(super) async fn stalled(
        &mut self,
        session: &Session,
        awaited: impl Fn() -> Option<Vec<ThreadId>>,
    ) -> String {
        loop {
            tokio::time::sleep_until(self.next_look).await;
            let found = look(session, awaited()).await;
            self.next_look = Instant::now() + CHECK_INTERVAL;
            let seen_before = std::mem::replace(&mut self.seen_before, found.is_some());
            if let Some(found) = found && seen_before {
                return found;
            }
        }
    }
}

async fn look(session: &Session, awaited: Option<Vec<ThreadId>>) -> Option<String> {
    let threads = awaited?;
    let control = &session.services.agent_control;
    let coordinator = control.task_coordinator();
    let parked = coordinator.parked_among(&threads);
    let mut stopped = false;
    for thread in threads.iter().filter(|thread| !parked.contains(thread)) {
        match control.get_status(*thread).await {
            AgentStatus::PendingInit | AgentStatus::Running => return None,
            // Without a live or retained runtime only a follow-up can continue it.
            AgentStatus::Interrupted | AgentStatus::NotFound => stopped = true,
            // Its turn has ended; the store learns of it in a moment.
            _ => {}
        }
    }
    if !parked.is_empty() {
        return Some(format!("{PARKED} {}", Value::from(coordinator.describe_parked(&threads))));
    }
    stopped.then(|| STOPPED.to_string())
}
