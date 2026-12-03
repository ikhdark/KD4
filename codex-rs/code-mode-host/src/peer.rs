use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::Ordering;

use codex_code_mode_protocol::CellId;
use codex_code_mode_protocol::NestedCancellation;
use codex_code_mode_protocol::StartedCell;
use codex_code_mode_protocol::host::DelegateRequest;
use codex_code_mode_protocol::host::DelegateRequestId;
use codex_code_mode_protocol::host::DelegateResponse;
use codex_code_mode_protocol::host::EncodedFrame;
use codex_code_mode_protocol::host::HostResponse;
use codex_code_mode_protocol::host::HostToClient;
use codex_code_mode_protocol::host::MAX_PENDING_DELEGATE_REQUESTS;
use codex_code_mode_protocol::host::MAX_SESSION_ID_BYTES;
use codex_code_mode_protocol::host::RequestId;
use codex_code_mode_protocol::host::SessionId;
use codex_code_mode_protocol::host::WireContentItem;
use codex_code_mode_protocol::host::WireResult;
use codex_code_mode_protocol::host::WireRuntimeResponse;
use codex_code_mode_protocol::host::WireWaitOutcome;
use tokio::sync::Notify;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

const CELL_MESSAGE_CAPACITY: usize = 128;
const OUTGOING_DATA_BYTES: usize = 128 * 1024 * 1024 + 1024;
const OUTGOING_FAILURE_BYTES: usize = 1024 * 1024;
const ENCODE_JOBS: usize = 4;
const INLINE_DATA_STRING_BYTES: usize = 4 * 1024;
const INLINE_DATA_ITEMS: usize = 16;
// A JSON escape can expand each session ID byte to six bytes. Leave 256
// bytes for the fixed envelope, length prefix and generated UUID/counter
// cell ID. A delegate cancellation has only a numeric ID and a fixed enum.
// Each obligation holds its admission permit until delivery, so these are
// also the maximum numbers of charged frames (including the writer's frame).
const CELL_CLOSED_CHARGE: usize = 2 * (6 * MAX_SESSION_ID_BYTES + 256).next_power_of_two();
const CANCEL_DELEGATE_CHARGE: usize = 2 * 256;
const OUTGOING_CONTROL_BYTES: usize =
    super::MAX_ACTIVE_CELLS * CELL_CLOSED_CHARGE
    + MAX_PENDING_DELEGATE_REQUESTS * CANCEL_DELEGATE_CHARGE;
// The receipt contains only a request ID and a runtime-generated cell ID
// (UUID and counter). Allow a 256-byte encode buffer, charged at twice capacity.
const OUTGOING_START_BYTES: usize = super::MAX_ACTIVE_CELLS * 512;

pub(super) struct OutgoingFrame {
    pub(super) frame: EncodedFrame,
    _bytes: OwnedSemaphorePermit,
    _slot: Option<OwnedSemaphorePermit>,
}

pub(super) struct HostPeer {
    pub(super) causal_inputs: bool,
    pub(super) nested_parent_join: bool,
    pub(super) output_attribution: bool,
    outgoing_tx: mpsc::Sender<OutgoingFrame>,
    outgoing_bytes: Arc<Semaphore>,
    failure_bytes: Arc<Semaphore>,
    control_bytes: Arc<Semaphore>,
    start_bytes: Arc<Semaphore>,
    outgoing_slots: Arc<Semaphore>,
    encode_jobs: Arc<Semaphore>,
    pending: StdMutex<HashMap<DelegateRequestId, PendingDelegate>>,
    delegate_permits: Arc<Semaphore>,
    cell_routes: StdMutex<HashMap<(SessionId, CellId), CellRoute>>,
    cell_routes_changed: Notify,
    next_request_id: AtomicI64,
    disconnected: CancellationToken,
    failure: StdMutex<Option<String>>,
}

struct PendingDelegate {
    response_tx: oneshot::Sender<Result<DelegateResponse, String>>,
    cancellation: NestedCancellation,
    dispatched: bool,
    cell_key: (SessionId, CellId),
    _permit: OwnedSemaphorePermit,
}

