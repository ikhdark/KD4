use super::ThreadStateManager;
use codex_protocol::ThreadId;
use crate::outgoing_message::ConnectionRequestId;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::Weak;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

const MAX_TRACKED_IN_FLIGHT_TASKS: usize = 1_024;
// Bound a re-sent start's wait for the start it repeats to reach core.
const TURN_START_RESEND_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct InFlightTaskReference {
    pub(crate) thread_id: ThreadId,
    pub(crate) turn_id: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TurnStartClaim {
    Claimed,
    Cancelled,
    Replay(String),
    SubmissionConflict,
    IdenticalTask(InFlightTaskReference),
    ActiveTurn(InFlightTaskReference),
    CapacityExceeded,
}

pub(super) type DirectTurnStarts = Arc<StdMutex<HashMap<ConnectionRequestId, Arc<PendingDirectTurnStart>>>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DirectTurnStartPhase {
    Pending,
    Claimed,
    Cancelled,
    Retired,
}

/// Exact, pre-dispatch authority. Never shared with a thread or a different
/// generation of the same JSON-RPC ID. The decision mutex is never held across
/// an await; a successful cancellation and a dispatch claim exclude each other.
pub(crate) struct PendingDirectTurnStart {
    thread_id: ThreadId,
    phase: StdMutex<DirectTurnStartPhase>,
    cancelled: CancellationToken,
}

impl PendingDirectTurnStart {
    fn transition(&self, next: DirectTurnStartPhase) -> bool {
        let mut phase = self.phase.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if *phase != DirectTurnStartPhase::Pending {
            return false;
        }
        *phase = next;
        true
    }

    pub(crate) fn try_claim(&self) -> bool {
        self.transition(DirectTurnStartPhase::Claimed)
    }

    /// Resolves cancellation against a handler result that never claimed dispatch.
    pub(crate) fn finish_without_cancellation(&self) -> bool {
        let mut phase = self.phase.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if *phase == DirectTurnStartPhase::Pending {
            *phase = DirectTurnStartPhase::Retired;
        }
        *phase != DirectTurnStartPhase::Cancelled
    }

    pub(crate) async fn cancelled(&self) {
        self.cancelled.cancelled().await;
    }
}

/// Owned by the original admitted request from ingress through handler
/// settlement, including queue rejection and disconnect. No tombstones.
pub(crate) struct DirectTurnStartRegistration {
    starts: DirectTurnStarts,
    owner: ConnectionRequestId,
    pub(crate) pending: Arc<PendingDirectTurnStart>,
}

impl Drop for DirectTurnStartRegistration {
    fn drop(&mut self) {
        self.pending.finish_without_cancellation();
        let mut starts = self.starts.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if starts.get(&self.owner).is_some_and(|entry| Arc::ptr_eq(entry, &self.pending)) {
            starts.remove(&self.owner);
        }
    }
}

/// Bound at control ingress, not by looking up a potentially recycled ID
/// when the queued control request eventually runs.
pub(crate) struct DirectTurnStartCancellation(Weak<PendingDirectTurnStart>);

impl DirectTurnStartCancellation {
    pub(crate) fn cancel(&self) -> bool {
        let Some(target) = self.0.upgrade() else {
            return false;
        };
        if !target.transition(DirectTurnStartPhase::Cancelled) {
            return false;
        }
        target.cancelled.cancel();
        true
    }
}

/// A re-sent turn/start folds into the start it repeats only this long after
/// that start was answered. After that the same request is new input.
const TURN_START_RESEND_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);

/// Readiness of a claimed start, plus the retry fingerprint of direct starts.
/// Queued work has its own acceptance identity and never folds by fingerprint.
pub(super) struct InFlightTurnRequest {
    identity: Option<String>,
    turn_id: String,
    answered: watch::Sender<Option<std::time::Instant>>,
}

impl InFlightTurnRequest {
    fn repeated_by(&self, identity: &str) -> bool {
        self.identity.as_deref() == Some(identity)
            && self
                .answered
                .borrow()
                .is_none_or(|at| at.elapsed() <= TURN_START_RESEND_WINDOW)
    }
}

impl ThreadStateManager {
    pub(crate) fn register_direct_turn_start(
        &self,
        owner: ConnectionRequestId,
        thread_id: ThreadId,
    ) -> DirectTurnStartRegistration {
        let pending = Arc::new(PendingDirectTurnStart {
            thread_id,
            phase: StdMutex::new(DirectTurnStartPhase::Pending),
            cancelled: CancellationToken::new(),
        });
        let previous = self.direct_turn_starts.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(owner.clone(), Arc::clone(&pending));
        // The transport rejects simultaneous duplicate IDs. If the response
        // released the ID before the previous guard dropped, fence that entry.
        if let Some(previous) = previous {
            previous.transition(DirectTurnStartPhase::Retired);
        }
        DirectTurnStartRegistration {
            starts: Arc::clone(&self.direct_turn_starts),
            owner,
            pending,
        }
    }

    pub(crate) fn bind_direct_turn_start_cancellation(
        &self,
        owner: &ConnectionRequestId,
        thread_id: ThreadId,
    ) -> Option<DirectTurnStartCancellation> {
        let starts = self.direct_turn_starts.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let pending = starts.get(owner).filter(|pending| pending.thread_id == thread_id)?;
        Some(DirectTurnStartCancellation(Arc::downgrade(pending)))
    }

    pub(crate) async fn turn_start_cancellation(
        &self,
        thread_id: ThreadId,
    ) -> tokio_util::sync::CancellationToken {
        self.state.lock().await.turn_start_cancellation.entry(thread_id).or_default().clone()
    }

