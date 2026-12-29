//! Owns which durable events do not end an ordinary wait.

use std::collections::HashSet;
use std::sync::Arc;

use codex_agent_task_store::AttemptState;
use codex_agent_task_store::LocalAgentTaskStore;
use codex_agent_task_store::ObservationKind;
use codex_agent_task_store::WakeRead;

use crate::agent::AgentControl;
use crate::agent::control::agent_parent;

use super::WAIT_TRACE_TARGET;
use super::activity::WaitOutcome;
use super::authority::HydratedAssignments;
use super::consumer::WaitConsumer;
use super::cursor::ProgressScan;
use super::mailbox::wait_for_mailbox;
use super::open_wait::EndedWait;
use super::open_wait::OpenWait;
use super::progress::Progress;
use super::progress_metrics::record_folded;
use super::result_mail::RESULT_MAIL_GRACE;
use super::result_mail::result_mail_pending;

/// Returns whether every event was folded, so the wait goes on from the
/// advanced scan cursor.
pub(super) async fn fold_known_events(
    open: &mut OpenWait<'_>,
    consumer: &WaitConsumer<'_>,
    store: &Arc<LocalAgentTaskStore>,
    scan: &mut ProgressScan,
    progress: &mut Progress,
) -> Result<bool, EndedWait> {
    let cursor = scan.cursor;
    let Progress { outcome, wake_read, hydrated_assignments, .. } = progress;
    if *outcome != WaitOutcome::DurableActivity || !hydrated_assignments.failures.is_empty() {
        return Ok(false);
    }
    // An ordinary wait is a notification path, not a replay. A
    // caller can have read an exact report without advancing this
    // cursor, including in a different process before reconnect.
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
    if is_admission_only(wake_read) {
        scan.scan_cursor = wake_read.latest_event_id;
        return Ok(true);
    }
    let control = &open.session.services.agent_control;
    // Once the child's result mail has won a wake, these durable
    // completion events would end the next wait at once with nothing
    // new. Fold them the same way.
    if open.before_delivery(is_completion_only(
        control, store, wake_read, hydrated_assignments, &consumer.agent_path,
        CompletionMail::Delivered,
    ), cursor).await?
    {
        record_folded(consumer.coordinator, open.turn, wake_read, hydrated_assignments, None);
        scan.scan_cursor = wake_read.latest_event_id;
        return Ok(true);
    }
    // The child seals its receipt, and the completion forwarder commits
    // more durable events, before the result mail is queued
    // (session/agent_delivery.rs maybe_notify_parent_of_terminal_turn), so
    // the events can win the wake while the mail is still in flight.
    // Returning now would wake the caller into a request without the result
    // and cost another wait. Give in-flight mail one bounded window; if it
    // arrives, end as the mailbox wake that the fold above already expects
    // and leave these events for that fold. Otherwise return them unchanged.
    if open.before_delivery(is_completion_only(
        control, store, wake_read, hydrated_assignments, &consumer.agent_path,
        CompletionMail::InFlight,
    ), cursor).await?
    {
        tokio::select! {
            biased;
            end = wait_for_mailbox(open, cursor) => {
                scan.record_drained_pages(open.turn);
                return Err(end);
            }
            _ = tokio::time::sleep(RESULT_MAIL_GRACE) => {}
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
    control: &AgentControl,
    store: &LocalAgentTaskStore,
    wake_read: &WakeRead,
    hydrated: &HydratedAssignments,
    consuming_agent_path: &str,
    expected: CompletionMail,
) -> bool {
    if wake_read.lost_to_retention_count != 0 || wake_read.updated_agents.is_empty() {
        return false;
    }
    let in_flight = matches!(expected, CompletionMail::InFlight);
    let mut checked = HashSet::new();
    let mut any_in_flight = false;
    for event in &wake_read.updated_agents {
        match event.reason {
            ObservationKind::Accepted => continue,
            ObservationKind::HostCompletion
            | ObservationKind::Completed
            | ObservationKind::ReceiptSealed => {}
            // The mail names the blocker or failure. Without mail to come the
            // caller needs the event itself.
            ObservationKind::NeedsMain | ObservationKind::Violated if in_flight => {}
            _ => return false,
        }
        let Some(task) = hydrated.tasks.get(&event.assignment_id) else {
            return false;
        };
        // A failed turn can end before its attempt is sealed. The mail follows both.
        let state = task.current_attempt.state;
        if task.current_attempt.attempt_id == event.attempt_id
            && (!(state.is_terminal() || in_flight)
                || (task.workspace_status.next_required_action.is_some()
                    && !(in_flight && state == AttemptState::NeedsMain)))
        {
            return false;
        }
        if !checked.insert(event.attempt_id) {
            continue;
        }
        if in_flight
            && result_mail_pending(
                control, consuming_agent_path, event.assignment_id, event.attempt_id, state.is_terminal(),
            ).await
        {
            any_in_flight = true;
            continue;
        }
        if !matches!(
            store.delivered_terminal_outcome_agent_path(event.attempt_id).await,
            Ok(Some(agent_path)) if agent_parent(&agent_path) == Some(consuming_agent_path)
        ) {
            return false;
        }
    }
    match expected {
        CompletionMail::Delivered => !checked.is_empty(),
        CompletionMail::InFlight => any_in_flight,
    }
}
