//! The in-process client facade (its worker loop is covered by a phase plan).

mod events;
mod start_args;

use events::ForwardEventResult;
use events::QueuedClientEvent;
use events::forward_in_process_event;

use super::AppServerInitializeResponse;
use super::RequestResult;
use super::SHUTDOWN_TIMEOUT;
use super::TypedRequestError;
use super::command::CONTROL_REQUEST_CAPACITY;
use super::command::ClientAction;
use super::command::ClientCommand;
use super::command::CommandSender;
use std::io::Error as IoError;
use std::io::ErrorKind;
use std::io::Result as IoResult;
use std::sync::Arc;
use codex_app_server::in_process::InProcessServerEvent;
use codex_app_server_protocol_types::ClientNotification;
use codex_app_server_protocol_types::ClientRequest;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::Result as JsonRpcResult;
use codex_app_server_protocol_types::ServerNotification;
use serde::de::DeserializeOwned;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
pub use start_args::InProcessClientStartArgs;

struct InProcessRequest {
    request: Box<ClientRequest>,
    trace: Option<codex_protocol::protocol::W3cTraceContext>,
}

type InProcessCommand = ClientCommand<InProcessRequest, IoResult<()>>;

/// Async facade over the in-process app-server runtime.
///
/// This type owns a worker task that bridges between:
/// - caller-facing async `mpsc` channels used by exec
/// - [`codex_app_server::in_process::InProcessClientHandle`], which speaks to
///   the embedded `MessageProcessor`
///
/// The facade intentionally preserves the server's request/notification/event
/// model instead of exposing direct core runtime handles. That keeps in-process
/// callers aligned with app-server behavior while still avoiding a process
/// boundary.
pub struct InProcessAppServerClient {
    observation_id: u64,
    command_tx: CommandSender<InProcessCommand>,
    event_rx: mpsc::Receiver<QueuedClientEvent>,
    initialize_response: AppServerInitializeResponse,
    worker_handle: tokio::task::JoinHandle<IoResult<()>>,
}

#[derive(Clone)]
pub struct InProcessAppServerRequestHandle {
    command_tx: CommandSender<InProcessCommand>,
}

