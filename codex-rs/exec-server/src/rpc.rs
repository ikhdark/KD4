use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use codex_exec_server_protocol::JSONRPCError;
use codex_exec_server_protocol::JSONRPCErrorError;
use codex_exec_server_protocol::JSONRPCMessage;
use codex_exec_server_protocol::JSONRPCNotification;
use codex_exec_server_protocol::JSONRPCRequest;
use codex_exec_server_protocol::JSONRPCResponse;
use codex_exec_server_protocol::RequestId;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::Mutex;
use tokio::sync::Semaphore;
use tokio::sync::SemaphorePermit;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::connection::JsonRpcConnection;
use crate::connection::JsonRpcConnectionEvent;
use crate::connection::JsonRpcOutbound;
use crate::connection::JsonRpcTransport;

pub(crate) const SESSION_ALREADY_ATTACHED_ERROR_CODE: i64 = -32010;
pub(crate) const PROCESS_START_REFUSED_ERROR_CODE: i64 = -32011;

pub(crate) fn process_start_refused(message: String) -> JSONRPCErrorError {
    JSONRPCErrorError {
        code: PROCESS_START_REFUSED_ERROR_CODE,
        message,
        data: None,
    }
}

/// Only use before entering the native launch attempt. A cancellation that
/// races a successful spawn must keep the existing cleanup/uncertainty path.
pub(crate) fn process_start_cancelled_before_launch(message: String) -> JSONRPCErrorError {
    let mut error = process_start_refused(message);
    error.data = Some(serde_json::json!({"reason": "process_start_cancelled"}));
    error
}

const MAX_IN_FLIGHT_REGULAR_CALLS: usize = 1024;
const RESERVED_CLEANUP_CALLS: usize = 1;
pub(crate) const TERMINAL_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub(crate) enum RpcCallError {
    /// The underlying JSON-RPC transport closed before this call completed.
    Closed,
    /// The response bytes were valid JSON-RPC but not the expected result type.
    Json(serde_json::Error),
    /// The executor returned a JSON-RPC error response for this call.
    Server(JSONRPCErrorError),
    /// The executor did not return a response before the caller's deadline.
    TimedOut { method: String, timeout: Duration },
    /// The client already has the maximum number of regular RPC calls in flight.
    PendingRequestLimitExceeded { limit: usize },
    /// No unused request ID remains for this connection.
    RequestIdExhausted,
}

type PendingRequest = oneshot::Sender<Result<Value, RpcCallError>>;
type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;
type RequestRoute<S> = Box<
    dyn Fn(Arc<S>, JSONRPCRequest) -> BoxFuture<Option<RpcServerOutboundMessage>> + Send + Sync,
>;
type NotificationRoute<S> =
    Box<dyn Fn(Arc<S>, JSONRPCNotification) -> BoxFuture<Result<(), String>> + Send + Sync>;

#[derive(Clone, Copy)]
enum RpcCallTimeout {
    None,
    // Carry the caller's original cutoff through registration and publication.
    Before { deadline: Instant, budget: Duration },
}

#[derive(Clone, Copy)]
enum RpcSubmission<'a> {
    CallerBound,
    Independent,
    Tracked(&'a AtomicBool),
}

impl RpcSubmission<'_> {
    // Unknown methods, resource creation, mutations and cleanup keep FIFO
    // dispatch after admission. Only known read-only calls may be discarded.
    // fs/readBlock can retire its handle on a failed read, so keep it ordered.
    fn for_method(method: &str) -> Self {
        use crate::protocol;

        if matches!(
            method,
            protocol::CAPABILITY_MANIFEST_METHOD
                | protocol::CAPABILITY_QUERY_METHOD
                | protocol::ENVIRONMENT_INFO_METHOD
                | protocol::LOOKUP_EXECUTABLE_METHOD
                | protocol::LOOKUP_EXECUTABLES_METHOD
                | protocol::EXEC_READ_METHOD
                | protocol::FS_LOOKUP_BATCH_METHOD
                | protocol::FS_READ_FILE_METHOD
                | protocol::FS_READ_FILE_BOUNDED_METHOD
                | protocol::FS_READ_FILE_RANGE_METHOD
                | protocol::FS_GET_METADATA_METHOD
                | protocol::FS_CANONICALIZE_METHOD
                | protocol::FS_READ_DIRECTORY_METHOD
                | protocol::FS_WALK_METHOD
                | protocol::FS_CHECKSUM_FILE_METHOD
        ) {
            Self::CallerBound
        } else {
            Self::Independent
        }
    }
}

fn rpc_timeout(method: &str, timeout: Duration) -> RpcCallError {
    RpcCallError::TimedOut {
        method: method.to_string(),
        timeout,
    }
}

#[derive(Debug)]
pub(crate) enum RpcClientEvent {
    Notification(JSONRPCNotification),
    Disconnected { reason: Option<String> },
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum RpcServerOutboundMessage {
    Response {
        request_id: RequestId,
        result: Value,
    },
    Error {
        request_id: RequestId,
        error: JSONRPCErrorError,
    },
    UncorrelatedError(JSONRPCErrorError),
    Notification(JSONRPCNotification),
}

#[derive(Clone)]
pub(crate) struct RpcNotificationSender {
    outgoing_tx: mpsc::Sender<RpcServerOutboundMessage>,
    connection_shutdown: tokio_util::sync::CancellationToken,
}

impl RpcNotificationSender {
    pub(crate) fn new(
        outgoing_tx: mpsc::Sender<RpcServerOutboundMessage>,
        connection_shutdown: tokio_util::sync::CancellationToken,
    ) -> Self {
        Self { outgoing_tx, connection_shutdown }
    }

