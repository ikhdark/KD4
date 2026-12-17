use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use codex_code_mode_protocol::host::RequestId;
use codex_code_mode_protocol::host::SessionId;
use codex_code_mode_protocol::host::WireCellId;
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::ExecuteClaims;
use super::types::CancellableRequest;
use super::types::DeferredWait;
use super::types::DriverEvent;
use super::types::InitialResponse;
use super::types::PendingRequest;
use super::types::RemoteSession;
use super::types::UnclaimedExecute;

pub(super) enum CancellationAction {
    Send(RequestId),
    DropWait(DeferredWait),
    Terminate {
        request_id: RequestId,
        execute: UnclaimedExecute,
    },
}

struct ControlDeadline {
    at: tokio::time::Instant,
    budget: std::time::Duration,
    extensions: u32,
    // Backend stall observed since this window was armed at `armed_at`; a
    // stall before it existed is not evidence for this window.
    armed_at: tokio::time::Instant,
    stalled: std::time::Duration,
}

#[derive(Clone, Copy)]
enum AbandonedShutdownState {
    InFlight(RequestId),
    Backoff,
}

struct AbandonedShutdown {
    session: RemoteSession,
    delay: Duration,
    state: AbandonedShutdownState,
}

pub(super) enum AbandonedControl {
    Shutdown(RemoteSession, Duration),
    Terminate(RemoteSession, WireCellId),
}

#[derive(Clone, Eq, Hash, PartialEq)]
struct WaitKey {
    session_id: SessionId,
    generation: u64,
    cell_id: WireCellId,
}

impl WaitKey {
    fn new(session: &RemoteSession, cell_id: &WireCellId) -> Self {
        Self {
            session_id: session.id.clone(),
            generation: session.generation,
            cell_id: cell_id.clone(),
        }
    }
}

struct TrackedDeferredWait {
    wait: DeferredWait,
    _cancellation: CancellableRequest,
}

pub(super) struct RequestTracker {
    pending: HashMap<RequestId, PendingRequest>,
    // Each late abandoned open owns one close observation, either on the
    // wire under a control deadline or waiting to retry its exact generation.
    abandoned_shutdowns: HashMap<SessionId, AbandonedShutdown>,
    shutdown_retries: BTreeSet<(Instant, SessionId)>,
    abandoned_terminations: BTreeMap<Instant, VecDeque<(RemoteSession, WireCellId)>>,
    abandoned_termination_count: usize,
    control_deadlines: HashMap<RequestId, ControlDeadline>,
    unclaimed_executes: HashMap<RequestId, UnclaimedExecute>,
    claim_only: usize,
    execute_claims: Arc<ExecuteClaims>,
    initial_responses: HashMap<RequestId, InitialResponse>,
    pending_waits: HashMap<WaitKey, HashSet<RequestId>>,
    deferred_waits: HashMap<WaitKey, BTreeMap<RequestId, TrackedDeferredWait>>,
    deferred_keys: HashMap<RequestId, WaitKey>,
    next_request_id: i64,
}

impl RequestTracker {
    pub(super) fn new(execute_claims: Arc<ExecuteClaims>) -> Self {
        Self {
            pending: HashMap::new(),
            abandoned_shutdowns: HashMap::new(),
            shutdown_retries: BTreeSet::new(),
            abandoned_terminations: BTreeMap::new(),
            abandoned_termination_count: 0,
            control_deadlines: HashMap::new(),
            unclaimed_executes: HashMap::new(),
            claim_only: 0,
            execute_claims,
            initial_responses: HashMap::new(),
            pending_waits: HashMap::new(),
            deferred_waits: HashMap::new(),
            deferred_keys: HashMap::new(),
            next_request_id: 1,
        }
    }

    pub(super) fn contains_pending_open(&self, session: &RemoteSession) -> bool {
        self.pending.values().any(|pending| {
            matches!(
                pending,
                PendingRequest::OpenSession {
                    session: pending_session,
                    ..
                } if pending_session.id == session.id
            )
        })
    }

    pub(super) fn allocate_id(&mut self) -> Result<RequestId, String> {
        let id = self.next_request_id;
        self.next_request_id = self
            .next_request_id
            .checked_add(1)
            .ok_or_else(|| "code-mode host request ID space exhausted".to_string())?;
        Ok(RequestId::new(id))
    }