impl InProcessAppServerClient {
    /// Starts the in-process runtime and facade worker task.
    ///
    /// The returned client is ready for requests and event consumption. If the
    /// internal event queue is saturated later, server requests are rejected
    /// with overload error instead of being silently dropped.
    pub async fn start(args: InProcessClientStartArgs) -> IoResult<Self> {
        let channel_capacity = args.channel_capacity.max(1);
        let mut handle =
            codex_app_server::in_process::start(args.into_runtime_start_args()).await?;
        let initialize_response = handle
            .initialize_response()
            .cloned()
            .map(AppServerInitializeResponse::from_json)
            .ok_or_else(|| IoError::new(ErrorKind::InvalidData, "missing initialize response"))?;
        let request_sender = handle.sender();
        let (command_tx, mut command_rx) =
            CommandSender::<InProcessCommand>::channel("in-process", channel_capacity);
        let (event_tx, event_rx) = mpsc::channel::<QueuedClientEvent>(channel_capacity);

        let worker_handle = tokio::spawn(async move {
            let mut shutdown_ack = None;
            let mut skipped_events = 0usize;
            let mut pending_delivery = std::collections::VecDeque::new();
            let mut forwarding = tokio::task::JoinSet::new();
            let ordinary_slots = std::sync::Arc::new(tokio::sync::Semaphore::new(channel_capacity));
            let control_slots = Arc::new(tokio::sync::Semaphore::new(CONTROL_REQUEST_CAPACITY));
            loop {
                tokio::select! {
                    // A retained request handle cannot keep an input-capable
                    // runtime alive after its only event consumer has gone away.
                    _ = event_tx.closed() => break,
                    permit = event_tx.reserve(), if !pending_delivery.is_empty() || skipped_events > 0 => {
                        match permit {
                            Ok(permit) => {
                                if let Some(event) = pending_delivery.pop_front() {
                                    permit.send(event);
                                } else {
                                    permit.send(QueuedClientEvent::new(InProcessServerEvent::Lagged { skipped: std::mem::take(&mut skipped_events) }));
                                }
                            }
                            Err(_) => {
                                break;
                            }
                        }
                    }
                    _ = forwarding.join_next(), if !forwarding.is_empty() => {}
                    command = command_rx.recv() => {
                        match command {
                            Some(command) if command.is_abandoned_request() => {}
                            Some(ClientCommand::Request {
                                request: InProcessRequest { request, trace },
                                response_tx,
                            }) => {
                                let control = request.is_control();
                                let slot = std::sync::Arc::clone(if control { &control_slots } else { &ordinary_slots }).try_acquire_owned();
                                let Ok(slot) = slot else {
                                    let _ = response_tx.send(Ok(Err(codex_app_server_protocol_types::overloaded_error(
                                        codex_app_server_protocol_types::OverloadReason::InFlightTaskCapacity,
                                        "in-process facade request capacity reached",
                                    ))));
                                    continue;
                                };
                                let request_sender = request_sender.clone();
                                // Request waits happen on a tracked bounded task so
                                // this loop can keep draining runtime events
                                // while the request is blocked on client input.
                                forwarding.spawn(async move {
                                    let _slot = slot;
                                    let result = request_sender.request_with_trace(*request, trace).await;
                                    let _ = response_tx.send(result);
                                });
                            }
                            Some(ClientCommand::Action { action, response_tx }) => {
                                let result = match action {
                                    ClientAction::Notify(notification) => request_sender.notify(notification),
                                    ClientAction::Resolve { request_id, result } => {
                                        request_sender.respond_to_server_request(request_id, result)
                                    }
                                    ClientAction::Reject { request_id, error } => {
                                        request_sender.fail_server_request(request_id, error)
                                    }
                                };
                                let _ = response_tx.send(result);
                            }
                            Some(ClientCommand::Shutdown { response_tx }) => {
                                shutdown_ack = Some(response_tx);
                                break;
                            }
                            None => {
                                break;
                            }
                        }
                    }
                    event = handle.next_event(), if pending_delivery.is_empty() => {
                        let Some(event) = event else {
                            break;
                        };
                        match forward_in_process_event(
                            &event_tx,
                            &mut pending_delivery,
                            &mut skipped_events,
                            event,
                            |request| {
                                let _ = request_sender.fail_server_request(
                                    request.id().clone(),
                                    codex_app_server_protocol_types::overloaded_error(
                                        codex_app_server_protocol_types::OverloadReason::InProcessAppServerEventQueue,
                                        "in-process app-server event queue is full",
                                    ),
                                );
                            },
                        ) {
                            ForwardEventResult::Continue => {
                            }
                            ForwardEventResult::DisableStream => {
                                break;
                            }
                        }
                    }
                }
            }
            // Retire facade admission before joining the existing runtime owner.
            // Closing unread runtime events fails outstanding interactions and
            // preserves custody of committed work through graceful shutdown.
            command_rx.close();
            drop(command_rx);
            let mut result = handle.shutdown_until_complete().await;
            while let Some(joined) = forwarding.join_next().await {
                if let Err(error) = joined && result.is_ok() {
                    result = Err(IoError::other(format!("in-process request forwarder failed: {error}")));
                }
            }
            if let Some(response_tx) = shutdown_ack {
                let _ = response_tx.send(result.as_ref().map(|_| ()).map_err(|error| {
                    IoError::new(error.kind(), error.to_string())
                }));
            }
            result
        });

        let observation_id = codex_protocol::timing::client_probe::instance();
        codex_protocol::timing::client_probe::record(110, observation_id, 0, 0, 0, [0; 4]);
        Ok(Self {
            observation_id,
            command_tx,
            event_rx,
            initialize_response,
            worker_handle,
        })
    }

    pub fn initialize_response(&self) -> &AppServerInitializeResponse {
        &self.initialize_response
    }

    pub fn request_handle(&self) -> InProcessAppServerRequestHandle {
        InProcessAppServerRequestHandle {
            command_tx: self.command_tx.clone(),
        }
    }

    /// Sends a typed client request and returns raw JSON-RPC result.
    ///
    /// Callers that expect a concrete response type should usually prefer
    /// [`request_typed`](Self::request_typed).
    pub async fn request(&self, request: ClientRequest) -> IoResult<RequestResult> {
        self.request_handle().request(request).await
    }

    /// Sends a typed client request and decodes the successful response body.
    ///
    /// This still deserializes from a JSON value produced by app-server's
    /// JSON-RPC result envelope. Because the caller chooses `T`, `Deserialize`
    /// failures indicate an internal request/response mismatch at the call site
    /// (or an in-process bug), not transport skew from an external client.
    pub async fn request_typed<T>(&self, request: ClientRequest) -> Result<T, TypedRequestError>
    where
        T: DeserializeOwned,
    {
        self.request_handle().request_typed(request).await
    }

    /// Sends a typed client notification.
    pub async fn notify(&self, notification: ClientNotification) -> IoResult<()> {
        self.command_tx.action(ClientAction::Notify(notification)).await
    }