    pub(crate) fn disconnect_for_replay(&self) {
        self.connection_shutdown.cancel();
    }

    pub(crate) fn same_channel(&self, other: &Self) -> bool {
        self.outgoing_tx.same_channel(&other.outgoing_tx)
    }

    pub(crate) async fn response(
        &self,
        request_id: RequestId,
        result: Value,
    ) -> Result<(), JSONRPCErrorError> {
        self.outgoing_tx
            .send(RpcServerOutboundMessage::Response { request_id, result })
            .await
            .map_err(|_| internal_error("RPC connection closed while sending response".into()))
    }

    pub(crate) async fn notify<P: Serialize>(
        &self,
        method: &str,
        params: &P,
    ) -> Result<(), JSONRPCErrorError> {
        let params = serde_json::to_value(params).map_err(|err| internal_error(err.to_string()))?;
        self.notify_value(method, params).await
    }

    pub(crate) async fn notify_value(
        &self,
        method: &str,
        params: Value,
    ) -> Result<(), JSONRPCErrorError> {
        self.outgoing_tx
            .send(RpcServerOutboundMessage::Notification(
                JSONRPCNotification {
                    method: method.to_string(),
                    params: Some(params),
                },
            ))
            .await
            .map_err(|_| internal_error("RPC connection closed while sending notification".into()))
    }
}

pub(crate) struct RpcRouter<S> {
    request_routes: HashMap<&'static str, RequestRoute<S>>,
    notification_routes: HashMap<&'static str, NotificationRoute<S>>,
}

impl<S> Default for RpcRouter<S> {
    fn default() -> Self {
        Self {
            request_routes: HashMap::new(),
            notification_routes: HashMap::new(),
        }
    }
}

impl<S> RpcRouter<S>
where
    S: Send + Sync + 'static,
{
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn request<P, R, F, Fut>(&mut self, method: &'static str, handler: F)
    where
        P: DeserializeOwned + Send + 'static,
        R: Serialize + Send + 'static,
        F: Fn(Arc<S>, P) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<R, JSONRPCErrorError>> + Send + 'static,
    {
        self.request_routes.insert(
            method,
            Box::new(move |state, request| {
                let request_id = request.id;
                let params = request.params;
                let response =
                    decode_request_params::<P>(params).map(|params| handler(state, params));
                Box::pin(async move {
                    let response = match response {
                        Ok(response) => response.await,
                        Err(error) => {
                            return Some(RpcServerOutboundMessage::Error { request_id, error });
                        }
                    };
                    Some(match response {
                        Ok(result) => match serde_json::to_value(result) {
                            Ok(result) => RpcServerOutboundMessage::Response { request_id, result },
                            Err(err) => RpcServerOutboundMessage::Error {
                                request_id,
                                error: internal_error(err.to_string()),
                            },
                        },
                        Err(error) => RpcServerOutboundMessage::Error { request_id, error },
                    })
                })
            }),
        );
    }

    pub(crate) fn request_with_id<P, F, Fut>(&mut self, method: &'static str, handler: F)
    where
        P: DeserializeOwned + Send + 'static,
        F: Fn(Arc<S>, RequestId, P) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), JSONRPCErrorError>> + Send + 'static,
    {
        self.request_routes.insert(
            method,
            Box::new(move |state, request| {
                let request_id = request.id;
                let params = decode_request_params::<P>(request.params)
                    .map(|params| handler(state, request_id.clone(), params));
                Box::pin(async move {
                    let response = match params {
                        Ok(response) => response.await,
                        Err(error) => {
                            return Some(RpcServerOutboundMessage::Error { request_id, error });
                        }
                    };
                    match response {
                        Ok(()) => None,
                        Err(error) => Some(RpcServerOutboundMessage::Error { request_id, error }),
                    }
                })
            }),
        );
    }

    pub(crate) fn notification<P, F, Fut>(&mut self, method: &'static str, handler: F)
    where
        P: DeserializeOwned + Send + 'static,
        F: Fn(Arc<S>, P) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), String>> + Send + 'static,
    {
        self.notification_routes.insert(
            method,
            Box::new(move |state, notification| {
                let params = decode_notification_params::<P>(notification.params)
                    .map(|params| handler(state, params));
                Box::pin(async move {
                    let handler = match params {
                        Ok(handler) => handler,
                        Err(err) => return Err(err),
                    };
                    handler.await
                })
            }),
        );
    }

    pub(crate) fn request_route(&self, method: &str) -> Option<(&'static str, &RequestRoute<S>)> {
        self.request_routes
            .get_key_value(method)
            .map(|(&method, route)| (method, route))
    }

    pub(crate) fn notification_route(&self, method: &str) -> Option<&NotificationRoute<S>> {
        self.notification_routes.get(method)
    }

    pub(crate) fn request_methods(&self) -> Vec<String> {
        let mut methods = self
            .request_routes
            .keys()
            .map(|method| (*method).to_owned())
            .collect::<Vec<_>>();
        methods.sort();
        methods
    }
}

pub(crate) struct RpcClient {
    cleanup_runtime: tokio::runtime::Handle,
    write_tx: mpsc::Sender<JsonRpcOutbound>,
    pending: Arc<Mutex<HashMap<RequestId, PendingRequest>>>,
    // Shared transport state from `JsonRpcConnection`. Calls use this to fail
    // immediately when the socket closes, even if no JSON-RPC error response
    // can be delivered for their request id.
    disconnected_rx: watch::Receiver<bool>,
    closed: Arc<AtomicBool>,
    shared_call_slots: Semaphore,
    cleanup_call_slots: Semaphore,
    next_request_id: AtomicI64,
    // Per transport: a resumed logical client must not reuse an old backend snapshot.
    capability_revision: std::sync::RwLock<Option<String>>,
    transport_tasks: Vec<JoinHandle<()>>,
    transport: JsonRpcTransport,
    close_requested: CancellationToken,
    reader_task: JoinHandle<()>,
}

impl RpcClient {
    pub(crate) fn new(connection: JsonRpcConnection) -> (Self, mpsc::Receiver<RpcClientEvent>) {
        let JsonRpcConnection {
            outgoing_tx: write_tx,
            mut incoming_rx,
            disconnected_rx,
            task_handles: transport_tasks,
            transport,
        } = connection;
        let pending = Arc::new(Mutex::new(HashMap::<RequestId, PendingRequest>::new()));
        let closed = Arc::new(AtomicBool::new(false));
        // Keep one slot exclusively for an ordered terminal notification.
        let (event_tx, event_rx) = mpsc::channel(129);
        let terminal_slot = event_tx.clone().try_reserve_owned().ok();
        let close_requested = CancellationToken::new();
        let close_for_reader = close_requested.clone();
        let mut disconnected_for_reader = disconnected_rx.clone();

        let pending_for_reader = Arc::clone(&pending);
        let closed_for_reader = Arc::clone(&closed);
        let transport_for_reader = transport.clone();
        let transport_abort_handles = transport_tasks.iter().map(JoinHandle::abort_handle).collect::<Vec<_>>();
        let reader_task = tokio::spawn(async move {
            let shutdown = async move {
                tokio::select! {
                    _ = close_for_reader.cancelled() => {},
                    _ = disconnected_for_reader.wait_for(|closed| *closed) => {},
                }
            };
            tokio::pin!(shutdown);
            let mut drain_until = None;
            let mut notification_overflow = false;
            let disconnect_reason = loop {
                let event = if let Some(deadline) = drain_until {
                    if notification_overflow && Instant::now() >= deadline {
                        break None;
                    }
                    match tokio::time::timeout_at(deadline, incoming_rx.recv()).await {
                        Ok(event) => event,
                        Err(_) => break Some("exec-server terminal drain timed out".into()),
                    }
                } else {
                    tokio::select! {
                        biased;
                        _ = &mut shutdown => {
                            drain_until = Some(Instant::now() + TERMINAL_DRAIN_TIMEOUT);
                            continue;
                        }
                        event = incoming_rx.recv() => event,
                    }
                };
                let Some(event) = event else { break None };
                if notification_overflow {
                    // Separate stdio halves can report writer loss before the reader
                    // releases a received reply. Drain until both producers stop
                    // or the fixed deadline expires, retaining the overflow reason.
                    if let JsonRpcConnectionEvent::Message(
                        message @ (JSONRPCMessage::Response(_) | JSONRPCMessage::Error(_)),
                    ) = event
                    {
                        let _ = handle_server_message(&pending_for_reader, message).await;
                    }
                    continue;
                }
                match event {
                    JsonRpcConnectionEvent::Message(JSONRPCMessage::Notification(notification)) => {
                        let event = RpcClientEvent::Notification(notification);
                        if drain_until.is_some() {
                            // Shutdown must still resolve already received replies.
                            // An undrained consumer cannot block that work.
                            let _ = event_tx.try_send(event);
                        } else {
                            match event_tx.try_send(event) {
                                Ok(()) => {}
                                Err(mpsc::error::TrySendError::Full(_)) => {
                                    // A consumer may be waiting for one of these replies.
                                    // Never stall reply routing, grow an unbounded queue,
                                    // or continue on this transport after losing a notification.
                                    // Recovery replays process events or reports visible failure.
                                    notification_overflow = true;
                                    closed_for_reader.store(true, Ordering::Release);
                                    if transport_for_reader.request_accepted_drain() {
                                        drain_until = Some(Instant::now() + TERMINAL_DRAIN_TIMEOUT);
                                        continue;
                                    }
                                    drain_accepted_replies(&mut incoming_rx, &pending_for_reader).await;
                                    break None;
                                }
                                Err(mpsc::error::TrySendError::Closed(_)) => {
                                    drain_until = Some(Instant::now() + TERMINAL_DRAIN_TIMEOUT);
                                    transport_for_reader.terminate();
                                    incoming_rx.close();
                                }
                            }
                        }
                    }
                    JsonRpcConnectionEvent::Message(message) => {
                        if let Err(err) = handle_server_message(&pending_for_reader, message).await {
                            drain_accepted_replies(&mut incoming_rx, &pending_for_reader).await;
                            break Some(err);
                        }
                    }
                    JsonRpcConnectionEvent::MalformedMessage { reason, .. } => break Some(reason),
                    JsonRpcConnectionEvent::Disconnected { reason } => break reason,
                }
            };

            let disconnect_reason = if notification_overflow {
                // Transport custody gets a bounded chance to settle already
                // received replies, never a chance to resume socket input.
                for task in &transport_abort_handles {
                    task.abort();
                }
                Some("exec-server notification backlog exceeded its limit".into())
            } else {
                disconnect_reason
            };
            closed_for_reader.store(true, Ordering::Release);
            drain_pending(&pending_for_reader).await;
            transport_for_reader.terminate();
            if let Some(slot) = terminal_slot {
                slot.send(RpcClientEvent::Disconnected { reason: disconnect_reason });
            }
        });

        (
            Self {
                cleanup_runtime: tokio::runtime::Handle::current(),
                write_tx,
                pending,
                disconnected_rx,
                closed,
                shared_call_slots: Semaphore::new(MAX_IN_FLIGHT_REGULAR_CALLS),
                cleanup_call_slots: Semaphore::new(RESERVED_CLEANUP_CALLS),
                next_request_id: AtomicI64::new(1),
                capability_revision: std::sync::RwLock::new(None),
                transport_tasks,
                transport,
                close_requested,
                reader_task,
            },
            event_rx,
        )
    }

    pub(crate) fn set_capability_manifest(
        &self,
        manifest: Option<&crate::protocol::CapabilityManifest>,
    ) -> Result<(), &'static str> {
        if let Some(manifest) = manifest
            && (manifest.schema_version != crate::protocol::CAPABILITY_MANIFEST_VERSION
                || !manifest.revision.starts_with("v1:")
                || manifest.backend_id.is_empty()
                || manifest.configuration_revision.is_empty())
        {
            return Err("unsupported or invalid exec-server capability manifest");
        }
        *self
            .capability_revision
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            manifest.map(|manifest| manifest.revision.clone());
        Ok(())
    }

    pub(crate) async fn notify<P: Serialize>(
        &self,
        method: &str,
        params: &P,
    ) -> Result<(), RpcCallError> {
        let params = serde_json::to_value(params).map_err(RpcCallError::Json)?;
        if self.closed.load(Ordering::Acquire) || *self.disconnected_rx.borrow() {
            return Err(RpcCallError::Closed);
        }
        self.write_tx
            .send(
                JSONRPCMessage::Notification(JSONRPCNotification {
                    method: method.to_string(),
                    params: Some(params),
                })
                .into(),
            )
            .await
            .map_err(|_| RpcCallError::Closed)
    }

    pub(crate) fn is_disconnected(&self) -> bool {
        self.closed.load(Ordering::Acquire) || *self.disconnected_rx.borrow()
    }

    pub(crate) fn request_transport_close(&self) {
        self.closed.store(true, Ordering::Release);
        self.close_requested.cancel();
        self.transport.terminate();
        for task in &self.transport_tasks {
            task.abort();
        }
    }

    pub(crate) fn cleanup_runtime(&self) -> tokio::runtime::Handle {
        self.cleanup_runtime.clone()
    }

    pub(crate) async fn close_transport(&self) {
        self.request_transport_close();
        let _ = self.transport.terminate_and_wait().await;
        drain_pending(&self.pending).await;
    }

    // Callers keep this permit until `call_inner` returns, so an executor
    // cannot free admission early by guessing a request id and replying before
    // the request leaves the outbound queue.
    fn acquire_regular_call_slot(&self) -> Result<SemaphorePermit<'_>, RpcCallError> {
        self.shared_call_slots.try_acquire().map_err(|_| {
            RpcCallError::PendingRequestLimitExceeded {
                limit: MAX_IN_FLIGHT_REGULAR_CALLS,
            }
        })
    }