enum CellRoute {
    Pending(VecDeque<CellMessage>),
    Active(Arc<CellQueue>),
}

#[derive(Default)]
struct CellQueue {
    messages: StdMutex<VecDeque<CellMessage>>,
    changed: Notify,
}

impl CellQueue {
    async fn recv(&self) -> Option<CellMessage> {
        loop {
            let changed = self.changed.notified();
            if let Some(message) = self
                .messages
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop_front()
            {
                return Some(message);
            }
            changed.await;
        }
    }
}

fn push_cell_message(
    messages: &mut VecDeque<CellMessage>,
    message: CellMessage,
) -> Result<(), (&'static str, CellMessage)> {
    // Closure owns a reserved slot, and is idempotent. Callback admission can
    // fail locally without destroying other cells or the connection.
    if messages
        .iter()
        .any(|message| matches!(message, CellMessage::Closed))
    {
        return if matches!(message, CellMessage::Closed) {
            Ok(())
        } else {
            Err(("code-mode cell is closed", message))
        };
    }
    if messages.len() >= CELL_MESSAGE_CAPACITY && !matches!(message, CellMessage::Closed) {
        return Err(("code-mode cell message queue is full", message));
    }
    messages.push_back(message);
    Ok(())
}

enum CellMessage {
    Delegate {
        id: DelegateRequestId,
        request: Box<DelegateRequest>,
        dispatched_tx: oneshot::Sender<Result<(), String>>,
    },
    Closed,
}

impl HostPeer {
    pub(super) fn new(
        outgoing_tx: mpsc::Sender<OutgoingFrame>,
        causal_inputs: bool,
        nested_parent_join: bool,
        output_attribution: bool,
    ) -> Self {
        Self {
            causal_inputs,
            nested_parent_join,
            output_attribution,
            outgoing_tx,
            outgoing_bytes: Arc::new(Semaphore::new(OUTGOING_DATA_BYTES)),
            failure_bytes: Arc::new(Semaphore::new(OUTGOING_FAILURE_BYTES)),
            control_bytes: Arc::new(Semaphore::new(OUTGOING_CONTROL_BYTES)),
            start_bytes: Arc::new(Semaphore::new(OUTGOING_START_BYTES)),
            outgoing_slots: Arc::new(Semaphore::new(
                super::OUTGOING_FRAME_CAPACITY
                    - MAX_PENDING_DELEGATE_REQUESTS
                    - 2 * super::MAX_ACTIVE_CELLS,
            )),
            encode_jobs: Arc::new(Semaphore::new(ENCODE_JOBS)),
            pending: StdMutex::new(HashMap::new()),
            delegate_permits: Arc::new(Semaphore::new(MAX_PENDING_DELEGATE_REQUESTS)),
            cell_routes: StdMutex::new(HashMap::new()),
            cell_routes_changed: Notify::new(),
            next_request_id: AtomicI64::new(1),
            disconnected: CancellationToken::new(),
            failure: StdMutex::new(None),
        }
    }

    pub(super) fn send(&self, message: HostToClient) -> Result<(), PeerSendError> {
        let frame = self.prepare_frame(&message)?;
        self.send_frame(frame)
    }

    /// Timing evidence can be dropped under pressure; it cannot close the
    /// connection, consume mandatory-control reserves, or stall a cell.
    pub(super) fn send_optional_observation(&self, message: HostToClient) {
        if let Ok(frame) = self.prepare_frame(&message) {
            let _ = self.outgoing_tx.try_send(frame);
        }
    }

    fn send_mandatory_control(&self, message: HostToClient, reservation: OwnedSemaphorePermit) {
        if self.is_disconnected() {
            return;
        }
        let result = self.prepare_frame(&message).and_then(|mut frame| {
            // Admission is reusable only once its control obligation leaves
            // the queue/writer, not merely once the producer enqueues it.
            frame._slot = Some(reservation);
            self.send_frame(frame)
        });
        if let Err(error) = result {
            self.fail(format!("code-mode mandatory control delivery failed: {error}"));
        }
    }

