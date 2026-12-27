//! Timings of model requests that run beside a turn's own requests.
//!
//! Turn timing follows one request at a time. A request that overlaps the turn
//! gets its own, so neither can bill, retry or close the other. The turn keeps
//! them: its finalizer settles whatever they still owe once every turn task has
//! stopped, however the turn ended.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

use super::Session;
use super::TurnContext;
use crate::turn_timing::TurnTimingState;

const DIAGNOSTIC: &str = "request_beside_turn";

#[derive(Default)]
struct RequestsBesideTurn(Mutex<Vec<Arc<TurnTimingState>>>);

impl TurnContext {
    /// The timing for one request that is about to run beside the turn.
    pub(crate) fn open_request_beside_turn(&self) -> Arc<TurnTimingState> {
        let timing = Arc::new(TurnTimingState::default());
        timing.mark_turn_started();
        self.extension_data
            .get_or_init(RequestsBesideTurn::default)
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Arc::clone(&timing));
        timing
    }

    /// Every timing that can hold model usage of this turn, its own first.
    pub(crate) fn request_timings(&self) -> Vec<Arc<TurnTimingState>> {
        let mut timings = vec![Arc::clone(&self.turn_timing_state)];
        if let Some(beside) = self.extension_data.get::<RequestsBesideTurn>() {
            timings.extend(
                beside
                    .0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                    .cloned(),
            );
        }
        timings
    }
}

impl Session {
    /// Settle a request beside the turn that ended by itself. A cancelled one is
    /// left to the turn's finalizer, because its receipt can still arrive.
    ///
    /// The receipt is saved here. The new total goes out with the turn's next
    /// publication: sent from here, an older total could be saved last.
    pub(crate) async fn settle_request_beside_turn(
        &self,
        turn_context: &TurnContext,
        timing: &TurnTimingState,
    ) {
        if self.settle_request_usage(turn_context, timing).await {
            self.persist_unpublished_sampling_receipts(timing).await;
        }
    }

    /// The turn's own timing never names these requests. Say what each one was,
    /// when it ran and how it ended, so that a reader charges neither its time
    /// nor its usage to the turn's neighbouring request.
    pub(crate) async fn record_requests_beside_turn(&self, turn_context: &TurnContext) {
        for timing in turn_context.request_timings().iter().skip(1) {
            for evidence in timing.request_evidence() {
                self.record_diagnostic(DIAGNOSTIC, serde_json::json!({
                    "turn_id": turn_context.sub_id, "evidence": evidence,
                })).await;
            }
        }
    }
}
