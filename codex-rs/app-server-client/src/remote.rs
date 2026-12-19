/*
This module implements the remote app-server client transport.

It owns the remote connection lifecycle, including the initialize/initialized
handshake, JSON-RPC request/response routing, server-request resolution, and
notification streaming. Remote connections always carry WebSocket frames, over
either TCP WebSocket URLs or local Unix sockets. The rest of the crate uses the
same `AppServerEvent` surface for both in-process and remote transports, so
callers such as the TUI can switch between them without changing their
higher-level session logic.
*/

mod endpoint;
mod events;
mod initialize;
mod worker;

pub use endpoint::RemoteAppServerEndpoint;
use endpoint::connect_unix_socket_endpoint;
use endpoint::connect_websocket_endpoint;

use events::BudgetedRemoteEvent;
use events::PendingRemoteEvents;
use initialize::initialize_remote_connection;
use worker::spawn_remote_worker;

use std::io::Error as IoError;
use std::io::ErrorKind;
use std::io::Result as IoResult;
use std::time::Duration;

use crate::AppServerEvent;
use crate::AppServerInitializeResponse;
use crate::RequestResult;
use crate::SHUTDOWN_TIMEOUT;
use crate::TypedRequestError;
use codex_app_server_protocol_types::ClientNotification;
use codex_app_server_protocol_types::ClientRequest;
use codex_app_server_protocol_types::InitializeParams;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::JSONRPCNotification;
use codex_app_server_protocol_types::JSONRPCRequest;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::Result as JsonRpcResult;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde::de::DeserializeOwned;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;

// Keep the original tracing target across remote transport submodules.
const REMOTE_LOG_TARGET: &str = module_path!();
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(10);
const REMOTE_APP_SERVER_MAX_WEBSOCKET_MESSAGE_SIZE: usize = 128 << 20;
const METHOD_NOT_FOUND_ERROR_CODE: i64 = -32601;
const INVALID_PARAMS_ERROR_CODE: i64 = -32602;

#[derive(Debug, Clone)]
pub struct RemoteAppServerConnectArgs {
    pub endpoint: RemoteAppServerEndpoint,
    pub client_name: String,
    pub client_version: String,
    pub experimental_api: bool,
    pub mcp_server_openai_form_elicitation: bool,
    pub opt_out_notification_methods: Vec<String>,
    /// Whether completed file changes should carry settled before/after file bodies.
    pub file_change_effects: bool,
    /// Capacity for command/event queues and dispatched requests awaiting replies
    /// (clamped to at least one). Excess requests receive a retryable overload error.
    /// Zero selects one. Startup rejects capacities above Tokio's MAX_PERMITS.
    pub channel_capacity: usize,
}
impl RemoteAppServerConnectArgs {
    pub(crate) fn initialize_params(&self) -> InitializeParams {
        crate::initialize_params(
            &self.client_name,
            &self.client_version,
            self.experimental_api,
            self.mcp_server_openai_form_elicitation,
            &self.opt_out_notification_methods,
            self.file_change_effects,
        )
    }
}

type RemoteResponseSender = oneshot::Sender<IoResult<RequestResult>>;

enum RemoteClientCommand {
    Request {
        request: Box<JSONRPCRequest>,
        response_tx: RemoteResponseSender,
    },
    Notify {
        notification: ClientNotification,
        response_tx: oneshot::Sender<IoResult<()>>,
    },
    ResolveServerRequest {
        request_id: RequestId,
        result: JsonRpcResult,
        response_tx: oneshot::Sender<IoResult<()>>,
    },
    RejectServerRequest {
        request_id: RequestId,
        error: JSONRPCErrorError,
        response_tx: oneshot::Sender<IoResult<()>>,
    },
    Shutdown {
        completed_tx: oneshot::Sender<()>,
    },
}

impl RemoteClientCommand {
    /// Drop requests cancelled while waiting in the bounded command channel so
    /// stale work cannot delay newer requests or reach the remote app-server.
    fn is_abandoned_request(&self) -> bool {
        matches!(
            self,
            Self::Request { response_tx, .. } if response_tx.is_closed()
        )
    }
}

pub struct RemoteAppServerClient {
    command_tx: mpsc::Sender<RemoteClientCommand>,
    event_rx: mpsc::Receiver<BudgetedRemoteEvent>,
    pending_events: PendingRemoteEvents,
    initialize_response: AppServerInitializeResponse,
    worker_handle: tokio::task::JoinHandle<IoResult<()>>,
    force_shutdown: tokio_util::sync::CancellationToken,
}

#[derive(Clone)]
pub struct RemoteAppServerRequestHandle {
    command_tx: mpsc::Sender<RemoteClientCommand>,
}