    fn prepare_frame(&self, message: &HostToClient) -> Result<OutgoingFrame, PeerSendError> {
        let control = matches!(
            message,
            HostToClient::CancelDelegateRequest { .. } | HostToClient::CellClosed { .. }
        );
        self.prepare_frame_with_budget(
            message,
            if control { &self.control_bytes } else { self.data_budget(message) },
            !control,
        )
    }

    fn data_budget(&self, message: &HostToClient) -> &Arc<Semaphore> {
        // Overload receipts have a separate small byte budget, but still use
        // ordinary frame slots. They cannot exhaust reserved delivery room.
        match message {
            HostToClient::Response { result: WireResult::Err { .. }, .. }
            | HostToClient::InitialResponse { result: WireResult::Err { .. }, .. } => &self.failure_bytes,
            _ => &self.outgoing_bytes,
        }
    }

    fn acquire_data_slot(&self) -> Result<OwnedSemaphorePermit, PeerSendError> {
        Arc::clone(&self.outgoing_slots)
            .try_acquire_owned()
            .map_err(|_| PeerSendError::Payload("outgoing IPC data slots exhausted".into()))
    }

    fn prepare_frame_with_budget(
        &self,
        message: &HostToClient,
        budget: &Arc<Semaphore>,
        uses_data_slot: bool,
    ) -> Result<OutgoingFrame, PeerSendError> {
        let slot = uses_data_slot.then(|| self.acquire_data_slot()).transpose()?;
        Self::encode_frame(message, budget, slot)
    }

    async fn prepare_data_frame(
        &self,
        mut message: HostToClient,
    ) -> Result<OutgoingFrame, PeerSendError> {
        let slot = self.acquire_data_slot()?;
        if !self.output_attribution {
            match &mut message {
                HostToClient::InitialResponse {
                    result: WireResult::Ok { value },
                    ..
                }
                | HostToClient::Response {
                    result: WireResult::Ok {
                        value: HostResponse::WaitCompleted {
                            outcome:
                                WireWaitOutcome::LiveCell(value)
                                | WireWaitOutcome::MissingCell(value),
                        },
                    },
                    ..
                } => value.discard_output_attribution(),
                _ => {}
            }
        }
        let budget = self.data_budget(&message);
        if is_small_data_frame(&message) {
            return Self::encode_frame(&message, budget, Some(slot));
        }
        let budget = Arc::clone(budget);
        let job = tokio::select! {
            _ = self.disconnected.cancelled() => return Err(PeerSendError::Unavailable("code-mode client connection closed".into())),
            result = Arc::clone(&self.encode_jobs).acquire_owned() => result
                .map_err(|err| PeerSendError::Unavailable(err.to_string()))?,
        };
        let encoding = tokio::task::spawn_blocking(move || {
            let _job = job;
            let message = message;
            Self::encode_frame(&message, &budget, Some(slot))
        });
        // If the observer goes away, the real worker still owns its job and
        // data slot. Encoded byte charges then survive through queue delivery.
        tokio::select! {
            _ = self.disconnected.cancelled() => Err(PeerSendError::Unavailable("code-mode client connection closed".into())),
            result = encoding => match result {
                Ok(frame) => frame,
                Err(err) => {
                    self.fail(format!("code-mode frame encoder failed: {err}"));
                    Err(PeerSendError::Unavailable(err.to_string()))
                }
            },
        }
    }