    #[tracing::instrument(
        name = "codex.exec_server.request",
        level = "info",
        skip_all,
        fields(
            otel.kind = "client",
            otel.name = method,
            method,
        )
    )]
    pub(crate) async fn call<P, T>(&self, method: &str, params: &P) -> Result<T, RpcCallError>
    where
        P: Serialize,
        T: DeserializeOwned,
    {
        let _call_slot = self.acquire_regular_call_slot()?;
        self.call_inner(
            method,
            params,
            RpcCallTimeout::None,
            RpcSubmission::for_method(method),
        )
        .await
    }

    #[tracing::instrument(
        name = "codex.exec_server.request",
        level = "info",
        skip_all,
        fields(
            otel.kind = "client",
            otel.name = method,
            method,
        )
    )]
    pub(crate) async fn call_with_timeout<P, T>(
        &self,
        method: &str,
        params: &P,
        call_timeout: Duration,
    ) -> Result<T, RpcCallError>
    where
        P: Serialize,
        T: DeserializeOwned,
    {
        let deadline = Instant::now() + call_timeout;
        let _call_slot = self.acquire_regular_call_slot()?;
        let call = self.call_inner(
            method,
            params,
            RpcCallTimeout::Before {
                deadline,
                budget: call_timeout,
            },
            RpcSubmission::for_method(method),
        );
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline) => Err(rpc_timeout(method, call_timeout)),
            result = call => {
                if Instant::now() >= deadline {
                    Err(rpc_timeout(method, call_timeout))
                } else {
                    result
                }
            }
        }
    }

    pub(crate) async fn call_for_cleanup<P, T>(
        &self,
        method: &str,
        params: &P,
        call_timeout: Duration,
    ) -> Result<T, RpcCallError>
    where
        P: Serialize,
        T: DeserializeOwned,
    {
        self.call_for_cleanup_before(method, params, Instant::now() + call_timeout)
            .await
    }

    #[tracing::instrument(
        name = "codex.exec_server.request",
        level = "info",
        skip_all,
        fields(
            otel.kind = "client",
            otel.name = method,
            method,
        )
    )]
    pub(crate) async fn call_for_cleanup_before<P, T>(
        &self,
        method: &str,
        params: &P,
        deadline: Instant,
    ) -> Result<T, RpcCallError>
    where
        P: Serialize,
        T: DeserializeOwned,
    {
        let budget = deadline.saturating_duration_since(Instant::now());
        if budget.is_zero() {
            return Err(rpc_timeout(method, budget));
        }
        let call = async {
            let _call_slot = match self.shared_call_slots.try_acquire() {
                Ok(call_slot) => call_slot,
                Err(_) => match self.cleanup_call_slots.try_acquire() {
                    Ok(call_slot) => call_slot,
                    Err(_) => {
                        // Request closure before waiting on the pending map. The
                        // reader also drains on disconnect if this wait expires.
                        self.request_transport_close();
                        drain_pending(&self.pending).await;
                        return Err(RpcCallError::Closed);
                    }
                },
            };
            self.call_inner(
                method,
                params,
                RpcCallTimeout::Before { deadline, budget },
                RpcSubmission::Independent,
            )
            .await
        };
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline) => Err(rpc_timeout(method, budget)),
            result = call => {
                if Instant::now() >= deadline {
                    Err(rpc_timeout(method, budget))
                } else {
                    result
                }
            }
        }
    }

    async fn call_inner<P, T>(
        &self,
        method: &str,
        params: &P,
        call_timeout: RpcCallTimeout,
        submission: RpcSubmission<'_>,
    ) -> Result<T, RpcCallError>
    where
        P: Serialize,
        T: DeserializeOwned,
    {
        // Keep the exhausted counter unchanged so no later call can reuse an ID.
        let request_id = RequestId::Integer(
            self.next_request_id
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |id| id.checked_add(1))
                .map_err(|_| RpcCallError::RequestIdExhausted)?,
        );
        let (response_tx, response_rx) = oneshot::channel();
        {
            let mut pending = self.pending.lock().await;
            if let RpcCallTimeout::Before { deadline, budget } = call_timeout
                && Instant::now() >= deadline
            {
                return Err(rpc_timeout(method, budget));
            }
            // Registering the pending request and checking disconnect must be
            // atomic with the reader's drain_pending path. Otherwise a call
            // can sneak in after the drain and wait forever.
            if self.closed.load(Ordering::Acquire) || *self.disconnected_rx.borrow() {
                return Err(RpcCallError::Closed);
            }
            // Cancelled calls release admission but can leave routing entries.
            // Reap only under pressure, bounding retention without scanning the
            // table on every registration.
            if pending.len() >= MAX_IN_FLIGHT_REGULAR_CALLS {
                pending.retain(|_, response_tx| !response_tx.is_closed());
            }
            pending.insert(request_id.clone(), response_tx);
        }

        let params = match serde_json::to_value(params) {
            Ok(params) => params,
            Err(err) => {
                self.pending.lock().await.remove(&request_id);
                return Err(RpcCallError::Json(err));
            }
        };
        let exchange = async {
            // Cleanup/observation of owned resources must remain possible after
            // support drift. Their handlers still validate session/handle ownership.
            let capability_revision = if matches!(
                method,
                crate::protocol::INITIALIZE_METHOD
                    | crate::protocol::CAPABILITY_MANIFEST_METHOD
                    | crate::protocol::CAPABILITY_QUERY_METHOD
                    | crate::protocol::EXEC_READ_METHOD
                    | crate::protocol::FS_READ_BLOCK_METHOD
                    | crate::protocol::EXEC_TERMINATE_METHOD
                    | crate::protocol::HTTP_REQUEST_CANCEL_METHOD
                    | crate::protocol::FS_CHECKSUM_FILE_CANCEL_METHOD
                    | crate::protocol::FS_CLOSE_METHOD
                    | crate::protocol::FS_SETTLE_PATCH_PARENTS_METHOD
            ) {
                None
            } else {
                self.capability_revision
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
            };
            let message = JSONRPCMessage::Request(JSONRPCRequest {
                id: request_id.clone(),
                method: method.to_string(),
                params: Some(params),
                trace: codex_otel::current_span_w3c_trace_context(),
                capability_revision,
            });
            let check_deadline = || match call_timeout {
                RpcCallTimeout::Before { deadline, budget } if Instant::now() >= deadline => {
                    Err(rpc_timeout(method, budget))
                }
                _ => Ok(()),
            };
            check_deadline()?;
            let permit = self
                .write_tx
                .reserve()
                .await
                .map_err(|_| RpcCallError::Closed)?;
            check_deadline()?;
            let waiter = matches!(submission, RpcSubmission::CallerBound).then(|| Arc::new(()));
            let outbound = match waiter.as_ref() {
                Some(waiter) => {
                    let deadline = match call_timeout {
                        RpcCallTimeout::None => None,
                        RpcCallTimeout::Before { deadline, .. } => Some(deadline),
                    };
                    JsonRpcOutbound::caller_bound(message, deadline, waiter)
                }
                None => message.into(),
            };
            permit.send(outbound);

            if let RpcSubmission::Tracked(submitted) = submission {
                // Tracked mutations retain their existing conservative cutoff.
                submitted.store(true, Ordering::Release);
            }

            // Do not race in-flight requests directly against the transport-close
            // watch value. The connection reader receives JSON-RPC messages and
            // the terminal disconnect event on one ordered queue, then drains any
            // still-pending requests. Awaiting this receiver preserves that order:
            // responses already read before EOF still win, and truly pending calls
            // are failed once the reader observes the disconnect.
            response_rx.await.map_err(|_| RpcCallError::Closed)?
        };

        let response = match exchange.await {
            Ok(response) => response,
            Err(error) => {
                self.pending.lock().await.remove(&request_id);
                return Err(error);
            }
        };
        serde_json::from_value(response).map_err(RpcCallError::Json)
    }

    pub(crate) async fn call_tracked_before<P: Serialize, T: DeserializeOwned>(
        &self,
        method: &str,
        params: &P,
        deadline: Instant,
        submitted: &AtomicBool,
    ) -> Result<T, RpcCallError> {
        let budget = deadline.saturating_duration_since(Instant::now());
        if budget.is_zero() {
            return Err(rpc_timeout(method, budget));
        }
        let call = async {
            let _call_slot = self.acquire_regular_call_slot()?;
            self.call_inner(
                method,
                params,
                RpcCallTimeout::Before { deadline, budget },
                RpcSubmission::Tracked(submitted),
            )
            .await
        };
        tokio::select! {
            biased;
            // Preserve a ready refusal for cleanup classification. Publication
            // has its own cutoff check and a late success must not be accepted.
            result = call => match result {
                Ok(_) if Instant::now() >= deadline => Err(rpc_timeout(method, budget)),
                result => result,
            },
            _ = tokio::time::sleep_until(deadline) => Err(rpc_timeout(method, budget)),
        }
    }

}

