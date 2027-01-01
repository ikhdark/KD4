//! Owns holding a direct turn/start until the turn before it has closed.

use std::panic::AssertUnwindSafe;
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use codex_protocol::ThreadId;
use futures::FutureExt;
use tokio::sync::oneshot;
use tracing::Instrument;

use super::DirectStart;
use super::TurnStartReason;
use super::admission::direct_turn_start_cancelled_error;
use super::uncertain_submission;
use super::super::TurnRequestProcessor;
use crate::request_processors::Arc;
use crate::request_processors::CancellationToken;
use crate::request_processors::ClientResponsePayload;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Result;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use crate::request_processors::thread_access::parse_thread_id_for_request;
use crate::request_processors::thread_list_state::WeakGateRegistry;

/// A short close answers in request order. After this, later requests for the
/// thread may run while the start keeps waiting.
pub(super) const ORDERED_CLOSE_WAIT: Duration = Duration::from_secs(5);
/// Only ends the wait of a turn that never closes.
const MAX_CLOSE_WAIT: Duration = Duration::from_secs(10 * 60);

const TURN_STILL_CLOSING: &str =
    "The last turn is still closing. Nothing was sent; try again in a moment.";
const SERVER_RESTARTING: &str =
    "KD4 is restarting. Nothing was sent; send it again in a moment.";

const EARLIER_MESSAGE_RUNNING: &str =
    "Your earlier message is already running. This one was not sent; send it again to add it.";

type CloseGate = tokio::sync::Mutex<()>;

/// Starts held per thread, in arrival order, and the signal that refuses them.
/// Nothing is acknowledged or recorded while a start is held, so a restart
/// leaves no trace of it and the same client ID can be sent again.
#[derive(Clone, Default)]
pub(in crate::request_processors) struct HeldTurnStarts {
    gates: Arc<StdMutex<WeakGateRegistry<ThreadId, CloseGate>>>,
    refused: CancellationToken,
}

/// How long a start may wait for the previous turn, and what ends the wait early.
pub(super) struct CloseWait {
    pub(super) limit: Duration,
    refused: CancellationToken,
}

impl CloseWait {
    pub(super) fn in_order() -> Self {
        Self { limit: ORDERED_CLOSE_WAIT, refused: CancellationToken::new() }
    }

    /// Resolves with the error to report once held starts must not run any more.
    pub(super) async fn refused(&self) -> JSONRPCErrorError {
        self.refused.cancelled().await;
        not_sent(SERVER_RESTARTING, None)
    }
}

pub(super) fn turn_still_closing(turn_id: &str) -> JSONRPCErrorError {
    not_sent(TURN_STILL_CLOSING, Some(turn_id))
}

fn not_sent(message: &str, turn_id: Option<&str>) -> JSONRPCErrorError {
    let mut error = internal_error(message);
    error.data = Some(serde_json::json!({
        "reason": TurnStartReason::TurnFinalizationPending,
        "turnId": turn_id,
        "detail": "the previous turn's terminal persistence is not confirmed; no new turn was started",
        "retryable": true,
    }));
    error
}

impl TurnRequestProcessor {
    /// Ends every held start with an answer that nothing was sent.
    pub(crate) fn refuse_held_turn_starts(&self) {
        self.held_turn_starts.refused.cancel();
    }

    /// The thread's gate when its last turn is closing or an earlier start is held.
    pub(super) async fn close_gate(&self, thread_id: &str) -> Option<Arc<CloseGate>> {
        let id = parse_thread_id_for_request(thread_id).ok()?;
        let thread = self.thread_manager.get_thread(id).await.ok()?;
        let gate = self.held_turn_starts.gates.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert_with(id, CloseGate::default);
        let closing = gate.try_lock().is_err()
            || thread.wait_for_turn_finalization(Duration::ZERO).await.is_err();
        closing.then_some(gate)
    }

    /// Runs the start once the earlier turn has closed, also if the client
    /// disconnects meanwhile. A retry of the same message finds its turn
    /// through the usual replay identities.
    pub(super) async fn start_after_close(
        &self,
        gate: Arc<CloseGate>,
        start: DirectStart,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let processor = self.clone();
        let request_id = start.request_id.clone();
        let thread_id = start.params.thread_id.clone();
        // Take a free gate here, so that a start from the next request queues behind it.
        let held = Arc::clone(&gate).try_lock_owned().ok();
        let (reply, mut answer) = oneshot::channel();
        self.background_tasks.spawn(
            async move {
                let result = AssertUnwindSafe(processor.run_held_start(gate, held, start))
                    .catch_unwind()
                    .await
                    .unwrap_or_else(|_| {
                        Err(uncertain_submission(internal_error("held turn/start panicked"), None))
                    });
                // The handler stopped waiting: its request is still registered, so answer here.
                if let Err(result) = reply.send(result) {
                    match result {
                        Ok(Some(response)) => {
                            processor.outgoing.send_response_as(request_id, response).await;
                        }
                        Ok(None) => {}
                        Err(error) => processor.outgoing.send_error(request_id, error).await,
                    }
                }
            }
            .in_current_span(),
        );
        let settled = match tokio::time::timeout(ORDERED_CLOSE_WAIT, &mut answer).await {
            Ok(settled) => settled.ok(),
            Err(_) => {
                // A result sent before the close is still this handler's to return.
                answer.close();
                match answer.try_recv() {
                    Ok(result) => Some(result),
                    Err(_) => {
                        tracing::info!(target: "codex_task_observation", %thread_id,
                            "turn/start is held until the previous turn closes");
                        return Ok(None);
                    }
                }
            }
        };
        settled.unwrap_or_else(|| {
            Err(uncertain_submission(internal_error("held turn/start was dropped"), None))
        })
    }

    async fn run_held_start(
        &self,
        gate: Arc<CloseGate>,
        held: Option<tokio::sync::OwnedMutexGuard<()>>,
        start: DirectStart,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let wait = CloseWait { limit: MAX_CLOSE_WAIT, refused: self.held_turn_starts.refused.clone() };
        let _turn = match held {
            Some(turn) => turn,
            None => {
                let revoked = start.cancellation.clone().unwrap_or_default();
                tokio::select! {
                    biased;
                    _ = start.direct_start.pending.cancelled() => {
                        return Err(direct_turn_start_cancelled_error());
                    }
                    _ = revoked.cancelled() => {
                        return Err(invalid_request(super::TURN_START_CANCELLED));
                    }
                    error = wait.refused() => return Err(error),
                    turn = gate.lock_owned() => turn,
                }
            }
        };
        // Only a start held before this one can own the turn that follows the close.
        self.run_direct_start(start, wait).await.map_err(|mut error| {
            let active = serde_json::json!(TurnStartReason::ActiveTurnInProgress);
            if error.data.as_ref().is_some_and(|data| data["reason"] == active) {
                error.message = EARLIER_MESSAGE_RUNNING.to_string();
            }
            error
        })
    }
}