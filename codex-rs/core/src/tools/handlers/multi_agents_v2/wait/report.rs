//! Owns the result an ordinary wait builds from the progress it found.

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
use super::result::SETTLED_OWNER_MESSAGE;
use super::result::WaitAgentResult;
use super::result::record_delivered_wait;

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
    let mut result = WaitAgentResult::from_outcome(
        *outcome,
        wake_read
            .latest_event_id
            .map(|event_id| event_id.to_string()),
        typed_deltas,
        wake_read.truncated_count,
        open.nudged_assignment_ids.clone(),
    );
    if *outcome == WaitOutcome::MaintenanceActivity
        && result.nudged_assignment_ids.is_empty()
        && result.typed_deltas.is_empty()
        && wait_owner_is_settled(&owner_assignments)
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