impl Drop for RpcClient {
    fn drop(&mut self) {
        self.transport.terminate();
        for task in &self.transport_tasks {
            task.abort();
        }
        self.reader_task.abort();
    }
}

pub(crate) fn encode_server_message(
    message: RpcServerOutboundMessage,
) -> JSONRPCMessage {
    match message {
        RpcServerOutboundMessage::Response { request_id, result } => {
            JSONRPCMessage::Response(JSONRPCResponse {
                id: request_id,
                result,
            })
        }
        RpcServerOutboundMessage::Error { request_id, error } => {
            JSONRPCMessage::Error(JSONRPCError {
                id: request_id,
                error,
            })
        }
        RpcServerOutboundMessage::UncorrelatedError(error) => {
            JSONRPCMessage::UncorrelatedError { id: (), error }
        }
        RpcServerOutboundMessage::Notification(notification) => {
            JSONRPCMessage::Notification(notification)
        }
    }
}

pub(crate) fn parse_error(message: String) -> JSONRPCErrorError {
    JSONRPCErrorError {
        code: -32700,
        data: None,
        message,
    }
}

pub(crate) fn invalid_request(message: String) -> JSONRPCErrorError {
    JSONRPCErrorError {
        code: -32600,
        data: None,
        message,
    }
}

pub(crate) fn session_already_attached(message: String) -> JSONRPCErrorError {
    JSONRPCErrorError {
        code: SESSION_ALREADY_ATTACHED_ERROR_CODE,
        data: None,
        message,
    }
}

