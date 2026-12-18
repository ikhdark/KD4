//! Client-side delegate task and closure lifecycle.
//!
//! Cancellation revokes the task's completion path before removing its active-call state. The
//! delegate gets a bounded cleanup grace, then its future is dropped so a non-cooperative callback
//! cannot leave an unbounded detached task behind.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::time::Instant;

use codex_code_mode_protocol::CancellationCause;
use codex_code_mode_protocol::CodeModeNestedToolCall;
use codex_code_mode_protocol::NestedCancellation;
use codex_code_mode_protocol::host::ClientToHost;
use codex_code_mode_protocol::host::DelegateRequest;
use codex_code_mode_protocol::host::DelegateRequestId;
use codex_code_mode_protocol::host::DelegateResponse;
use codex_code_mode_protocol::host::EncodedFrame;
use codex_code_mode_protocol::host::SessionId;
use codex_code_mode_protocol::host::WireCellId;
use codex_code_mode_protocol::host::WireResult;
use futures::FutureExt;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::ConnectionDriver;
use super::messages::DriverEvent;
use super::notify_cell_closed;
use super::session_registry::CellOwner;
use super::session_registry::DelegateTarget;
use super::session_registry::FailedSession;

const MAX_RECENT_DELEGATE_REQUEST_IDS: usize = 4096;
const DELEGATE_CANCELLATION_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

#[derive(Clone, Eq, Hash, PartialEq)]
struct CellKey {
    session_id: codex_code_mode_protocol::host::SessionId,
    cell_id: codex_code_mode_protocol::CellId,
}

impl CellKey {
    fn for_owner(owner: &CellOwner) -> Self {
        Self {
            session_id: owner.session_id.clone(),
            cell_id: owner.cell_id.clone(),
        }
    }
}

struct DelegateCall {
    cell: CellKey,
    cancellation: NestedCancellation,
    completion_stop: CancellationToken,
    pause_pending_at: Option<Instant>,
    pause_sent: bool,
}

impl DelegateCall {
    /// Revokes a call whose cause is not known locally.
    ///
    /// The host reports the cause on its own cancel message; a revoke driven
    /// by connection teardown here is the runtime stopping the call.
    fn revoke(&self) {
        self.revoke_with(None);
    }

    fn revoke_with(&self, cause: Option<CancellationCause>) {
        self.cancellation
            .cancel_with(cause.unwrap_or(CancellationCause::RuntimeShutdown));
        self.completion_stop.cancel();
    }
}

enum DelegateTask {
    InvokeTool(CodeModeNestedToolCall),
    Notify {
        call_id: String,
        cell_id: codex_code_mode_protocol::CellId,
        text: String,
    },
}

pub(super) struct DelegateEffects {
    pub(super) response: Option<(DelegateRequestId, Result<DelegateResponse, String>)>,
    pub(super) closed_cells: Vec<CellOwner>,
}

impl DelegateEffects {
    fn empty() -> Self {
        Self {
            response: None,
            closed_cells: Vec::new(),
        }
    }
}

pub(super) struct DelegateRuntime {
    calls: HashMap<DelegateRequestId, DelegateCall>,
    calls_by_cell: HashMap<CellKey, HashSet<DelegateRequestId>>,
    pending_pauses: BTreeMap<(Instant, DelegateRequestId), bool>,
    seen_requests: HashSet<DelegateRequestId>,
    request_order: VecDeque<DelegateRequestId>,
    event_tx: mpsc::Sender<DriverEvent>,
}

impl DelegateRuntime {
    pub(super) fn new(event_tx: mpsc::Sender<DriverEvent>) -> Self {
        Self {
            calls: HashMap::new(),
            calls_by_cell: HashMap::new(),
            pending_pauses: BTreeMap::new(),
            seen_requests: HashSet::new(),
            request_order: VecDeque::new(),
            event_tx,
        }
    }