    fn encode_frame(
        message: &HostToClient,
        budget: &Arc<Semaphore>,
        slot: Option<OwnedSemaphorePermit>,
    ) -> Result<OutgoingFrame, PeerSendError> {
        // Admit capacity before every allocation. Charge twice the capacity
        // during reallocation and hold it through delivery of the frame.
        let mut permit = Arc::clone(budget)
            .try_acquire_many_owned(0)
            .map_err(|err| PeerSendError::Payload(err.to_string()))?;
        let frame = EncodedFrame::encode_with_admission(message, |capacity| {
            let additional = capacity
                .saturating_mul(2)
                .max(256)
                .saturating_sub(permit.num_permits());
            let additional = u32::try_from(additional).map_err(std::io::Error::other)?;
            let extra = Arc::clone(budget)
                .try_acquire_many_owned(additional)
                .map_err(|_| {
                    std::io::Error::other(
                        "outgoing IPC byte budget exhausted; result was not delivered",
                    )
                })?;
            permit.merge(extra);
            Ok(())
        })
        .map_err(|err| PeerSendError::Payload(err.to_string()))?;
        Ok(OutgoingFrame {
            frame,
            _bytes: permit,
            _slot: slot,
        })
    }

    pub(super) fn respond(&self, id: RequestId, result: Result<HostResponse, String>) {
        let sent = self.send(HostToClient::Response { id, result: WireResult::from_result(result) });
        self.handle_response_delivery(id, sent);
    }

    pub(super) async fn respond_data(&self, id: RequestId, result: Result<HostResponse, String>) {
        let sent = self.prepare_data_frame(HostToClient::Response {
            id,
            result: WireResult::from_result(result),
        }).await.and_then(|frame| self.send_frame(frame));
        self.handle_response_delivery(id, sent);
    }

    fn handle_response_delivery(&self, id: RequestId, sent: Result<(), PeerSendError>) {
        if let Err(PeerSendError::Payload(err)) = sent
            && let Err(error) = self.send(HostToClient::Response {
                id,
                result: WireResult::Err {
                    message: format!("code-mode host response exceeds the IPC frame limit: {err}"),
                },
            })
        {
            self.fail(format!("cannot deliver code-mode response failure: {error}"));
        }
    }

    async fn initial_response(
        &self,
        id: RequestId,
        result: Result<codex_code_mode_protocol::host::WireRuntimeResponse, String>,
    ) {
        let sent = self.prepare_data_frame(HostToClient::InitialResponse {
            id,
            result: WireResult::from_result(result),
        }).await.and_then(|frame| self.send_frame(frame));
        if let Err(PeerSendError::Payload(err)) = sent
            && let Err(error) = self.send(HostToClient::InitialResponse {
                id,
                result: WireResult::Err {
                    message: format!(
                        "code-mode initial response exceeds the IPC frame limit: {err}"
                    ),
                },
            })
        {
            self.fail(format!("cannot deliver code-mode initial response failure: {error}"));
        }
    }

    pub(super) async fn call(
        self: &Arc<Self>,
        session_id: SessionId,
        request: DelegateRequest,
        cancellation: NestedCancellation,
    ) -> Result<DelegateResponse, String> {
        let cancellation_token = cancellation.token().clone();
        if self.disconnected.is_cancelled() {
            return Err("code-mode client connection closed".to_string());
        }
        if cancellation_token.is_cancelled() {
            return Err("code mode delegate request cancelled".to_string());
        }
        let Ok(permit) = Arc::clone(&self.delegate_permits).try_acquire_owned() else {
            return Err("code-mode host has too many pending delegate calls".to_string());
        };
        let id = DelegateRequestId::new(
            self.next_request_id
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
                .map_err(|_| "code-mode delegate request ID space exhausted".to_string())?,
        );
        let cell_id = match &request {
            DelegateRequest::InvokeTool { invocation } => invocation.cell_id.clone().into(),
            DelegateRequest::Notify { cell_id, .. } => cell_id.clone().into(),
        };
        let cell_key = (session_id, cell_id);
        let (response_tx, response_rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                id,
                PendingDelegate {
                    response_tx,
                    cancellation: cancellation.clone(),
                    dispatched: false,
                    cell_key: cell_key.clone(),
                    _permit: permit,
                },
            );
        let mut pending = PendingDelegateRequest::new(Arc::clone(self), id);
        let (dispatched_tx, dispatched_rx) = oneshot::channel();
        if let Err(err) = self.route_cell_message(
            cell_key,
            CellMessage::Delegate {
                id,
                request: Box::new(request),
                dispatched_tx,
            },
            Some(&cancellation_token),
        ) {
            self.pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&id);
            pending.disarm();
            return Err(err);
        }

