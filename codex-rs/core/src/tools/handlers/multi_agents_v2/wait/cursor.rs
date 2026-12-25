//! Owns where an ordinary wait starts reading and how far it has read.

use codex_agent_task_store::WakeEventId;

use crate::session::turn_context::TurnContext;

use super::super::task_store_errors::task_store_context_error;
use super::consumer::WaitConsumer;
use super::open_wait::EndedWait;
use super::open_wait::OpenWait;
use super::result::decode_previous_delivery;

/// Admission is not progress. Admission-only pages advance the scan
/// cursor without ending the wait; `cursor` stays the input-only report
/// and the compare-and-swap expectation until a result is delivered.
pub(super) struct ProgressScan {
    pub(super) cursor: Option<WakeEventId>,
    pub(super) scan_cursor: Option<WakeEventId>,
    pub(super) drained_event_pages: u32,
}

impl ProgressScan {
    pub(super) fn starting_at(cursor: Option<WakeEventId>) -> Self {
        Self {
            cursor,
            scan_cursor: cursor,
            drained_event_pages: 0,
        }
    }

    pub(super) fn record_drained_pages(&self, turn: &TurnContext) {
        turn.turn_timing_state
            .record_internally_drained_waits(self.drained_event_pages);
    }
}

/// An explicit cursor is the caller's own; otherwise use the durable automatic one.
pub(super) async fn acquire_cursor(
    open: &mut OpenWait<'_>,
    consumer: &WaitConsumer<'_>,
    explicit_cursor: bool,
    parsed_cursor: Option<WakeEventId>,
) -> Result<Option<WakeEventId>, EndedWait> {
    match (explicit_cursor, consumer.store.as_ref(), consumer.root_session_id.as_deref()) {
        (false, Some(store), Some(root_session_id)) => {
            let acquisition_error = |error| task_store_context_error(
                "wait_agent",
                "wait_agent could not initialize its automatic cursor",
                error,
            );
            let prepared = open.before_delivery(store.prepare_automatic_wake_cursor(
                root_session_id.to_string(), consumer.agent_path.clone(),
            ), parsed_cursor).await?.map_err(acquisition_error)?;
            let (cursor, previous_delivery) = prepared.commit().await.map_err(acquisition_error)?;
            open.previous_delivery = decode_previous_delivery(previous_delivery)?;
            open.checkpoint(cursor)?;
            Ok(cursor)
        }
        _ => Ok(parsed_cursor),
    }
}