    pub(super) fn start(
        &mut self,
        id: DelegateRequestId,
        target: DelegateTarget,
        request: DelegateRequest,
        timeout_pause: bool,
    ) -> Result<(), String> {
        if self.calls.contains_key(&id) || self.seen_requests.contains(&id) {
            return Err(format!("duplicate code-mode delegate request ID {id:?}"));
        }
        self.remember_request(id);
        let cancellation = NestedCancellation::new(CancellationToken::new());
        let task_request = match request {
            DelegateRequest::InvokeTool { invocation } => {
                let mut invocation: CodeModeNestedToolCall = invocation.into();
                invocation.cell_id = target.cell_id.clone();
                DelegateTask::InvokeTool(invocation)
            }
            DelegateRequest::Notify {
                call_id,
                cell_id: _,
                text,
            } => DelegateTask::Notify {
                call_id,
                cell_id: target.cell_id.clone(),
                text,
            },
        };
        let delegate = target.delegate;
        let task_cancellation = cancellation.clone();
        let teardown_cancellation = cancellation.clone();
        let mut pause_state = cancellation.subscribe_timeout_pause();
        let completion_stop = CancellationToken::new();
        let cell = CellKey {
            session_id: target.session_id,
            cell_id: target.cell_id,
        };
        self.calls_by_cell.entry(cell.clone()).or_default().insert(id);
        self.calls.insert(
            id,
            DelegateCall {
                cell,
                cancellation,
                completion_stop: completion_stop.clone(),
                pause_pending_at: None,
                pause_sent: false,
            },
        );
        let event_tx = self.event_tx.clone();
        // Keep execution, panic conversion, and completion delivery in one
        // owner task so a finished child does not wait on a second join/wakeup.
        tokio::spawn(async move {
            let started = std::sync::atomic::AtomicBool::new(false);
            let started_ref = &started;
            let delegate_future = async move {
                started_ref.store(true, std::sync::atomic::Ordering::Relaxed);
                match task_request {
                    DelegateTask::InvokeTool(invocation) => delegate
                        .invoke_tool(invocation, task_cancellation)
                        .await
                        .map(|result| DelegateResponse::ToolResult { result }),
                    DelegateTask::Notify {
                        call_id,
                        cell_id,
                        text,
                    } => delegate
                        .notify(call_id, cell_id, text, task_cancellation.token().clone())
                        .await
                        .map(|()| DelegateResponse::NotificationDelivered {}),
                }
            };
            let delegate_future = AssertUnwindSafe(delegate_future).catch_unwind();
            tokio::pin!(delegate_future);
            let result = loop {
                tokio::select! {
                    biased;
                    _ = completion_stop.cancelled() => break None,
                    changed = pause_state.changed(), if timeout_pause => {
                        if changed.is_err() {
                            break None;
                        }
                        let paused = pause_state.borrow_and_update().is_paused();
                        let delivered = tokio::select! {
                            biased;
                            _ = completion_stop.cancelled() => false,
                            sent = event_tx.send(DriverEvent::DelegateTimeoutPause { id, paused }) => sent.is_ok(),
                        };
                        if !delivered {
                            break None;
                        }
                    }
                    result = &mut delegate_future => break Some(match result {
                        Ok(result) => result,
                        Err(_) => Err("code-mode delegate task failed: task panicked".to_string()),
                    }),
                }
            };
            let Some(result) = result else {
                // Cancellation stops notification delivery immediately, even
                // when the event channel is full. All exits while the delegate
                // is still running share the same bounded cleanup phase.
                if started.load(std::sync::atomic::Ordering::Relaxed) {
                    teardown_cancellation.cancel_with(CancellationCause::RuntimeShutdown);
                    if tokio::time::timeout(DELEGATE_CANCELLATION_GRACE, &mut delegate_future)
                        .await
                        .is_err()
                    {
                        tracing::warn!(
                            request_id = ?id,
                            grace_ms = DELEGATE_CANCELLATION_GRACE.as_millis(),
                            "code-mode delegate cleanup exceeded cancellation grace"
                        );
                    }
                }
                return;
            };
            tokio::select! {
                biased;
                _ = completion_stop.cancelled() => {}
                _ = event_tx.send(DriverEvent::DelegateCompleted { id, result }) => {}
            }
        });
        Ok(())
    }