pub(crate) fn method_not_found(message: String) -> JSONRPCErrorError {
    JSONRPCErrorError {
        code: -32601,
        data: None,
        message,
    }
}

pub(crate) fn invalid_params(message: String) -> JSONRPCErrorError {
    JSONRPCErrorError {
        code: -32602,
        data: None,
        message,
    }
}

pub(crate) fn not_found(message: String) -> JSONRPCErrorError {
    JSONRPCErrorError {
        code: -32004,
        data: None,
        message,
    }
}

pub(crate) fn internal_error(message: String) -> JSONRPCErrorError {
    JSONRPCErrorError {
        code: -32603,
        data: None,
        message,
    }
}

pub(crate) fn decode_request_params<P>(params: Option<Value>) -> Result<P, JSONRPCErrorError>
where
    P: DeserializeOwned,
{
    decode_params(params).map_err(|err| invalid_params(err.to_string()))
}

fn decode_notification_params<P>(params: Option<Value>) -> Result<P, String>
where
    P: DeserializeOwned,
{
    decode_params(params).map_err(|err| err.to_string())
}

fn decode_params<P>(params: Option<Value>) -> Result<P, serde_json::Error>
where
    P: DeserializeOwned,
{
    let params = params.unwrap_or(Value::Null);
    let retry_as_null = matches!(&params, Value::Object(map) if map.is_empty());
    match serde_json::from_value(params) {
        Ok(params) => Ok(params),
        Err(err) if retry_as_null => serde_json::from_value(Value::Null).map_err(|_| err),
        Err(err) => Err(err),
    }
}

