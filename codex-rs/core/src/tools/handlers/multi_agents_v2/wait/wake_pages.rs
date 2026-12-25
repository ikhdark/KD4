//! Owns joining durable wake pages: each must prove it follows the last without a gap or repeat.

use std::collections::BTreeSet;
use std::collections::HashSet;

use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::MAX_WAKE_EVENTS_PER_ROOT;
use codex_agent_task_store::WakeEventId;
use codex_agent_task_store::WakeRead;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::activity::AgentWaitInput;
use super::activity::WaitOutcome;
use super::activity::deadline_elapsed;
use super::activity::wait_until_deadline;
use super::authority::HydratedAssignments;
use super::continuation::MAX_WAKE_EVENT_DRAIN_PAGES;

pub(super) const MISSING_CURSOR: &str = "wait_agent durable wake omitted its cursor revision";

fn changed_revision(assignment_id: &AssignmentId) -> String {
    format!("assignment {assignment_id} changed revision during durable wake pagination")
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum WakePageAcceptance {
    Accepted,
    AggregateBoundReached,
    FailOpen(String),
}

pub(super) struct WakeEventDrain {
    combined: WakeRead,
    hydrated_assignments: HydratedAssignments,
    seen_event_ids: HashSet<WakeEventId>,
    page_count: usize,
}

impl WakeEventDrain {
    pub(super) fn new(
        cursor: Option<WakeEventId>,
        mut first: WakeRead,
        hydrated_assignments: HydratedAssignments,
    ) -> Result<Self, String> {
        prove_durable_forward_progress(cursor, &first)?;
        if first.updated_agents.len() > MAX_WAKE_EVENTS_PER_ROOT {
            return Err(
                "wait_agent first durable page exceeded the retained-event bound".to_string(),
            );
        }
        let assignment_ids = wake_assignment_ids(&first);
        if !assignment_ids
            .iter()
            .all(|assignment_id| hydrated_assignments.revisions.contains_key(assignment_id))
        {
            return Err("wait_agent first durable page omitted an assignment revision".to_string());
        }
        let seen_event_ids = first
            .updated_agents
            .iter()
            .map(|event| event.event_id)
            .collect();
        first.truncated_count = first
            .lost_to_retention_count
            .saturating_add(first.remaining_count);
        Ok(Self {
            combined: first,
            hydrated_assignments,
            seen_event_ids,
            page_count: 1,
        })
    }

    pub(super) fn push(
        &mut self,
        page: WakeRead,
        hydrated_assignments: HydratedAssignments,
    ) -> WakePageAcceptance {
        if self.page_count >= MAX_WAKE_EVENT_DRAIN_PAGES
            || self
                .combined
                .updated_agents
                .len()
                .saturating_add(page.updated_agents.len())
                > MAX_WAKE_EVENTS_PER_ROOT
        {
            return WakePageAcceptance::AggregateBoundReached;
        }
        let Some(cursor) = self.cursor() else {
            return WakePageAcceptance::FailOpen(
                "the accepted wake page omitted its exact cursor".to_string(),
            );
        };
        if let Err(message) = prove_durable_forward_progress(Some(cursor), &page) {
            return WakePageAcceptance::FailOpen(message);
        }
        if page.lost_to_retention_count != 0 {
            return WakePageAcceptance::FailOpen(
                "an exact retained wake cursor unexpectedly crossed the retention floor"
                    .to_string(),
            );
        }
        if page
            .updated_agents
            .iter()
            .any(|event| self.seen_event_ids.contains(&event.event_id))
        {
            return WakePageAcceptance::FailOpen(
                "durable wake pagination repeated an accepted event".to_string(),
            );
        }
        let page_assignment_ids = wake_assignment_ids(&page);
        if !page_assignment_ids
            .iter()
            .all(|assignment_id| hydrated_assignments.revisions.contains_key(assignment_id))
        {
            return WakePageAcceptance::FailOpen(
                "durable wake pagination omitted a task revision".to_string(),
            );
        }
        for (assignment_id, current) in &hydrated_assignments.revisions {
            let Some(accepted) = self.hydrated_assignments.revisions.get(assignment_id) else {
                continue;
            };
            if current != accepted {
                return WakePageAcceptance::FailOpen(changed_revision(assignment_id));
            }
        }

        self.seen_event_ids
            .extend(page.updated_agents.iter().map(|event| event.event_id));
        self.hydrated_assignments
            .revisions
            .extend(hydrated_assignments.revisions);
        self.hydrated_assignments
            .tasks
            .extend(hydrated_assignments.tasks);
        self.hydrated_assignments.failures.extend(hydrated_assignments.failures);
        self.combined.reason = page.reason.or(self.combined.reason);
        self.combined.updated_agents.extend(page.updated_agents);
        self.combined.latest_event_id = page.latest_event_id;
        self.combined.remaining_count = page.remaining_count;
        self.combined.truncated_count = self
            .combined
            .lost_to_retention_count
            .saturating_add(self.combined.remaining_count);
        self.combined.timed_out = false;
        self.page_count = self.page_count.saturating_add(1);
        WakePageAcceptance::Accepted
    }

    pub(super) fn should_continue(&self) -> bool {
        self.hydrated_assignments.failures.is_empty() && self.combined.remaining_count > 0
            && self.page_count < MAX_WAKE_EVENT_DRAIN_PAGES
            && self.combined.updated_agents.len() < MAX_WAKE_EVENTS_PER_ROOT
            && !self
                .hydrated_assignments
                .tasks
                .values()
                .any(|task| task.current_attempt.state.is_terminal())
    }

    pub(super) fn cursor(&self) -> Option<WakeEventId> {
        self.combined.latest_event_id
    }

    pub(super) fn assignment_ids(&self) -> BTreeSet<AssignmentId> {
        self.hydrated_assignments
            .revisions
            .keys()
            .copied()
            .collect()
    }

    fn verify_same_revisions(
        &self,
        hydrated_assignments: &HydratedAssignments,
    ) -> Result<(), String> {
        for (assignment_id, accepted) in &self.hydrated_assignments.revisions {
            let Some(current) = hydrated_assignments.revisions.get(assignment_id) else {
                return Err("durable wake pagination lost an assignment revision".to_string());
            };
            if current != accepted {
                return Err(changed_revision(assignment_id));
            }
        }
        Ok(())
    }

    pub(super) fn replace_if_same_revisions(
        &mut self,
        hydrated_assignments: HydratedAssignments,
    ) -> Result<(), String> {
        self.verify_same_revisions(&hydrated_assignments)?;
        self.hydrated_assignments = hydrated_assignments;
        Ok(())
    }

    pub(super) fn internally_drained_pages(&self) -> usize {
        self.page_count.saturating_sub(1)
    }

    pub(super) fn finish(self) -> (WakeRead, HydratedAssignments) {
        (self.combined, self.hydrated_assignments)
    }
}

pub(super) fn prove_durable_forward_progress(
    cursor: Option<WakeEventId>,
    wake_read: &WakeRead,
) -> Result<(), String> {
    if wake_read.updated_agents.is_empty() {
        return Err("wait_agent durable wake contained no advancing event".to_string());
    }
    let Some(latest) = wake_read.latest_event_id else {
        return Err(MISSING_CURSOR.to_string());
    };
    if cursor == Some(latest) {
        return Err("wait_agent durable wake repeated its cursor identity".to_string());
    }
    if wake_read.updated_agents.last().map(|event| event.event_id) != Some(latest) {
        return Err("wait_agent durable wake cursor did not identify its final event".to_string());
    }
    let mut page_ids = HashSet::with_capacity(wake_read.updated_agents.len());
    for event in &wake_read.updated_agents {
        if cursor == Some(event.event_id) || !page_ids.insert(event.event_id) {
            return Err("wait_agent durable wake page repeated an event identity".to_string());
        }
    }
    if wake_read.truncated_count
        != wake_read
            .lost_to_retention_count
            .saturating_add(wake_read.remaining_count)
    {
        return Err("wait_agent durable wake omitted exact retained-event bounds".to_string());
    }
    Ok(())
}

pub(super) fn wake_assignment_ids(wake_read: &WakeRead) -> BTreeSet<AssignmentId> {
    wake_read
        .updated_agents
        .iter()
        .map(|event| event.assignment_id)
        .collect()
}

pub(super) enum BacklogPageRead {
    Page(codex_agent_task_store::StoreResult<WakeRead>),
    Activity(WaitOutcome),
    Cancelled,
    TimedOut,
}

pub(super) async fn read_next_wake_page(
    store: &std::sync::Arc<codex_agent_task_store::LocalAgentTaskStore>,
    root_session_id: &str,
    cursor: WakeEventId,
    input: &mut AgentWaitInput<'_>,
    cancellation_token: &CancellationToken,
    deadline: Option<Instant>,
) -> BacklogPageRead {
    tokio::select! {
        biased;
        _ = cancellation_token.cancelled() => BacklogPageRead::Cancelled,
        outcome = input.next() => {
            if deadline_elapsed(deadline) {
                BacklogPageRead::TimedOut
            } else {
                BacklogPageRead::Activity(outcome)
            }
        },
        _ = wait_until_deadline(deadline) => BacklogPageRead::TimedOut,
        page = store.read_wake_events(root_session_id.to_string(), Some(cursor)) => BacklogPageRead::Page(page),
    }
}