    /// Cancels a call because the host said so, carrying the host's own reason
    /// when it supplied one.
    pub(super) fn cancel(&mut self, id: DelegateRequestId, cause: Option<CancellationCause>) {
        if let Some(call) = self.remove_call(id) {
            call.revoke_with(cause);
        }
    }

    pub(super) fn complete(
        &mut self,
        id: DelegateRequestId,
        result: Result<DelegateResponse, String>,
    ) -> DelegateEffects {
        if self.remove_call(id).is_none() {
            return DelegateEffects::empty();
        }
        let mut effects = DelegateEffects::empty();
        effects.response = Some((id, result));
        effects
    }

    fn revoke_cell(&mut self, owner: &CellOwner) {
        let key = CellKey::for_owner(owner);
        if let Some(ids) = self.calls_by_cell.remove(&key) {
            for id in ids {
                if let Some(call) = self.remove_call(id) {
                    call.revoke();
                }
            }
        }
    }

    pub(super) fn close_cell(&mut self, owner: CellOwner) -> DelegateEffects {
        self.revoke_cell(&owner);
        DelegateEffects {
            response: None,
            closed_cells: vec![owner],
        }
    }

    pub(super) fn close_cells(&mut self, owners: Vec<CellOwner>) -> DelegateEffects {
        for owner in &owners {
            self.revoke_cell(owner);
        }
        DelegateEffects {
            response: None,
            closed_cells: owners,
        }
    }

    pub(super) fn fail_all(&mut self, failed_sessions: Vec<FailedSession>) {
        self.calls_by_cell.clear();
        self.pending_pauses.clear();
        for (_, call) in self.calls.drain() {
            call.revoke();
        }
        for session in failed_sessions {
            session.cleanup.fail(session.cells);
        }
    }

    fn remove_call(&mut self, id: DelegateRequestId) -> Option<DelegateCall> {
        let call = self.calls.remove(&id)?;
        if let Some(ids) = self.calls_by_cell.get_mut(&call.cell) {
            ids.remove(&id);
            if ids.is_empty() {
                self.calls_by_cell.remove(&call.cell);
            }
        }
        if let Some(at) = call.pause_pending_at {
            self.pending_pauses.remove(&(at, id));
        }
        Some(call)
    }

    fn update_pause(&mut self, id: DelegateRequestId, paused: bool) {
        let Some(call) = self.calls.get_mut(&id) else {
            return;
        };
        if paused == call.pause_sent {
            if let Some(at) = call.pause_pending_at.take() {
                self.pending_pauses.remove(&(at, id));
            }
            return;
        }
        let at = *call.pause_pending_at.get_or_insert_with(Instant::now);
        self.pending_pauses.insert((at, id), paused);
    }

    pub(super) fn has_pending_pause(&self) -> bool {
        !self.pending_pauses.is_empty()
    }

    fn take_pause(&mut self) -> Option<(DelegateRequestId, bool)> {
        let ((_, id), paused) = self.pending_pauses.pop_first()?;
        let Some(call) = self.calls.get_mut(&id) else {
            unreachable!("paused call is live");
        };
        call.pause_pending_at = None;
        call.pause_sent = paused;
        Some((id, paused))
    }

    fn remember_request(&mut self, id: DelegateRequestId) {
        self.seen_requests.insert(id);
        self.request_order.push_back(id);
        while self.request_order.len() > MAX_RECENT_DELEGATE_REQUEST_IDS {
            if let Some(expired) = self.request_order.pop_front() {
                self.seen_requests.remove(&expired);
            }
        }
    }
}