        let dispatched = tokio::select! {
            _ = cancellation_token.cancelled() => {
                self.cancel_pending(id, cancellation.cause());
                pending.disarm();
                return Err("code mode delegate request cancelled".to_string());
            }
            dispatched = dispatched_rx => dispatched.map_err(|_| {
                "code-mode cell route closed before dispatching delegate request".to_string()
            })?,
            _ = self.disconnected.cancelled() => {
                self.pending.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
                pending.disarm();
                return Err("code-mode client connection closed".to_string());
            }
        };
        if let Err(err) = dispatched {
            self.pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&id);
            pending.disarm();
            return Err(err);
        }

        tokio::select! {
            response = response_rx => {
                pending.disarm();
                response.map_err(|_| {
                    "code-mode client closed before returning delegate output".to_string()
                })?
            }
            _ = cancellation_token.cancelled() => {
                self.cancel_pending(id, cancellation.cause());
                pending.disarm();
                Err("code mode delegate request cancelled".to_string())
            }
            _ = self.disconnected.cancelled() => {
                self.pending.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
                pending.disarm();
                Err("code-mode client connection closed".to_string())
            }
        }
    }

    pub(super) async fn complete(
        &self,
        id: DelegateRequestId,
        response: Result<DelegateResponse, String>,
    ) {
        if let Some(pending) = self.remove_pending(id) {
            let _ = pending.response_tx.send(response);
        }
    }

    pub(super) fn pause_delegate_timeout(&self, id: DelegateRequestId, paused: bool) {
        if let Some(pending) = self.pending.lock().unwrap_or_else(PoisonError::into_inner).get(&id) {
            pending.cancellation.set_timeout_paused(paused);
        }
    }

    pub(super) fn start_cell(
        self: &Arc<Self>,
        session_id: SessionId,
        request_id: RequestId,
        started: StartedCell,
        active_cell_permit: OwnedSemaphorePermit,
        tools: super::ToolDefinitions,
    ) -> oneshot::Receiver<()> {
        // The cell is already admitted. A response error would tell the client
        // it never started, so failure to enqueue the receipt is connection loss.
        // Queue it before activating the route: the same active-cell permit is
        // held through delivery of CellClosed, which follows this start receipt.
        let message = HostToClient::Response {
            id: request_id,
            result: WireResult::Ok {
                value: HostResponse::ExecutionStarted {
                    cell_id: (&started.cell_id).into(),
                },
            },
        };
        let frame =
            self.prepare_frame_with_budget(&message, &self.start_bytes, /*uses_data_slot*/ false);
        match frame {
            Ok(frame) => {
                // Full or closed queues already transition to connection loss.
                let _ = self.send_frame(frame);
            }
            Err(error) => self.fail(format!("cannot deliver code-mode execution start: {error}")),
        }
        let (initial_response_sent_tx, initial_response_sent_rx) = oneshot::channel();
        let key = (session_id, started.cell_id.clone());
        let messages_rx = Arc::new(CellQueue::default());
        let mut routes = self
            .cell_routes
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // Keep activation and transfer atomic with respect to callbacks so a
        // newer message cannot overtake buffered delegates or closure.
        let previous = routes.insert(key.clone(), CellRoute::Active(Arc::clone(&messages_rx)));
        match previous {
            Some(CellRoute::Pending(messages)) => {
                *messages_rx
                    .messages
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = messages;
            }
            Some(CellRoute::Active(previous)) => {
                drop(routes);
                drop(previous);
                self.fail("code-mode cell route is already active".to_string());
                return initial_response_sent_rx;
            }
            None => {}
        }
        drop(routes);
        let peer = Arc::clone(self);
        self.spawn_critical("cell forwarding", async move {
            drive_cell(
                peer,
                key,
                request_id,
                started,
                messages_rx,
                initial_response_sent_tx,
                ActiveCell {
                    permit: active_cell_permit,
                    _tools: tools,
                },
            )
            .await;
        });
        initial_response_sent_rx
    }

    pub(super) fn close_cell(&self, session_id: SessionId, cell_id: CellId) {
        let _ = self.route_cell_message((session_id, cell_id), CellMessage::Closed, None);
    }

    pub(super) fn disconnect(&self) {
        self.disconnected.cancel();
    }

    pub(super) fn fail(&self, reason: String) {
        let mut failure = self.failure.lock().unwrap_or_else(PoisonError::into_inner);
        if failure.is_none() {
            *failure = Some(reason);
        }
        drop(failure);
        self.disconnect();
    }

    pub(super) fn failure(&self) -> Option<String> {
        self.failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn is_disconnected(&self) -> bool {
        self.disconnected.is_cancelled()
    }

    pub(super) async fn disconnected(&self) {
        self.disconnected.cancelled().await;
    }

    pub(super) fn disconnection_token(&self) -> CancellationToken {
        self.disconnected.clone()
    }

    pub(super) async fn wait_for_session_cells(&self, session_id: &SessionId) {
        loop {
            let changed = self.cell_routes_changed.notified();
            if !self
                .cell_routes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .keys()
                .any(|(route_session_id, _)| route_session_id == session_id)
            {
                return;
            }
            tokio::select! {
                _ = changed => {}
                _ = self.disconnected.cancelled() => return,
            }
        }
    }

    async fn send_delegate_if_pending(
        &self,
        id: DelegateRequestId,
        session_id: SessionId,
        request: DelegateRequest,
        dispatched_tx: oneshot::Sender<Result<(), String>>,
    ) {
        let cancellation = self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
            .map(|pending| pending.cancellation.token().clone());
        let Some(cancellation) = cancellation else {
            let _ = dispatched_tx.send(Err(
                "code-mode delegate request was cancelled before dispatch".to_string(),
            ));
            return;
        };
        // Preserve the cell's forwarding order, but do not monopolize the
        // connection's runtime while serializing a large argument.
        let frame = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                let _ = dispatched_tx.send(Err("code mode delegate request cancelled".to_string()));
                return;
            },
            frame = self.prepare_data_frame(HostToClient::DelegateRequest {
                id,
                session_id,
                request,
            }) => frame,
        };
        let result = {
            let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(pending) = pending.get_mut(&id) else {
                let _ = dispatched_tx.send(Err(
                    "code-mode delegate request was cancelled before dispatch".to_string(),
                ));
                return;
            };
            match frame.and_then(|frame| self.send_frame(frame)) {
                Ok(()) => {
                    pending.dispatched = true;
                    Ok(())
                }
                Err(err) => Err(err.to_string()),
            }
        };
        let _ = dispatched_tx.send(result);
    }

    fn route_cell_message(
        &self,
        key: (SessionId, CellId),
        message: CellMessage,
        cancellation: Option<&CancellationToken>,
    ) -> Result<(), String> {
        use std::collections::hash_map::Entry;

        let mut routes = self
            .cell_routes
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // Closure revokes callback tokens before removing the route. Recheck
        // under this lock to prevent late callbacks from recreating it.
        if cancellation.is_some_and(CancellationToken::is_cancelled) {
            return Err("code mode delegate request cancelled".to_string());
        }
        if self.is_disconnected() {
            return Err("code-mode client connection closed".to_string());
        }
        let result = match routes.entry(key) {
            Entry::Occupied(mut entry) => match entry.get_mut() {
                CellRoute::Pending(messages) => push_cell_message(messages, message),
                CellRoute::Active(queue) => {
                    let result = push_cell_message(
                        &mut queue
                            .messages
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner),
                        message,
                    );
                    if result.is_ok() {
                        queue.changed.notify_one();
                    }
                    result
                }
            },
            Entry::Vacant(entry) => {
                entry.insert(CellRoute::Pending(VecDeque::from([message])));
                Ok(())
            }
        };
        drop(routes);
        result.map_err(|(error, _rejected)| error.to_string())
    }

    fn remove_pending(&self, id: DelegateRequestId) -> Option<PendingDelegate> {
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id)?;
        let queued = {
            let mut routes = self
                .cell_routes
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let remove = |messages: &mut VecDeque<CellMessage>| {
                let position = messages.iter().position(
                    |message| matches!(message, CellMessage::Delegate { id: queued, .. } if *queued == id),
                )?;
                messages.remove(position)
            };
            match routes.get_mut(&pending.cell_key) {
                Some(CellRoute::Pending(messages)) => remove(messages),
                Some(CellRoute::Active(queue)) => remove(
                    &mut queue
                        .messages
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner),
                ),
                None => None,
            }
        };
        // A queued request may own a large JSON tree. Neither routing
        // guard should cover the cost of destroying it.
        drop(queued);
        Some(pending)
    }

    fn cancel_pending(
        &self,
        id: DelegateRequestId,
        cause: Option<codex_code_mode_protocol::CancellationCause>,
    ) {
        if let Some(pending) = self.remove_pending(id)
            && pending.dispatched
        {
            self.send_mandatory_control(HostToClient::CancelDelegateRequest { id, cause }, pending._permit);
        }
    }

    pub(super) fn spawn_critical<F>(self: &Arc<Self>, task_name: &'static str, future: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let task = tokio::spawn(future);
        let peer = Arc::clone(self);
        tokio::spawn(async move {
            if let Err(err) = task.await {
                peer.fail(format!("code-mode {task_name} task failed: {err}"));
            }
        });
    }

    fn send_frame(&self, frame: OutgoingFrame) -> Result<(), PeerSendError> {
        match self.outgoing_tx.try_send(frame) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.fail("code-mode host outgoing queue is full".to_string());
                Err(PeerSendError::Unavailable(
                    "code-mode host outgoing queue is full".to_string(),
                ))
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.disconnect();
                Err(PeerSendError::Unavailable(
                    "code-mode client connection closed".to_string(),
                ))
            }
        }
    }
}

