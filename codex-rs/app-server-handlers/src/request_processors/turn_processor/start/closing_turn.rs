//! Owns how long a start waits for the turn before it, and in which order.

use std::sync::Mutex as StdMutex;
use std::time::Duration;

use codex_core::CodexThread;
use codex_protocol::ThreadId;
use tokio::time::Instant;

use super::DirectStart;
use super::TurnStartReason;
use super::admission::direct_turn_start_cancelled_error;
use super::super::TurnRequestProcessor;
use crate::request_processors::Arc;
use crate::request_processors::CancellationToken;
use crate::request_processors::ClientResponsePayload;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Result;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use crate::request_processors::late_answer::ORDERED_WAIT;
use crate::request_processors::late_answer::answer_in_order_or_later;
use crate::request_processors::thread_access::parse_thread_id_for_request;
use crate::request_processors::thread_list_state::WeakGateRegistry;

/// Only ends the wait for a turn that never closes.
pub(in crate::request_processors) const MAX_CLOSE_WAIT: Duration = Duration::from_secs(10 * 60);
/// A turn that takes no input, or is not installed yet, has no completion to await.
const PREDECESSOR_POLL: Duration = Duration::from_millis(50);

const TURN_STILL_CLOSING: &str =
    "The last turn is still closing. Nothing was sent; try again in a moment.";
const SERVER_RESTARTING: &str =
    "KD4 is restarting. Nothing was sent; send it again in a moment.";

type CloseGate = tokio::sync::Mutex<()>;

/// Starts held per thread, in arrival order, and the signal that refuses them.
/// Nothing is acknowledged or recorded while a start is held, so a restart
/// leaves no trace of it and the same client ID can be sent again.
#[derive(Clone, Default)]
pub(in crate::request_processors) struct HeldTurnStarts {
    gates: Arc<StdMutex<WeakGateRegistry<ThreadId, CloseGate>>>,
    refused: CancellationToken,
}

/// How long a start may wait for the turn before it, and what ends the wait early.
pub(super) struct CloseWait {
    deadline: Instant,
    /// Cancelled when the start begins to wait.
    waiting: CancellationToken,
    refused: CancellationToken,
}

impl CloseWait {
    /// A queued start holds its queue's lock. The queue waits before it takes the lock.
    pub(super) fn queued() -> Self {
        Self {
            deadline: Instant::now() + ORDERED_WAIT,
            waiting: CancellationToken::new(),
            refused: CancellationToken::new(),
        }
    }

    /// Resolves with the error to report once held starts must not run any more.
    pub(super) async fn refused(&self) -> JSONRPCErrorError {
        self.refused.cancelled().await;
        server_restarting()
    }

    /// Waits for a turn that is already finalizing and identifies it.
    pub(super) async fn finalized(&self, thread: &CodexThread) -> Result<Option<String>, JSONRPCErrorError> {
        if let Ok(finalized) = thread.wait_for_turn_finalization(Duration::ZERO).await {
            return Ok(finalized);
        }
        self.waiting.cancel();
        let limit = self.deadline.saturating_duration_since(Instant::now());
        thread.wait_for_turn_finalization(limit).await
            .map_err(|pending| turn_still_closing(&pending.turn_id))
    }

    /// One step of the wait for `turn_id`, which cannot take input now.
    pub(super) async fn pause(&self, turn_id: &str) -> Result<(), JSONRPCErrorError> {
        self.waiting.cancel();
        if Instant::now() >= self.deadline {
            return Err(turn_still_closing(turn_id));
        }
        tokio::time::sleep(PREDECESSOR_POLL).await;
        Ok(())
    }
}

pub(in crate::request_processors) fn server_restarting() -> JSONRPCErrorError {
    not_sent(SERVER_RESTARTING, None)
}

fn turn_still_closing(turn_id: &str) -> JSONRPCErrorError {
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

    /// Runs the start once the starts before it are through and the turn before
    /// it can take its input or has closed, also if the client disconnects
    /// meanwhile. A retry of the same message finds its turn through the usual
    /// replay identities.
    pub(super) async fn start_in_order(
        &self,
        start: DirectStart,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let id = parse_thread_id_for_request(&start.params.thread_id)?;
        let gate = self.held_turn_starts.gates.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert_with(id, CloseGate::default);
        // Take a free gate here, so that a start from the next request queues behind it.
        let held = Arc::clone(&gate).try_lock_owned().ok();
        let waiting = CancellationToken::new();
        let processor = self.clone();
        answer_in_order_or_later(
            &self.background_tasks,
            &self.outgoing,
            start.request_id.clone(),
            waiting.clone(),
            async move { processor.run_held_start(gate, held, start, waiting).await },
        )
        .await
    }

    async fn run_held_start(
        &self,
        gate: Arc<CloseGate>,
        held: Option<tokio::sync::OwnedMutexGuard<()>>,
        start: DirectStart,
        waiting: CancellationToken,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let refused = self.held_turn_starts.refused.clone();
        let _turn = match held {
            Some(turn) => turn,
            None => {
                waiting.cancel();
                let revoked = start.cancellation.clone().unwrap_or_default();
                tokio::select! {
                    biased;
                    _ = start.direct_start.pending.cancelled() => {
                        return Err(direct_turn_start_cancelled_error());
                    }
                    _ = revoked.cancelled() => {
                        return Err(invalid_request(super::TURN_START_CANCELLED));
                    }
                    _ = refused.cancelled() => return Err(server_restarting()),
                    turn = gate.lock_owned() => turn,
                }
            }
        };
        let close_wait = CloseWait { deadline: Instant::now() + MAX_CLOSE_WAIT, waiting, refused };
        self.run_direct_start(start, close_wait).await
    }
}