    pub(crate) async fn cancel_pending_turn_starts(&self, thread_id: ThreadId) -> Option<String> {
        let mut state = self.state.lock().await;
        let token = state.turn_start_cancellation.entry(thread_id).or_default();
        token.cancel();
        *token = tokio_util::sync::CancellationToken::new();
        state.in_flight_turn_starts.get(&thread_id).cloned()
    }

    pub(crate) async fn pending_turn_start_id(&self, thread_id: ThreadId) -> Option<String> {
        self.state.lock().await.in_flight_turn_starts.get(&thread_id).cloned()
    }

    pub(crate) async fn pending_client_submission(
        &self, thread_id: ThreadId, client_id: &str, fingerprint: &str,
    ) -> Result<Option<String>, ()> {
        let state = self.state.lock().await;
        match state.in_flight_client_submissions.get(&thread_id) {
            Some((id, hash, turn_id)) if id == client_id => {
                if hash == fingerprint { Ok(Some(turn_id.clone())) } else { Err(()) }
            }
            _ => Ok(None),
        }
    }

    /// The request identity and turn of this thread's in-flight direct start,
    /// while a re-send may still fold into it.
    pub(crate) async fn resendable_turn_start(&self, thread_id: ThreadId) -> Option<(String, String)> {
        let state = self.state.lock().await;
        let request = state.in_flight_turn_requests.get(&thread_id)?;
        let identity = request.identity.as_ref()?;
        request
            .repeated_by(identity)
            .then(|| (identity.clone(), request.turn_id.clone()))
    }

    /// Records that the start owning `turn_id` was answered; opens its re-send window.
    pub(crate) async fn turn_start_answered(&self, thread_id: ThreadId, turn_id: &str) {
        let state = self.state.lock().await;
        if let Some(request) = state.in_flight_turn_requests.get(&thread_id)
            && request.turn_id == turn_id
        {
            request.answered.send_if_modified(|at| {
                let first = at.is_none();
                if first {
                    *at = Some(std::time::Instant::now());
                }
                first
            });
        }
    }

    /// Waits until the start owning `turn_id` was answered or released, or the wait timed out.
    pub(crate) async fn wait_turn_start_answered(&self, thread_id: ThreadId, turn_id: &str) {
        let mut answered = {
            let state = self.state.lock().await;
            match state.in_flight_turn_requests.get(&thread_id) {
                Some(request) if request.turn_id == turn_id => request.answered.subscribe(),
                _ => return,
            }
        };
        let _ = tokio::time::timeout(
            TURN_START_RESEND_WAIT_TIMEOUT,
            answered.wait_for(Option::is_some),
        )
        .await;
    }

    pub(crate) async fn claim_turn_start(
        &self,
        fingerprint: Option<&str>,
        thread_id: ThreadId,
        turn_id: &str,
        client_submission: Option<(&str, &str)>,
        request_identity: Option<&str>,
        pending_direct: Option<&PendingDirectTurnStart>,
    ) -> TurnStartClaim {
        let mut state = self.state.lock().await;
        if pending_direct.is_some_and(|pending| !pending.try_claim()) {
            return TurnStartClaim::Cancelled;
        }
        if let Some((client_id, fingerprint)) = client_submission
            && let Some((id, hash, original)) = state.in_flight_client_submissions.get(&thread_id)
            && id == client_id
        {
            return if hash == fingerprint { TurnStartClaim::Replay(original.clone()) }
                else { TurnStartClaim::SubmissionConflict };
        }
        if let Some(identity) = request_identity
            && let Some(request) = state.in_flight_turn_requests.get(&thread_id)
            && request.repeated_by(identity)
        {
            return TurnStartClaim::Replay(request.turn_id.clone());
        }
        if let Some(existing) = fingerprint.and_then(|key| state.in_flight_tasks.get(key)) {
            return TurnStartClaim::IdenticalTask(existing.clone());
        }
        if let Some(existing_turn_id) = state.in_flight_turn_starts.get(&thread_id) {
            return TurnStartClaim::ActiveTurn(InFlightTaskReference {
                thread_id,
                turn_id: existing_turn_id.clone(),
            });
        }

        // This map is live correctness state. Evicting an active fingerprint
        // would admit the same task again while its original execution runs.
        if fingerprint.is_some() && state.in_flight_tasks.len() >= MAX_TRACKED_IN_FLIGHT_TASKS {
            return TurnStartClaim::CapacityExceeded;
        }

        state
            .in_flight_turn_starts
            .insert(thread_id, turn_id.to_string());
        if let Some((client_id, fingerprint)) = client_submission {
            state.in_flight_client_submissions.insert(thread_id,
                (client_id.to_owned(), fingerprint.to_owned(), turn_id.to_owned()));
        }
        state.in_flight_turn_requests.insert(thread_id, InFlightTurnRequest {
            identity: request_identity.map(str::to_owned),
            turn_id: turn_id.to_owned(),
            answered: watch::channel(None).0,
        });
        if let Some(fingerprint) = fingerprint {
            state.in_flight_tasks.insert(
                fingerprint.to_string(),
                InFlightTaskReference {
                    thread_id,
                    turn_id: turn_id.to_string(),
                },
            );
        }
        TurnStartClaim::Claimed
    }


    pub(crate) async fn release_turn_start(&self, thread_id: ThreadId, turn_id: &str) {
        let mut state = self.state.lock().await;
        state
            .in_flight_tasks
            .retain(|_, entry| entry.thread_id != thread_id || entry.turn_id.as_str() != turn_id);
        if state
            .in_flight_turn_starts
            .get(&thread_id)
            .is_some_and(|active_turn_id| active_turn_id == turn_id)
        {
            state.in_flight_turn_starts.remove(&thread_id);
            state.in_flight_client_submissions.remove(&thread_id);
            state.in_flight_turn_requests.remove(&thread_id);
        }
    }
}
