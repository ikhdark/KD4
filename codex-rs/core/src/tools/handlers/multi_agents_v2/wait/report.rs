//! Owns the result an ordinary wait builds from the progress it found.

use codex_agent_task_store::AttemptState;
use serde_json::json;

use crate::FunctionCallError;

use super::activity::WaitOutcome;
use super::authority::authoritative_wait_signal;
use super::authority::authoritative_wait_states;
use super::authority::wait_owner_is_settled;
use super::consumer::WaitConsumer;
use super::continuation::continuation_receipt;
use super::cursor::ProgressScan;
use super::deltas::assignment_deltas;
use super::deltas::unavailable_descendant_deltas;
use super::open_wait::EndedWait;
use super::open_wait::OpenWait;
use super::owner_state::current_owner_assignments;
use super::progress::Progress;
use super::result::DeltaReceiver;
use super::result::DurableReceiptObservation;
use super::result::SETTLED_OWNER_MESSAGE;
use super::result::WaitAgentResult;
use super::result::WaitDelta;
use super::result::durable_receipt_pointer;
use super::result::record_delivered_wait;

const NEEDS_MAIN_MESSAGE: &str = concat!(
    "Owned agent work is blocked on main intervention, not accepted. ",
    "In typed_deltas, use receipt.result_recovery on each state=needs_main row to read that exact attempt. ",
    "If projected, recover /typed_deltas from the retained result. ",
    "Resolve or report the blocker; do not wait again on the unchanged state.",
);

pub(super) async fn report_progress(
    open: &mut OpenWait<'_>,
    consumer: &WaitConsumer<'_>,
    scan: &ProgressScan,
    progress: &Progress,
) -> Result<WaitAgentResult, EndedWait> {
    let cursor = scan.cursor;
    let coordinator = consumer.coordinator;
    let Progress { outcome, wake_read, .. } = progress;
    scan.record_drained_pages(open.turn);
    open.stop_for_input(cursor).await?;
    let owner_assignments = current_owner_assignments(open, consumer, progress, cursor).await?;
    let owner_states = authoritative_wait_states(&owner_assignments).ok_or_else(|| {
        FunctionCallError::RespondToModel(
            "wait_agent could not bind its authoritative wait to exact task revisions"
                .to_string(),
        )
    })?;
    let mut typed_deltas = assignment_deltas(coordinator, open.turn, progress, &owner_assignments)?;
    let unresolved_descendants = coordinator.unavailable_descendants();
    typed_deltas.extend(unavailable_descendant_deltas(&unresolved_descendants));
    let settled = wait_owner_is_settled(&owner_assignments);
    let mut needs_main = false;
    if settled {
        for (assignment_id, task) in &owner_assignments.tasks {
            let attempt = &task.current_attempt;
            if attempt.state != AttemptState::NeedsMain {
                continue;
            }
            needs_main = true;
            // A settled observation need not have a new event. Bind the
            // recovery route to the authoritative snapshot, not a wake row.
            let action = &task.workspace_status.next_required_action;
            let mut delta = json!({
                "state": attempt.state,
                "assignment_id": assignment_id,
                "attempt_id": attempt.attempt_id,
                "receipt": durable_receipt_pointer(
                    *assignment_id,
                    DurableReceiptObservation::Current {
                        attempt_id: attempt.attempt_id,
                        state: attempt.state,
                        available: task.receipt.is_some(),
                    },
                ),
                "next_required_action": action,
            });
            if let Some(recovery) = super::super::task::current_action_recovery(task) {
                delta["current_task_recovery"] = recovery;
            }
            typed_deltas.push(WaitDelta::new(delta, Some(DeltaReceiver::Assignment(*assignment_id))));
        }
    }
    let mut result = WaitAgentResult::from_outcome(
        *outcome,
        wake_read
            .latest_event_id
            .map(|event_id| event_id.to_string()),
        typed_deltas,
        wake_read.truncated_count,
        open.nudged_assignment_ids.clone(),
    );
    if needs_main {
        if *outcome == WaitOutcome::MaintenanceActivity && result.nudged_assignment_ids.is_empty() {
            result.message = NEEDS_MAIN_MESSAGE.into();
        } else {
            result.message.push(' ');
            result.message.push_str(NEEDS_MAIN_MESSAGE);
        }
    } else if *outcome == WaitOutcome::MaintenanceActivity
        && result.nudged_assignment_ids.is_empty()
        && result.typed_deltas.is_empty()
        && settled
    {
        result.message = SETTLED_OWNER_MESSAGE.to_string();
    }
    result.append_fold_notes(open.folded_admission_events, open.folded_completion_events);
    result.authoritative_wait_signal = unresolved_descendants.is_empty().then(|| authoritative_wait_signal(
        consumer.root_session_id.as_deref(),
        &consumer.agent_path,
        &owner_states,
        Some(&result.message),
    )).flatten();
    continuation_receipt(
        &consumer.root_session_id,
        &consumer.agent_path,
        scan.drained_event_pages,
        &mut result,
    );
    open.checkpoint(cursor)?;
    if open.deadline.is_none() {
        record_delivered_wait(open.turn, *outcome, open.wait_started);
    }
    Ok(result)
}