async fn drain_accepted_replies(
    incoming: &mut mpsc::Receiver<JsonRpcConnectionEvent>,
    pending: &Mutex<HashMap<RequestId, PendingRequest>>,
) {
    incoming.close();
    for _ in 0..incoming.len() {
        if let Ok(JsonRpcConnectionEvent::Message(
            message @ (JSONRPCMessage::Response(_) | JSONRPCMessage::Error(_)),
        )) = incoming.try_recv()
        {
            let _ = handle_server_message(pending, message).await;
        }
    }
}

async fn handle_server_message(
    pending: &Mutex<HashMap<RequestId, PendingRequest>>,
    message: JSONRPCMessage,
) -> Result<(), String> {
    match message {
        JSONRPCMessage::Response(JSONRPCResponse { id, result }) => {
            if let Some(pending) = pending.lock().await.remove(&id) {
                let _ = pending.send(Ok(result));
            }
        }
        JSONRPCMessage::Error(JSONRPCError { id, error }) => {
            if let Some(pending) = pending.lock().await.remove(&id) {
                let _ = pending.send(Err(RpcCallError::Server(error)));
            }
        }
        JSONRPCMessage::UncorrelatedError { error, .. } => {
            tracing::warn!(code = error.code, "exec-server reported an uncorrelated protocol error");
        }
        JSONRPCMessage::Notification(_) => {}
        JSONRPCMessage::Request(request) => {
            return Err(format!(
                "unexpected JSON-RPC request from remote server: {}",
                request.method
            ));
        }
    }

    Ok(())
}