// Check only accessible lengths, never scan a large string or recurse into a
// nested argument to decide whether it should be encoded by a worker.
fn is_small_data_frame(message: &HostToClient) -> bool {
    let response = match message {
        HostToClient::Response { result: WireResult::Err { message }, .. }
        | HostToClient::InitialResponse { result: WireResult::Err { message }, .. } => {
            return message.len() <= INLINE_DATA_STRING_BYTES;
        }
        HostToClient::DelegateRequest {
            session_id,
            request: DelegateRequest::Notify { call_id, cell_id, text },
            ..
        } => {
            return session_id.as_str().len()
                .saturating_add(call_id.len())
                .saturating_add(cell_id.as_str().len())
                .saturating_add(text.len()) <= INLINE_DATA_STRING_BYTES;
        }
        HostToClient::InitialResponse { result: WireResult::Ok { value }, .. }
        | HostToClient::Response {
            result: WireResult::Ok { value: HostResponse::WaitCompleted {
                outcome: WireWaitOutcome::LiveCell(value) | WireWaitOutcome::MissingCell(value),
            } },
            ..
        } => value,
        _ => return false,
    };
    let (cell_id, items, error_text) = match response {
        WireRuntimeResponse::Yielded { cell_id, content_items }
        | WireRuntimeResponse::ExplicitYield { cell_id, content_items }
        | WireRuntimeResponse::Terminated { cell_id, content_items } => (cell_id, content_items, None),
        WireRuntimeResponse::Result { cell_id, content_items, error_text, .. } =>
            (cell_id, content_items, error_text.as_deref()),
    };
    if items.len() > INLINE_DATA_ITEMS {
        return false;
    }
    items.iter().fold(
        cell_id.as_str().len().saturating_add(error_text.map_or(0, str::len)),
        |total, item| total.saturating_add(match item {
            WireContentItem::InputText { text } => text.len(),
            // A short text may carry extensive producer records. Let the
            // worker encode and charge the full item instead of scanning them here.
            WireContentItem::AttributedText { .. } => usize::MAX,
            WireContentItem::InputImage { image_url, .. } => image_url.len(),
        }),
    ) <= INLINE_DATA_STRING_BYTES
}

