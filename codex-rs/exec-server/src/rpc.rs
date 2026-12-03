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
    write_tx: mpsc::Sender<JSONRPCMessage>,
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
        let reader_task = tokio::spawn(async move {
            let shutdown = async move {
                tokio::select! {
                    _ = close_for_reader.cancelled() => {},
                    _ = disconnected_for_reader.wait_for(|closed| *closed) => {},
                }
            };
            tokio::pin!(shutdown);
            let mut drain_until = None;
            let disconnect_reason = loop {
                let event = if let Some(deadline) = drain_until {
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
                match event {
                    JsonRpcConnectionEvent::Message(JSONRPCMessage::Notification(notification)) => {
                        let event = RpcClientEvent::Notification(notification);
                        if drain_until.is_some() {
                            // Shutdown must still resolve already received replies.
                            // An undrained consumer cannot block that work.
                            let _ = event_tx.try_send(event);
                        } else {
                            tokio::select! {
                                biased;
                                result = event_tx.reserve() => match result {
                                    Ok(slot) => slot.send(event),
                                    Err(_) => {
                                        drain_until = Some(Instant::now() + TERMINAL_DRAIN_TIMEOUT);
                                        transport_for_reader.terminate();
                                        incoming_rx.close();
                                    }
                                },
                                _ = &mut shutdown => {
                                    drain_until = Some(Instant::now() + TERMINAL_DRAIN_TIMEOUT);
                                    let _ = event_tx.try_send(event);
                                }
                            }
                        }
                    }
                    JsonRpcConnectionEvent::Message(message) => {
                        if let Err(err) = handle_server_message(&pending_for_reader, message).await {
                            // Drain only the replies already queued before this protocol
                            // failure; concurrent input must not extend the drain.
                            incoming_rx.close();
                            let accepted = incoming_rx.len();
                            for _ in 0..accepted {
                                if let Ok(JsonRpcConnectionEvent::Message(
                                    message @ (JSONRPCMessage::Response(_)
                                    | JSONRPCMessage::Error(_)),
                                )) = incoming_rx.try_recv()
                                {
                                    let _ = handle_server_message(&pending_for_reader, message).await;
                                }
                            }
                            break Some(err);
                        }
                    }
                    JsonRpcConnectionEvent::MalformedMessage { reason, .. } => break Some(reason),
                    JsonRpcConnectionEvent::Disconnected { reason } => break reason,
                }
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
            .send(JSONRPCMessage::Notification(JSONRPCNotification {
                method: method.to_string(),
                params: Some(params),
            }))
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
        self.call_inner(method, params, RpcCallTimeout::None, None)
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
            method, params, RpcCallTimeout::Before { deadline, budget: call_timeout }, None,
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
                None,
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
        submitted: Option<&AtomicBool>,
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
            if let RpcCallTimeout::Before { deadline, budget } = call_timeout {
                if Instant::now() >= deadline {
                    return Err(rpc_timeout(method, budget));
                }
                let permit = self
                    .write_tx
                    .reserve()
                    .await
                    .map_err(|_| RpcCallError::Closed)?;
                if Instant::now() >= deadline {
                    return Err(rpc_timeout(method, budget));
                }
                permit.send(message);
            } else {
                self.write_tx
                    .send(message)
                    .await
                    .map_err(|_| RpcCallError::Closed)?;
            }

            if let Some(submitted) = submitted {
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
                Some(submitted),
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