    /// Resolves a pending server request.
    ///
    /// This should only be called with request IDs obtained from the current
    /// client's event stream.
    pub async fn resolve_server_request(
        &self,
        request_id: RequestId,
        result: JsonRpcResult,
    ) -> IoResult<()> {
        self.command_tx
            .action(ClientAction::Resolve { request_id, result })
            .await
    }

    /// Rejects a pending server request with JSON-RPC error payload.
    pub async fn reject_server_request(
        &self,
        request_id: RequestId,
        error: JSONRPCErrorError,
    ) -> IoResult<()> {
        self.command_tx
            .action(ClientAction::Reject { request_id, error })
            .await
    }

    /// Returns the next in-process event, or `None` when worker exits.
    ///
    /// Callers are expected to drain this stream promptly. If they fall behind,
    /// the worker emits [`InProcessServerEvent::Lagged`] markers and may reject
    /// pending server requests rather than letting approval flows hang.
    pub async fn next_event(&mut self) -> Option<InProcessServerEvent> {
        self.next_event_with_observation().await.map(|(event, _)| event)
    }

    /// Preserve the receipt with the exact output revision through UI dequeue
    /// and paint. The library never substitutes notification handling for paint.
    pub async fn next_event_with_observation(&mut self) -> Option<(InProcessServerEvent,
        Option<codex_protocol::timing::observations::ClientRenderReceipt>)> {
        let queued = self.event_rx.recv().await?;
        let event = queued.event;
        if codex_protocol::timing::client_probe::enabled()
            && let InProcessServerEvent::ServerNotification(ServerNotification::Warning(warning)) = &event
        {
            use codex_protocol::timing::client_probe::{key, record};
            record(121, self.observation_id, warning.thread_id.as_deref().map(key).unwrap_or(0),
                0, key(&warning.message), [1, 0, 0, 0]);
        }
        let receipt = queued.receipt.map(|receipt| { receipt.dequeued(); *receipt });
        Some((event, receipt))
    }

    /// Shuts down worker and in-process runtime with bounded wait.
    ///
    /// Timeout stops observation, not custody of committed runtime work.
    pub async fn shutdown(self) -> IoResult<()> {
        let owner = tokio::spawn(self.shutdown_owned());
        tokio::time::timeout(SHUTDOWN_TIMEOUT, owner)
            .await
            .map_err(|_| {
                IoError::new(
                    ErrorKind::TimedOut,
                    "in-process shutdown remains owned and pending",
                )
            })?
            .map_err(|error| IoError::other(format!("in-process shutdown owner failed: {error}")))?
    }

    /// Waits for the actual cleanup owner without an observer timeout.
    /// Executable adapters must keep their runtime alive through this barrier.
    pub async fn shutdown_until_complete(self) -> IoResult<()> {
        self.shutdown_owned().await
    }

    async fn shutdown_owned(self) -> IoResult<()> {
        let Self {
            observation_id,
            command_tx,
            event_rx,
            initialize_response: _initialize_response,
            worker_handle,
        } = self;
        codex_protocol::timing::client_probe::record(111, observation_id, 0, 0, 0, [0; 4]);
        // Drop the caller-facing receiver before asking the worker to shut
        // down. That unblocks any pending must-deliver `event_tx.send(..)`
        // so the worker can reach `handle.shutdown()` instead of timing out
        // and getting aborted with the runtime still attached.
        drop(event_rx);
        let (response_tx, response_rx) = oneshot::channel();
        // Only the public observer has a deadline. This retained owner keeps
        // shutdown intent alive even while command admission is blocked.
        if command_tx.send_shutdown(response_tx).await {
            let _ = response_rx.await;
        }
        drop(command_tx);
        // Event-consumer closure may beat the queued command. The joined worker
        // result still confirms runtime cleanup (or propagates its real failure).
        let result = worker_handle
            .await
            .map_err(|error| IoError::other(format!("in-process facade worker failed: {error}")))?;
        codex_protocol::timing::client_probe::record(112, observation_id, 0, 0, 0, [u64::from(result.is_ok()), 0, 0, 0]);
        result
    }
}

impl InProcessAppServerRequestHandle {
    pub async fn request(&self, request: ClientRequest) -> IoResult<RequestResult> {
        self.command_tx
            .request(InProcessRequest {
                request: Box::new(request),
                trace: codex_otel::current_span_w3c_trace_context(),
            })
            .await
    }

    pub async fn request_typed<T>(&self, request: ClientRequest) -> Result<T, TypedRequestError>
    where
        T: DeserializeOwned,
    {
        crate::request_typed(request, |request| self.request(request)).await
    }
}