    pub(super) fn insert_pending(
        &mut self,
        id: RequestId,
        pending: PendingRequest,
        event_tx: &mpsc::Sender<DriverEvent>,
    ) {
        assert!(
            !self.pending.contains_key(&id)
                && !self.initial_responses.contains_key(&id)
                && !self.unclaimed_executes.contains_key(&id),
            "cannot reuse a live code-mode request ID: {id:?}"
        );
        let timeout = match &pending {
            PendingRequest::Terminate { .. } => Some(super::super::TERMINATE_TIMEOUT),
            PendingRequest::ShutdownSession { .. } => Some(super::super::SHUTDOWN_SESSION_TIMEOUT),
            _ => None,
        };
        if let Some(timeout) = timeout {
            let armed_at = tokio::time::Instant::now();
            self.control_deadlines.insert(
                id,
                ControlDeadline {
                    at: armed_at + timeout,
                    budget: timeout,
                    extensions: 0,
                    armed_at,
                    stalled: std::time::Duration::ZERO,
                },
            );
        }
        if let PendingRequest::Wait { session, cell_id, .. } = &pending {
            self.pending_waits
                .entry(WaitKey::new(session, cell_id))
                .or_default()
                .insert(id);
        }
        let replaced = self.pending.insert(id, pending);
        debug_assert!(replaced.is_none());
        if let Some(cancellation) = self
            .pending
            .get_mut(&id)
            .and_then(PendingRequest::cancellation_mut)
        {
            cancellation.spawn_watcher(id, event_tx.clone());
        }
    }

    pub(super) fn remove_pending(&mut self, id: RequestId) -> Option<PendingRequest> {
        self.control_deadlines.remove(&id);
        let pending = self.pending.remove(&id)?;
        if let PendingRequest::Wait { session, cell_id, .. } = &pending {
            let key = WaitKey::new(session, cell_id);
            let Some(ids) = self.pending_waits.get_mut(&key) else {
                unreachable!("pending wait indexed");
            };
            ids.remove(&id);
            if ids.is_empty() {
                self.pending_waits.remove(&key);
            }
        }
        Some(pending)
    }

    pub(super) fn track_abandoned_shutdown(
        &mut self,
        id: RequestId,
        session: RemoteSession,
        delay: Duration,
    ) {
        let replaced = self.abandoned_shutdowns.insert(
            session.id.clone(),
            AbandonedShutdown {
                session,
                delay,
                state: AbandonedShutdownState::InFlight(id),
            },
        );
        debug_assert!(replaced.is_none());
    }

    pub(super) fn finish_abandoned_shutdown(
        &mut self,
        id: RequestId,
        session: &RemoteSession,
    ) -> Option<Duration> {
        let attempt = self.abandoned_shutdowns.get(&session.id)?;
        if attempt.session != *session
            || !matches!(attempt.state, AbandonedShutdownState::InFlight(active) if active == id)
        {
            return None;
        }
        self.abandoned_shutdowns
            .remove(&session.id)
            .map(|entry| entry.delay)
    }

    pub(super) fn schedule_abandoned_shutdown(
        &mut self,
        session: RemoteSession,
        delay: Duration,
        first: bool,
    ) {
        let due = if first { Instant::now() } else { Instant::now() + delay };
        self.shutdown_retries.insert((due, session.id.clone()));
        let replaced = self.abandoned_shutdowns.insert(
            session.id.clone(),
            AbandonedShutdown {
                session,
                delay: if first { delay } else { (delay * 2).min(Duration::from_secs(2)) },
                state: AbandonedShutdownState::Backoff,
            },
        );
        debug_assert!(replaced.is_none());
    }

    pub(super) fn schedule_abandoned_termination(
        &mut self,
        session: RemoteSession,
        cell_id: WireCellId,
        delay: Duration,
    ) {
        self.abandoned_terminations
            .entry(Instant::now() + delay)
            .or_default()
            .push_back((session, cell_id));
        self.abandoned_termination_count += 1;
    }

    pub(super) fn next_abandoned_control(&self) -> Option<Instant> {
        let close = self.shutdown_retries.first().map(|(due, _)| *due);
        let terminate = self.abandoned_terminations.first_key_value().map(|(due, _)| *due);
        close.into_iter().chain(terminate).min()
    }