impl RemoteAppServerClient {
    pub async fn connect(args: RemoteAppServerConnectArgs) -> IoResult<Self> {
        let channel_capacity = args.channel_capacity.max(1);
        if channel_capacity > tokio::sync::Semaphore::MAX_PERMITS {
            return Err(IoError::new(ErrorKind::InvalidInput, "channel_capacity exceeds Tokio's permit limit"));
        }
        let initialize_params = args.initialize_params();
        match args.endpoint {
            RemoteAppServerEndpoint::WebSocket {
                websocket_url,
                auth_token,
            } => {
                let (endpoint, stream) =
                    connect_websocket_endpoint(websocket_url, auth_token).await?;
                Self::connect_with_stream(
                    channel_capacity,
                    endpoint,
                    stream,
                    initialize_params,
                    None,
                )
                .await
            }
            RemoteAppServerEndpoint::UnixSocket { socket_path } => {
                let (endpoint, stream) = connect_unix_socket_endpoint(socket_path).await?;
                Self::connect_with_stream(
                    channel_capacity,
                    endpoint,
                    stream,
                    initialize_params,
                    None,
                )
                .await
            }
            RemoteAppServerEndpoint::DiscoveredUnixSocket {
                socket_path,
                expected_home,
            } => {
                let (endpoint, stream) = connect_unix_socket_endpoint(socket_path).await?;
                Self::connect_with_stream(
                    channel_capacity,
                    endpoint,
                    stream,
                    initialize_params,
                    Some(expected_home),
                )
                .await
            }
        }
    }

    pub fn server_version(&self) -> Option<&str> {
        self.initialize_response.server_version()
    }

    pub fn codex_home(&self) -> Option<&str> {
        self.initialize_response.codex_home()
    }

    pub fn initialize_response(&self) -> &AppServerInitializeResponse {
        &self.initialize_response
    }

    async fn connect_with_stream<S>(
        channel_capacity: usize,
        endpoint: String,
        stream: WebSocketStream<S>,
        initialize_params: InitializeParams,
        expected_home: Option<AbsolutePathBuf>,
    ) -> IoResult<Self>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let mut stream = stream;
        let (pending_events, initialize_response) = initialize_remote_connection(
            &mut stream,
            &endpoint,
            initialize_params,
            channel_capacity,
            INITIALIZE_TIMEOUT,
            expected_home.as_ref(),
        )
        .await?;

        let (command_tx, command_rx) = mpsc::channel::<RemoteClientCommand>(channel_capacity);
        let (event_tx, event_rx) = mpsc::channel::<BudgetedRemoteEvent>(channel_capacity);
        let event_budget = pending_events.budget.clone();
        let force_shutdown = tokio_util::sync::CancellationToken::new();
        let worker_shutdown = force_shutdown.clone();
        let worker_handle = spawn_remote_worker(
            stream,
            channel_capacity,
            endpoint,
            event_budget,
            event_tx,
            command_rx,
            worker_shutdown,
        );

