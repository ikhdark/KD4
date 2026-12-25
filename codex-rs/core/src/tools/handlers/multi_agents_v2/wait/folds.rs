//! Owns which durable events do not end an ordinary wait.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use codex_agent_task_store::LocalAgentTaskStore;
use codex_agent_task_store::ObservationKind;
use codex_agent_task_store::WakeRead;

use crate::agent::control::agent_parent;

use super::WAIT_TRACE_TARGET;
use super::activity::WaitOutcome;
use super::activity::wait_until_deadline;
use super::authority::HydratedAssignments;
use super::authority::has_pending_required_gates;
use super::consumer::WaitConsumer;
use super::cursor::ProgressScan;
use super::open_wait::EndedWait;
use super::open_wait::OpenWait;
use super::progress::Progress;
use super::progress_metrics::record_folded;
use super::result::wait_cancelled;

/// Returns whether every event was folded, so the wait goes on from the
/// advanced scan cursor.
pub(super) async fn fold_known_events(
    open: &mut OpenWait<'_>,
    consumer: &WaitConsumer<'_>,
    store: &Arc<LocalAgentTaskStore>,
    scan: &mut ProgressScan,
    progress: &mut Progress,
    explicit_cursor: bool,
) -> Result<bool, EndedWait> {
    let cursor = scan.cursor;
    let Progress { outcome, wake_read, hydrated_assignments, .. } = progress;
    if *outcome != WaitOutcome::DurableActivity || !hydrated_assignments.failures.is_empty() {
        return Ok(false);
    }
    // An ordinary wait is a notification path, not a replay. A
    // caller can have read an exact report without advancing this
    // cursor, including in a different process before reconnect.
    if !explicit_cursor {
        let partial_ids = wake_read.updated_agents.iter()
            .filter(|event| event.reason == ObservationKind::PartialResult)
            .map(|event| event.event_id)
            .collect::<Vec<_>>();
        if !partial_ids.is_empty() {
            match open.before_delivery(store.consumed_partial_result_wakes(&consumer.agent_path, &partial_ids), cursor).await? {
                Ok(consumed) if !consumed.is_empty() => {
                    // Observe the original event order before filtering consumed
                    // partials. The coordinator deduplicates retained events.
                    record_folded(consumer.coordinator, open.turn, wake_read, hydrated_assignments, Some(&consumed));
                    wake_read.updated_agents.retain(|event| !consumed.contains(&event.event_id));
                    wake_read.reason = wake_read.updated_agents.last().map(|event| event.reason);
                    if wake_read.updated_agents.is_empty()
                        && wake_read.lost_to_retention_count == 0
                    {
                        // Keep the published cursor and recovery
                        // receipt intact until delivering a result.
                        scan.scan_cursor = wake_read.latest_event_id;
                        return Ok(true);
                    }
                }
                Ok(_) => {}
                Err(error) => tracing::warn!(target: WAIT_TRACE_TARGET, %error, "partial-result consumption unavailable; delivering unfiltered wakes"),
            }
        }
    }
    if is_admission_only(wake_read) {
        // Acknowledge admission in the scan and keep waiting; the
        // count is reported with whichever result ends this wait.
        open.folded_admission_events =
            open.folded_admission_events.saturating_add(wake_read.updated_agents.len());
        scan.scan_cursor = wake_read.latest_event_id;
        return Ok(true);
    }
    // Once the child's result mail has won a wake, these durable
    // completion events would end the next wait at once with nothing
    // new. Fold them the same way.
    if open.before_delivery(is_completion_only(
        store, wake_read, hydrated_assignments, &consumer.agent_path,
        CompletionMail::Delivered,
    ), cursor).await?
    {
        record_folded(consumer.coordinator, open.turn, wake_read, hydrated_assignments, None);
        open.folded_completion_events =
            open.folded_completion_events.saturating_add(wake_read.updated_agents.len());
        scan.scan_cursor = wake_read.latest_event_id;
        return Ok(true);
    }
    // The completion forwarder commits these durable events before it
    // enqueues the result mail (session/agent_delivery.rs
    // maybe_notify_parent_of_terminal_turn), so the events can win the
    // wake while the mail is still in flight. Returning now would wake
    // the caller into a request without the result and cost another
    // wait. Give in-flight mail one bounded window; if it arrives, end
    // as the mailbox wake that the fold above already expects and leave
    // these events for that fold. Otherwise return them unchanged.
    if open.before_delivery(is_completion_only(
        store, wake_read, hydrated_assignments, &consumer.agent_path,
        CompletionMail::InFlight,
    ), cursor).await?
    {
        tokio::select! {
            biased;
            _ = open.cancellation_token.cancelled() => {
                scan.record_drained_pages(open.turn);
                return Err(wait_cancelled().into());
            }
            outcome = open.input.next() => {
                scan.record_drained_pages(open.turn);
                return Err(open.input_only(outcome, cursor));
            }
            _ = wait_until_deadline(open.deadline) => return Err(open.timed_out(cursor)),
            _ = tokio::time::sleep(COMPLETION_MAIL_GRACE) => {}
        }
    }
    Ok(false)
}