    pub(super) fn take_due_abandoned_control(&mut self) -> Option<AbandonedControl> {
        let due = self.next_abandoned_control()?;
        if due > Instant::now() {
            return None;
        }
        if self.shutdown_retries.first().is_some_and(|(at, _)| *at == due) {
            let (_, id) = self.shutdown_retries.pop_first()?;
            let entry = self.abandoned_shutdowns.remove(&id)?;
            return Some(AbandonedControl::Shutdown(entry.session, entry.delay));
        }
        let entry = self.abandoned_terminations.get_mut(&due)?;
        let (session, cell_id) = entry.pop_front()?;
        if entry.is_empty() {
            self.abandoned_terminations.remove(&due);
        }
        self.abandoned_termination_count -= 1;
        Some(AbandonedControl::Terminate(session, cell_id))
    }

    pub(super) fn next_control_deadline(&self) -> Option<tokio::time::Instant> {
        self.control_deadlines.values().map(|deadline| deadline.at).min()
    }

    /// Charges a backend stall measured up to `now` to every armed control
    /// window, clipped to the part of it that window existed for.
    pub(super) fn note_control_stall(
        &mut self,
        stalled: std::time::Duration,
        now: tokio::time::Instant,
    ) {
        if stalled.is_zero() {
            return;
        }
        for deadline in self.control_deadlines.values_mut() {
            let charged = stalled.min(now.saturating_duration_since(deadline.armed_at));
            deadline.stalled = deadline.stalled.saturating_add(charged);
        }
    }

    /// Re-arms every control deadline expired at `now` for a full budget when
    /// its own window saw at least `BACKEND_STALL_EVIDENCE` of backend stall.
    /// Returns the largest re-armed stall (zero when none had expired, e.g.
    /// it was acknowledged meanwhile), or `None` when an expired window has no
    /// stall evidence or no re-arm left.
    pub(super) fn rearm_expired_control_deadlines(
        &mut self,
        now: tokio::time::Instant,
    ) -> Option<std::time::Duration> {
        let expired: Vec<&mut ControlDeadline> = self
            .control_deadlines
            .values_mut()
            .filter(|deadline| deadline.at <= now)
            .collect();
        if expired.iter().any(|deadline| {
            deadline.stalled < super::super::BACKEND_STALL_EVIDENCE
                || deadline.extensions >= super::super::MAX_BACKEND_STALL_EXTENSIONS
        }) {
            return None;
        }
        let mut largest = std::time::Duration::ZERO;
        for deadline in expired {
            largest = largest.max(deadline.stalled);
            deadline.extensions += 1;
            deadline.stalled = std::time::Duration::ZERO;
            deadline.armed_at = now;
            deadline.at = now + deadline.budget;
        }
        Some(largest)
    }

    pub(super) fn insert_initial_response(&mut self, id: RequestId, response: InitialResponse) {
        assert!(
            !self.pending.contains_key(&id)
                && !self.initial_responses.contains_key(&id)
                && !self.unclaimed_executes.contains_key(&id),
            "cannot install a duplicate or premature initial response: {id:?}"
        );
        let replaced = self.initial_responses.insert(id, response);
        debug_assert!(replaced.is_none());
        // ExecutionStarted reserves this ID before sending the execute result
        // to the caller, which can claim it before the unclaimed row is inserted.
        self.execute_claims.register(id);
    }

    pub(super) fn remove_initial_response(&mut self, id: RequestId) -> Option<InitialResponse> {
        let response = self.initial_responses.remove(&id);
        if self.unclaimed_executes.contains_key(&id) {
            self.claim_only += usize::from(response.is_some());
        } else {
            self.execute_claims.retire(id);
        }
        response
    }

    pub(super) fn insert_unclaimed_execute(&mut self, id: RequestId, execute: UnclaimedExecute) {
        assert!(
            !self.pending.contains_key(&id)
                && self.initial_responses.contains_key(&id)
                && !self.unclaimed_executes.contains_key(&id),
            "cannot install a duplicate or premature execute result: {id:?}"
        );
        let replaced = self.unclaimed_executes.insert(id, execute);
        debug_assert!(replaced.is_none());
    }

    pub(super) fn claim_execute(&mut self, id: RequestId) {
        self.remove_unclaimed_execute(id);
    }

    fn remove_unclaimed_execute(&mut self, id: RequestId) -> Option<UnclaimedExecute> {
        let execute = self.unclaimed_executes.remove(&id)?;
        if !self.initial_responses.contains_key(&id) {
            self.claim_only -= 1;
        }
        Some(execute)
    }