impl ConnectionDriver {
    pub(super) fn start_delegate(
        &mut self,
        id: DelegateRequestId,
        session_id: SessionId,
        request: DelegateRequest,
    ) -> bool {
        let wire_cell_id = match &request {
            DelegateRequest::InvokeTool { invocation } => &invocation.cell_id,
            DelegateRequest::Notify { cell_id, .. } => cell_id,
        };
        let target = match self.sessions.delegate_target(&session_id, wire_cell_id) {
            Ok(target) => target,
            Err(err) => {
                self.fail(err);
                return false;
            }
        };
        if let Err(err) = self.delegates.start(id, target, request, self.timeout_pause) {
            self.fail(err);
            return false;
        }
        true
    }

    pub(super) fn complete_delegate(
        &mut self,
        id: DelegateRequestId,
        result: Result<DelegateResponse, String>,
    ) -> bool {
        let effects = self.delegates.complete(id, result);
        self.apply_delegate_effects(effects)
    }

    pub(super) fn pause_delegate_timeout(&mut self, id: DelegateRequestId, paused: bool) -> bool {
        self.delegates.update_pause(id, paused);
        // Fast path for the usual unblocked writer. If its single pause slot
        // is already in use, leave only the latest unsent state per live call.
        if self.delegates.has_pending_pause()
            && let Ok(credit) = self.pause_credit.clone().try_acquire_owned()
            && let Ok(slot) = self.outgoing_tx.clone().try_reserve_owned()
        {
            return self.flush_delegate_pause(credit, slot);
        }
        true
    }

    pub(super) fn flush_delegate_pause(
        &mut self,
        credit: OwnedSemaphorePermit,
        slot: mpsc::OwnedPermit<super::DriverOutgoingFrame>,
    ) -> bool {
        let Some((id, paused)) = self.delegates.take_pause() else {
            return true;
        };
        match EncodedFrame::encode(&ClientToHost::DelegateTimeoutPause { id, paused }) {
            Ok(frame) => {
                slot.send(super::DriverOutgoingFrame::pause(frame, credit));
                true
            }
            Err(error) => {
                self.fail(format!("failed to encode code-mode timeout pause: {error}"));
                false
            }
        }
    }

    fn send_delegate_response(
        &mut self,
        id: DelegateRequestId,
        result: Result<DelegateResponse, String>,
    ) -> bool {
        let message = ClientToHost::DelegateResponse {
            id,
            result: WireResult::from_result(result),
        };
        let frame = match EncodedFrame::encode(&message) {
            Ok(frame) => frame,
            Err(err) => {
                let fallback = ClientToHost::DelegateResponse {
                    id,
                    result: WireResult::Err {
                        message: format!(
                            "code-mode delegate response exceeds the IPC frame limit: {err}"
                        ),
                    },
                };
                match EncodedFrame::encode(&fallback) {
                    Ok(frame) => frame,
                    Err(fallback_err) => {
                        self.fail(format!(
                            "failed to encode code-mode delegate error response: {fallback_err}"
                        ));
                        return false;
                    }
                }
            }
        };
        self.queue_frame(frame)
    }

    pub(super) fn close_cell(&mut self, session_id: SessionId, cell_id: WireCellId) -> bool {
        let owner = match self.sessions.remove_cell(&session_id, &cell_id) {
            Ok(owner) => owner,
            Err(err) => {
                self.fail(err);
                return false;
            }
        };
        let effects = self.delegates.close_cell(owner);
        self.apply_delegate_effects(effects)
    }

    pub(super) fn close_session_locally(&mut self, session_id: &SessionId) -> bool {
        self.requests.remove_unclaimed_for_session(session_id);
        let Some((cleanup, owners)) = self.sessions.remove_session(session_id) else {
            return true;
        };
        let effects = self.delegates.close_cells(owners);
        let applied = self.apply_delegate_effects(effects);
        cleanup.finish();
        applied
    }

    pub(super) fn apply_delegate_effects(&mut self, effects: DelegateEffects) -> bool {
        if let Some((id, result)) = effects.response
            && !self.send_delegate_response(id, result)
        {
            return false;
        }
        for closed in effects.closed_cells {
            notify_cell_closed(&closed.delegate, &closed.cell_id);
        }
        true
    }
}
