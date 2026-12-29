//! Owns a wait's periodic upkeep: nudge stalled assignments, then read what changed meanwhile.

use std::time::Duration;

use codex_agent_task_store::WakeRead;
use tokio::time::Instant;

use super::super::task_store_errors::task_store_context_error;
use super::activity::WaitOutcome;
use super::activity::read_wake_events;
use super::activity::wait_until_deadline;
use super::consumer::WaitConsumer;
use super::cursor::ProgressScan;
use super::open_wait::EndedWait;
use super::open_wait::OpenWait;
use super::result::wait_cancelled;
use super::stalled::nudge_stalled_assignments;

pub(super) struct MaintenanceSchedule {
    interval: Duration,
    deadline: Option<Instant>,
    explicit_timeout: bool,
}

impl MaintenanceSchedule {
    pub(super) fn new(wait_started: Instant, interval: Duration, explicit_timeout: bool) -> Self {
        Self {
            interval,
            deadline: Some(wait_started + interval),
            explicit_timeout,
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// `None` means nothing is worth returning yet, so the wait goes on.
    pub(super) async fn run_if_due(
        &mut self,
        open: &mut OpenWait<'_>,
        consumer: &WaitConsumer<'_>,
        scan: &ProgressScan,
    ) -> Result<Option<(WaitOutcome, WakeRead)>, EndedWait> {
        let now = Instant::now();
        if !self.deadline.is_some_and(|value| now >= value) {
            return Ok(None);
        }
        let cursor = scan.cursor;
        let store = consumer.store.as_ref();
        let root_session_id = consumer.root_session_id.as_deref();
        let maintenance = async {
            if open.turn.session_source.is_non_root_agent() {
                false
            } else {
                nudge_stalled_assignments(
                    open.session,
                    open.turn.as_ref(),
                    store,
                    root_session_id,
                    open.input.turn_state,
                    &mut open.nudged_assignment_ids,
                )
                .await
            }
        };
        let fresh_nudge = tokio::select! {
            biased;
            _ = open.cancellation_token.cancelled() => {
                scan.record_drained_pages(open.turn);
                return Err(wait_cancelled().into());
            }
            _ = wait_until_deadline(open.deadline) => return Err(open.timed_out(cursor)),
            completed = maintenance => completed,
        };
        open.checkpoint(cursor)?;
        let read = tokio::select! {
            biased;
            _ = open.cancellation_token.cancelled() => {
                scan.record_drained_pages(open.turn);
                return Err(wait_cancelled().into());
            }
            _ = wait_until_deadline(open.deadline) => return Err(open.timed_out(cursor)),
            read = read_wake_events(store, root_session_id, scan.scan_cursor) => {
                open.checkpoint(cursor)?;
                read
            },
        };
        self.deadline = if self.interval.is_zero() {
            None
        } else {
            Some(now + self.interval)
        };
        let wake_read = read.map_err(|error| {
            scan.record_drained_pages(open.turn);
            task_store_context_error(
                "wait_agent",
                "agent_team/wait could not reread durable typed-task progress after maintenance",
                error,
            )
        })?;
        if !wake_read.updated_agents.is_empty() {
            return Ok(Some((WaitOutcome::DurableActivity, wake_read)));
        }
        // A nudge is maintenance, not a deliverable update. A caller
        // that gave timeout_ms keeps waiting until its deadline and
        // receives the accumulated nudges with that result.
        if fresh_nudge && !self.explicit_timeout {
            return Ok(Some((WaitOutcome::MaintenanceActivity, wake_read)));
        }
        Ok(None)
    }
}