    pub(super) fn mark_cancelled(&mut self, id: RequestId) -> Option<CancellationAction> {
        if let Some(cancellation) = self
            .pending
            .get_mut(&id)
            .and_then(PendingRequest::cancellation_mut)
        {
            return cancellation
                .mark_reported()
                .then_some(CancellationAction::Send(id));
        }
        if let Some(key) = self.deferred_keys.remove(&id) {
            let Some(waits) = self.deferred_waits.get_mut(&key) else {
                unreachable!("deferred wait indexed");
            };
            let Some(tracked) = waits.remove(&id) else {
                unreachable!("deferred wait exists");
            };
            if waits.is_empty() {
                self.deferred_waits.remove(&key);
            }
            return Some(CancellationAction::DropWait(tracked.wait));
        }
        let execute = self.unclaimed_executes.get_mut(&id)?;
        if !execute.cancellation.mark_reported() {
            return None;
        }
        self.execute_claims.retire(id);
        self.remove_unclaimed_execute(id)
            .map(|execute| CancellationAction::Terminate {
                request_id: id,
                execute,
            })
    }

    fn has_cancelled_wait_for_key(&self, key: &WaitKey) -> bool {
        self.pending_waits.get(key).is_some_and(|ids| {
            ids.iter().any(|id| {
                matches!(
                    self.pending.get(id),
                    Some(PendingRequest::Wait { cancellation, .. }) if cancellation.is_cancelled()
                )
            })
        })
    }

    pub(super) fn has_cancelled_wait(&self, session: &RemoteSession, cell_id: &WireCellId) -> bool {
        self.has_cancelled_wait_for_key(&WaitKey::new(session, cell_id))
    }

    pub(super) fn push_deferred_wait(
        &mut self,
        id: RequestId,
        wait: DeferredWait,
        event_tx: &mpsc::Sender<DriverEvent>,
    ) {
        let key = WaitKey::new(&wait.session, &wait.request.cell_id);
        let cancellation = CancellableRequest::new(wait.caller_cancellation.clone());
        cancellation.spawn_watcher(id, event_tx.clone());
        self.deferred_keys.insert(id, key.clone());
        self.deferred_waits.entry(key).or_default().insert(
            id,
            TrackedDeferredWait {
                wait,
                _cancellation: cancellation,
            },
        );
    }

    pub(super) fn pop_ready_deferred_wait(
        &mut self,
        session: &RemoteSession,
        cell_id: &WireCellId,
    ) -> Option<DeferredWait> {
        let key = WaitKey::new(session, cell_id);
        if !self.deferred_waits.contains_key(&key) || self.has_cancelled_wait_for_key(&key) {
            return None;
        }
        let waits = self.deferred_waits.get_mut(&key)?;
        let (id, tracked) = waits.pop_first()?;
        if waits.is_empty() {
            self.deferred_waits.remove(&key);
        }
        self.deferred_keys.remove(&id);
        Some(tracked.wait)
    }

    pub(super) fn remove_unclaimed_for_session(&mut self, session_id: &SessionId) {
        let initial = &self.initial_responses;
        let claim_only = &mut self.claim_only;
        let retired: Vec<_> = self
            .unclaimed_executes
            .extract_if(|_, execute| &execute.session.id == session_id)
            .map(|(id, _)| {
                *claim_only -= usize::from(!initial.contains_key(&id));
                id
            })
            .collect();
        if !retired.is_empty() {
            self.execute_claims.retire_many(retired);
        }
    }

    pub(super) fn control_count(&self) -> usize {
        self.control_deadlines.len()
    }

    pub(super) fn work_count(&self) -> usize {
        // A started execute can have both an initial response and a claim
        // outstanding. Count it once, until the last obligation is settled.
        self.pending.len() - self.control_count()
            + self.initial_responses.len()
            + self.deferred_keys.len()
            + self.claim_only
            + self.shutdown_retries.len()
            + self.abandoned_termination_count
    }

    pub(super) fn fail_all(&mut self, reason: &str) {
        self.execute_claims.close();
        self.control_deadlines.clear();
        self.abandoned_shutdowns.clear();
        self.shutdown_retries.clear();
        self.abandoned_terminations.clear();
        self.abandoned_termination_count = 0;
        for (_, pending) in self.pending.drain() {
            pending.fail(reason.to_string());
        }
        self.unclaimed_executes.clear();
        self.claim_only = 0;
        for (_, initial) in self.initial_responses.drain() {
            let _ = initial.response_tx.send(Err(reason.to_string()));
        }
        self.pending_waits.clear();
        self.deferred_keys.clear();
        for (_, waits) in self.deferred_waits.drain() {
            for tracked in waits.into_values() {
                let _ = tracked.wait.response_tx.send(Err(reason.to_string()));
            }
        }
    }
}