async fn drain_pending(pending: &Mutex<HashMap<RequestId, PendingRequest>>) {
    let pending = {
        let mut pending = pending.lock().await;
        pending
            .drain()
            .map(|(_, pending)| pending)
            .collect::<Vec<_>>()
    };
    for pending in pending {
        let _ = pending.send(Err(RpcCallError::Closed));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn plain_relay_discards_abandoned_requests_before_writing() {
        use std::task::Context;
        use std::task::Poll;

        use futures::StreamExt;
        use tokio::io::AsyncRead;
        use tokio::io::AsyncWrite;
        use tokio::io::DuplexStream;
        use tokio::io::ReadBuf;
        use tokio::sync::Notify;
        use tokio_tungstenite::WebSocketStream;
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::tungstenite::protocol::Role;

        use crate::relay::RelayFrameBodyKind;
        use crate::relay::decode_relay_message_frame;
        use crate::relay::harness_connection_from_websocket;

        // Observe actual write backpressure without consuming the first frame.
        struct ObservedSocket(DuplexStream, Arc<Notify>);
        impl AsyncRead for ObservedSocket {
            fn poll_read(
                self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                Pin::new(&mut self.get_mut().0).poll_read(cx, buf)
            }
        }
        impl AsyncWrite for ObservedSocket {
            fn poll_write(
                self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                let this = self.get_mut();
                let result = Pin::new(&mut this.0).poll_write(cx, buf);
                if result.is_pending() {
                    this.1.notify_one();
                }
                result
            }

            fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
                Pin::new(&mut self.get_mut().0).poll_flush(cx)
            }

            fn poll_shutdown(
                self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Pin::new(&mut self.get_mut().0).poll_shutdown(cx)
            }
        }

        async fn expect_queued(mut future: Pin<&mut impl Future>) {
            let first = std::future::poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await;
            assert!(
                first.is_pending(),
                "expected the RPC to queue and wait for a reply"
            );
        }

        let (local, peer) = tokio::io::duplex(1024);
        let stalled = Arc::new(Notify::new());
        let socket = WebSocketStream::from_raw_socket(
            ObservedSocket(local, Arc::clone(&stalled)),
            Role::Client,
            None,
        )
        .await;
        let mut peer = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
        let (rpc, _events) =
            RpcClient::new(harness_connection_from_websocket(socket, "fixture".into()));
        let resume = tokio::time::timeout(Duration::from_secs(5), peer.next()).await;
        let Ok(Some(Ok(Message::Binary(resume)))) = resume else {
            panic!("expected relay resume");
        };
        assert!(matches!(
            decode_relay_message_frame(&resume).unwrap().validate(),
            Ok(RelayFrameBodyKind::Resume),
        ));

        let payload = "x".repeat(64 * 1024);
        let mut writing =
            Box::pin(rpc.call::<_, Value>(crate::protocol::FS_READ_FILE_METHOD, &payload));
        expect_queued(writing.as_mut()).await;
        tokio::time::timeout(Duration::from_secs(5), stalled.notified())
            .await
            .expect("first frame backpressured inside the writer");
        drop(writing);

        let capacity = rpc.write_tx.capacity();
        let budget = Duration::from_millis(250);
        let mut expired = Box::pin(rpc.call_with_timeout::<_, Value>(
            crate::protocol::FS_READ_FILE_BOUNDED_METHOD,
            &payload,
            budget,
        ));
        let mut canceled =
            Box::pin(rpc.call::<_, Value>(crate::protocol::FS_READ_FILE_RANGE_METHOD, &payload));
        let mut mutation =
            Box::pin(rpc.call::<_, Value>(crate::protocol::FS_WRITE_FILE_METHOD, &()));
        let submitted = AtomicBool::new(false);
        let mut tracked = Box::pin(rpc.call_tracked_before::<_, Value>(
            crate::protocol::EXEC_OWNED_METHOD,
            &(),
            Instant::now() + budget,
            &submitted,
        ));
        expect_queued(expired.as_mut()).await;
        expect_queued(canceled.as_mut()).await;
        expect_queued(mutation.as_mut()).await;
        expect_queued(tracked.as_mut()).await;
        assert_eq!(
            rpc.write_tx.capacity(),
            capacity - 4,
            "all four calls queued"
        );
        drop(canceled);
        drop(mutation);
        assert!(submitted.load(Ordering::Acquire));
        let (expired, tracked) = tokio::join!(expired, tracked);
        assert!(matches!(expired, Err(RpcCallError::TimedOut { .. })));
        assert!(matches!(tracked, Err(RpcCallError::TimedOut { .. })));
        rpc.notify("fixture/end", &()).await.expect("live sentinel");

        let methods = tokio::time::timeout(Duration::from_secs(5), async {
            let mut methods = Vec::new();
            loop {
                let Some(Ok(Message::Binary(frame))) = peer.next().await else {
                    panic!("expected relay data");
                };
                let data = decode_relay_message_frame(&frame)
                    .unwrap()
                    .into_data()
                    .unwrap();
                assert_eq!(usize::try_from(data.seq).unwrap(), methods.len());
                match serde_json::from_slice::<JSONRPCMessage>(&data.payload).unwrap() {
                    JSONRPCMessage::Request(request) => {
                        if request.method == crate::protocol::FS_READ_FILE_METHOD {
                            assert_eq!(
                                request.params.as_ref().and_then(Value::as_str),
                                Some(payload.as_str())
                            );
                        }
                        methods.push(request.method);
                    }
                    JSONRPCMessage::Notification(notification)
                        if notification.method == "fixture/end" =>
                    {
                        break;
                    }
                    other => panic!("unexpected relay message: {other:?}"),
                }
            }
            methods
        })
        .await
        .expect("release and drain the actual relay writer");
        // The first frame was possibly published and must not be truncated.
        // A tracked call still uses its existing conservative settlement path.
        assert_eq!(
            methods,
            [
                crate::protocol::FS_READ_FILE_METHOD,
                crate::protocol::FS_WRITE_FILE_METHOD,
                crate::protocol::EXEC_OWNED_METHOD,
            ]
        );
    }

    #[tokio::test]
    async fn full_notification_backlog_drains_accepted_reply_before_ordered_disconnect() {
        let (outgoing_tx, mut outgoing_rx) = mpsc::channel(1);
        let (incoming_tx, incoming_rx) = mpsc::channel(256);
        let (_disconnected_tx, disconnected_rx) = watch::channel(false);
        let (rpc, mut events) = RpcClient::new(JsonRpcConnection {
            outgoing_tx,
            incoming_rx,
            disconnected_rx,
            task_handles: Vec::new(),
            transport: JsonRpcTransport::Plain,
        });
        let rpc = Arc::new(rpc);
        let caller = tokio::spawn({
            let rpc = Arc::clone(&rpc);
            async move { rpc.call::<_, usize>("fixture/read", &()).await }
        });
        let Some(JSONRPCMessage::Request(request)) =
            outgoing_rx.recv().await.map(|outbound| outbound.message)
        else {
            panic!("expected request");
        };
        // No awaits between notifications and the reply: all inputs, including the
        // reply behind the overflow, are accepted before the reader observes it.
        for sequence in 1..=129 {
            incoming_tx
                .try_send(JsonRpcConnectionEvent::Message(
                    JSONRPCMessage::Notification(JSONRPCNotification {
                        method: "fixture/event".into(),
                        params: Some(Value::from(sequence)),
                    }),
                ))
                .expect("fixture ingress capacity");
        }
        incoming_tx
            .try_send(JsonRpcConnectionEvent::Message(JSONRPCMessage::Response(
                JSONRPCResponse {
                    id: request.id,
                    result: Value::from(42),
                },
            )))
            .expect("accepted reply");
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), caller)
                .await
                .expect("reply without draining notifications")
                .expect("caller task")
                .expect("reply"),
            42,
        );
        for sequence in 1..=128 {
            let Some(RpcClientEvent::Notification(notification)) = events.recv().await else {
                panic!("expected notification {sequence}");
            };
            assert_eq!(notification.params, Some(Value::from(sequence)));
        }
        let Some(RpcClientEvent::Disconnected { reason }) = events.recv().await else {
            panic!("expected ordered terminal notification");
        };
        assert_eq!(
            reason.as_deref(),
            Some("exec-server notification backlog exceeded its limit")
        );
        assert!(rpc.is_disconnected());
    }
}