        Ok(Self {
            command_tx,
            event_rx,
            pending_events,
            initialize_response,
            worker_handle,
            force_shutdown,
        })
    }

    pub fn request_handle(&self) -> RemoteAppServerRequestHandle {
        RemoteAppServerRequestHandle {
            command_tx: self.command_tx.clone(),
        }
    }

    pub async fn request(&self, request: ClientRequest) -> IoResult<RequestResult> {
        self.request_handle().request(request).await
    }

    pub async fn request_typed<T>(&self, request: ClientRequest) -> Result<T, TypedRequestError>
    where
        T: DeserializeOwned,
    {
        self.request_handle().request_typed(request).await
    }

    pub async fn notify(&self, notification: ClientNotification) -> IoResult<()> {
        let (response_tx, response_rx) = oneshot::channel();
        self.command_tx
            .send(RemoteClientCommand::Notify {
                notification,
                response_tx,
            })
            .await
            .map_err(|_| {
                IoError::new(
                    ErrorKind::BrokenPipe,
                    "remote app-server worker channel is closed",
                )
            })?;
        response_rx.await.map_err(|_| {
            IoError::new(
                ErrorKind::BrokenPipe,
                "remote app-server notify channel is closed",
            )
        })?
    }

    pub async fn resolve_server_request(
        &self,
        request_id: RequestId,
        result: JsonRpcResult,
    ) -> IoResult<()> {
        let (response_tx, response_rx) = oneshot::channel();
        self.command_tx
            .send(RemoteClientCommand::ResolveServerRequest {
                request_id,
                result,
                response_tx,
            })
            .await
            .map_err(|_| {
                IoError::new(
                    ErrorKind::BrokenPipe,
                    "remote app-server worker channel is closed",
                )
            })?;
        response_rx.await.map_err(|_| {
            IoError::new(
                ErrorKind::BrokenPipe,
                "remote app-server resolve channel is closed",
            )
        })?
    }

    pub async fn reject_server_request(
        &self,
        request_id: RequestId,
        error: JSONRPCErrorError,
    ) -> IoResult<()> {
        let (response_tx, response_rx) = oneshot::channel();
        self.command_tx
            .send(RemoteClientCommand::RejectServerRequest {
                request_id,
                error,
                response_tx,
            })
            .await
            .map_err(|_| {
                IoError::new(
                    ErrorKind::BrokenPipe,
                    "remote app-server worker channel is closed",
                )
            })?;
        response_rx.await.map_err(|_| {
            IoError::new(
                ErrorKind::BrokenPipe,
                "remote app-server reject channel is closed",
            )
        })?
    }

    pub async fn next_event(&mut self) -> Option<AppServerEvent> {
        if let Some(event) = self.pending_events.pop_front() {
            return Some(event.event);
        }
        self.event_rx.recv().await.map(|event| event.event)
    }

    pub async fn shutdown(self) -> IoResult<()> {
        // Cleanup custody is independent of cancellation of the public waiter.
        tokio::spawn(self.shutdown_owned()).await
            .map_err(|error| IoError::other(format!("remote shutdown owner failed: {error}")))?
    }

    async fn shutdown_owned(self) -> IoResult<()> {
        let Self { command_tx, event_rx, pending_events: _pending_events,
            initialize_response: _initialize_response, mut worker_handle, force_shutdown } = self;
        let mut event_rx = Some(event_rx);
        let (completed_tx, completed_rx) = oneshot::channel();
        let result = timeout(SHUTDOWN_TIMEOUT, async {
            let completion = if command_tx.send(RemoteClientCommand::Shutdown { completed_tx }).await.is_ok() {
                completed_rx.await.map_err(|_| IoError::new(ErrorKind::BrokenPipe, "remote close receipt dropped"))
            } else {
                Err(IoError::new(ErrorKind::BrokenPipe, "remote shutdown command channel closed"))
            };
            drop(event_rx.take());
            let joined = (&mut worker_handle).await.map_err(|error| IoError::other(format!("remote coordinator failed: {error}")))?;
            joined.and(completion)
        }).await;
        match result {
            Ok(result) => result,
            Err(_) => {
                // The coordinator owns abort-and-join of its writer. Never abort
                // that owner and mistake a dropped nested handle for joined cleanup.
                force_shutdown.cancel();
                drop(event_rx.take());
                worker_handle.await.map_err(|error| IoError::other(format!("remote coordinator failed during forced shutdown: {error}")))??;
                Err(IoError::new(ErrorKind::TimedOut, "remote shutdown required forced closure after graceful deadline"))
            }
        }
    }
}

impl RemoteAppServerRequestHandle {
    pub async fn request(&self, request: ClientRequest) -> IoResult<RequestResult> {
        self.request_json_rpc(jsonrpc_request_from_client_request(request)?)
            .await
    }

    pub async fn request_json_rpc(&self, request: JSONRPCRequest) -> IoResult<RequestResult> {
        let (response_tx, response_rx) = oneshot::channel();
        self.command_tx
            .send(RemoteClientCommand::Request {
                request: Box::new(request),
                response_tx,
            })
            .await
            .map_err(|_| {
                IoError::new(
                    ErrorKind::BrokenPipe,
                    "remote app-server worker channel is closed",
                )
            })?;
        response_rx.await.map_err(|_| {
            IoError::new(
                ErrorKind::BrokenPipe,
                "remote app-server request channel is closed",
            )
        })?
    }

    pub async fn request_typed<T>(&self, request: ClientRequest) -> Result<T, TypedRequestError>
    where
        T: DeserializeOwned,
    {
        let method = request.method_name().to_string();
        crate::decode_typed_response(method, self.request(request).await)
    }
}

fn jsonrpc_request_from_client_request(request: ClientRequest) -> IoResult<JSONRPCRequest> {
    let mut request = JSONRPCRequest::try_from(request)
        .map_err(|err| IoError::new(ErrorKind::InvalidInput, err))?;
    request.trace = codex_otel::current_span_w3c_trace_context();
    Ok(request)
}

fn jsonrpc_notification_from_client_notification(
    notification: ClientNotification,
) -> JSONRPCNotification {
    match JSONRPCNotification::try_from(notification) {
        Ok(notification) => notification,
        Err(err) => panic!("client notification should encode as JSON-RPC notification: {err}"),
    }
}