/// Admission is lifecycle bookkeeping rather than progress
/// (`ObservationKind::is_meaningful_progress`).
/// A page that lost events to retention still carries a deliverable signal.
fn is_admission_only(wake_read: &WakeRead) -> bool {
    wake_read.lost_to_retention_count == 0
        && !wake_read.updated_agents.is_empty()
        && wake_read
            .updated_agents
            .iter()
            .all(|event| event.reason == ObservationKind::Accepted)
}

/// Bounded window for result mail whose completion events already committed.
const COMPLETION_MAIL_GRACE: Duration = Duration::from_millis(1_000);

enum CompletionMail {
    /// Every completion's result mail already reached this consumer.
    Delivered,
    /// At least one is in flight; the rest were delivered here.
    InFlight,
}

/// Only admission and completion bookkeeping can be folded or given a
/// mail grace period. Keep separate observations across the caller's input
/// and deadline checkpoints: delivery can change between the two passes.
async fn is_completion_only(
    store: &LocalAgentTaskStore,
    wake_read: &WakeRead,
    hydrated: &HydratedAssignments,
    consuming_agent_path: &str,
    expected: CompletionMail,
) -> bool {
    if wake_read.lost_to_retention_count != 0 || wake_read.updated_agents.is_empty() {
        return false;
    }
    let is_child = |path: &str| agent_parent(path) == Some(consuming_agent_path);
    let mut checked = HashSet::new();
    let mut any_in_flight = false;
    for event in &wake_read.updated_agents {
        match event.reason {
            ObservationKind::Accepted => continue,
            ObservationKind::HostCompletion
            | ObservationKind::Completed
            | ObservationKind::ReceiptSealed => {}
            _ => return false,
        }
        let Some(task) = hydrated.tasks.get(&event.assignment_id) else {
            return false;
        };
        if task.current_attempt.attempt_id == event.attempt_id
            && (!task.current_attempt.state.is_terminal()
                || has_pending_required_gates(task)
                || task.workspace_status.next_required_action.is_some())
        {
            return false;
        }
        if !checked.insert(event.attempt_id) {
            continue;
        }
        if matches!(expected, CompletionMail::InFlight) {
            match store.undelivered_terminal_outcome_agent_path(event.attempt_id).await {
                Ok(Some(agent_path)) if is_child(&agent_path) => {
                    any_in_flight = true;
                    continue;
                }
                Ok(None) => {}
                _ => return false,
            }
        }
        if !matches!(
            store.delivered_terminal_outcome_agent_path(event.attempt_id).await,
            Ok(Some(agent_path)) if is_child(&agent_path)
        ) {
            return false;
        }
    }
    match expected {
        CompletionMail::Delivered => !checked.is_empty(),
        CompletionMail::InFlight => any_in_flight,
    }
}