struct ActiveCell {
    permit: OwnedSemaphorePermit,
    // Keep the raw definition lease alive while derived metadata is in use.
    _tools: super::ToolDefinitions,
}

async fn drive_cell(
    peer: Arc<HostPeer>,
    key: (SessionId, CellId),
    request_id: RequestId,
    started: StartedCell,
    messages_rx: Arc<CellQueue>,
    initial_response_sent_tx: oneshot::Sender<()>,
    active_cell: ActiveCell,
) {
    let mut initial_response_sent_tx = Some(initial_response_sent_tx);
    let initial_response = started.initial_response();
    tokio::pin!(initial_response);
    let closed = loop {
        tokio::select! {
            biased;
            result = &mut initial_response => {
                peer.initial_response(request_id, result.map(Into::into)).await;
                if let Some(initial_response_sent_tx) = initial_response_sent_tx.take() {
                    let _ = initial_response_sent_tx.send(());
                }
                break false;
            }
            message = messages_rx.recv() => match message {
                Some(CellMessage::Delegate {
                    id,
                    request,
                    dispatched_tx,
                }) => {
                    peer.send_delegate_if_pending(id, key.0.clone(), *request, dispatched_tx).await;
                }
                Some(CellMessage::Closed) | None => break true,
            },
            _ = peer.disconnected.cancelled() => {
                peer.remove_cell_route(&key);
                return;
            }
        }
    };

    if closed {
        let result = tokio::select! {
            result = &mut initial_response => result,
            _ = peer.disconnected.cancelled() => {
                peer.remove_cell_route(&key);
                return;
            }
        };
        peer.initial_response(request_id, result.map(Into::into)).await;
        if let Some(initial_response_sent_tx) = initial_response_sent_tx.take() {
            let _ = initial_response_sent_tx.send(());
        }
    } else {
        loop {
            tokio::select! {
                message = messages_rx.recv() => match message {
                    Some(CellMessage::Delegate {
                        id,
                        request,
                        dispatched_tx,
                    }) => {
                        peer.send_delegate_if_pending(id, key.0.clone(), *request, dispatched_tx).await;
                    }
                    Some(CellMessage::Closed) | None => break,
                },
                _ = peer.disconnected.cancelled() => {
                    peer.remove_cell_route(&key);
                    return;
                }
            }
        }
    }
    peer.send_mandatory_control(HostToClient::CellClosed {
        session_id: key.0.clone(),
        cell_id: (&key.1).into(),
    }, active_cell.permit);
    peer.remove_cell_route(&key);
}

impl HostPeer {
    fn remove_cell_route(&self, key: &(SessionId, CellId)) {
        let removed = self
            .cell_routes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key);
        if removed.is_some() {
            self.cell_routes_changed.notify_waiters();
        }
    }
}

pub(super) enum PeerSendError {
    Payload(String),
    Unavailable(String),
}

impl std::fmt::Display for PeerSendError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Payload(message) | Self::Unavailable(message) => formatter.write_str(message),
        }
    }
}

struct PendingDelegateRequest {
    peer: Arc<HostPeer>,
    id: Option<DelegateRequestId>,
}

impl PendingDelegateRequest {
    fn new(peer: Arc<HostPeer>, id: DelegateRequestId) -> Self {
        Self { peer, id: Some(id) }
    }

    fn disarm(&mut self) {
        self.id = None;
    }
}

impl Drop for PendingDelegateRequest {
    fn drop(&mut self) {
        let Some(id) = self.id.take() else {
            return;
        };
        if let Some(pending) = self.peer.remove_pending(id)
            && pending.dispatched
        {
            // An outer deadline can record its cause and then drop the future
            // before the delegate's own cancellation branch is polled.
            let cause = pending.cancellation.cause();
            self.peer.send_mandatory_control(
                HostToClient::CancelDelegateRequest { id, cause },
                pending._permit,
            );
        }
    }
}
