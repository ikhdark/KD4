//! In-process app-server runtime host for local embedders.
//!
//! This module runs the existing [`MessageProcessor`](codex_app_server_handlers::MessageProcessor)
//! and outbound routing logic on Tokio tasks, but replaces socket/stdio transports
//! with bounded in-memory channels. The intent is to preserve app-server semantics
//! while avoiding a process boundary for CLI surfaces that run in the same process.
//!
//! # Lifecycle
//!
//! 1. Construct runtime state with [`InProcessStartArgs`].
//! 2. Call [`start`], which performs the `initialize` / `initialized` handshake
//!    internally and returns a ready-to-use [`InProcessClientHandle`].
//! 3. Obtain an [`InProcessClientSender`] from [`InProcessClientHandle::sender`]
//!    for requests and notifications, and consume events via
//!    [`InProcessClientHandle::next_event`].
//! 4. Terminate with [`InProcessClientHandle::shutdown`].
//!
//! # Transport model
//!
//! The runtime is transport-local but not protocol-free. Incoming requests are
//! typed [`ClientRequest`] values, yet responses still come back through the
//! same JSON-RPC result envelope that `MessageProcessor` uses for stdio and
//! websocket transports. This keeps in-process behavior aligned with
//! app-server rather than creating a second execution contract.
//!
//! # Backpressure
//!
//! Command submission uses `try_send` and can return `WouldBlock`. Transcript
//! and terminal notifications wait for event-channel capacity, while explicitly
//! best-effort notifications may be dropped under saturation. Server requests
//! are never silently abandoned: if they cannot be queued they are failed back
//! into `MessageProcessor` with overload or internal errors so approval flows do
//! not hang indefinitely.
//!
//! # Relationship to `codex-app-server-client`
//!
//! This module provides the low-level runtime handle ([`InProcessClientHandle`]).
//! Higher-level callers (TUI, exec) should go through `codex-app-server-client`,
//! which wraps this module behind a worker task with async request/response
//! helpers, surface-specific startup policy, and bounded shutdown.

mod runtime;

use std::io::Error as IoError;
use std::io::ErrorKind;
use std::io::Result as IoResult;
use std::sync::Arc;
use std::time::Duration;

use crate::transport::CHANNEL_CAPACITY;
use codex_app_server_protocol_types::ClientNotification;
use codex_app_server_protocol_types::ClientRequest;
use codex_app_server_protocol_types::ConfigWarningNotification;
use codex_app_server_protocol_types::InitializeParams;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::Result;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ServerRequest;
use codex_app_server_protocol_types::server_notification_requires_delivery;
use codex_app_server_transport::ControlReserveSender;
use codex_app_server_transport::MAX_CONTROL_REQUEST_BYTES;
use codex_arg0::Arg0DispatchPaths;
use codex_config::CloudConfigBundleLoader;
use codex_config::LoaderOverrides;
use codex_config::ThreadConfigLoader;
use codex_core::check_execpolicy_for_warnings;
use codex_core::config::Config;
use codex_exec_server::EnvironmentManager;
use codex_feedback::CodexFeedback;
use codex_protocol::protocol::SessionSource;
pub use codex_rollout::StateDbHandle;
pub use codex_state::log_db::LogDbLayer;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use toml::Value as TomlValue;
use tracing::warn;

const TRACE_TARGET: &str = module_path!();
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const CONTROL_REQUEST_CAPACITY: usize = 8;
/// Default bounded channel capacity for in-process runtime queues.
pub const DEFAULT_IN_PROCESS_CHANNEL_CAPACITY: usize = CHANNEL_CAPACITY;

type PendingClientRequestResponse = std::result::Result<Result, JSONRPCErrorError>;

enum ServerRequestDeliveryError {
    Full(Box<ServerRequest>),
    Closed(Box<ServerRequest>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NotificationDelivery {
    Delivered,
    Dropped,
    Closed,
}

fn in_process_request_is_control(request: &ClientRequest) -> bool {
    request.is_control()
        && codex_app_server_transport::serialized_request_bytes_up_to(request, MAX_CONTROL_REQUEST_BYTES)
            <= MAX_CONTROL_REQUEST_BYTES
}

async fn forward_server_notification(
    event_tx: &mpsc::Sender<InProcessServerEvent>,
    skipped_events: &mut usize,
    notification: ServerNotification,
) -> NotificationDelivery {
    let requires_delivery = server_notification_requires_delivery(&notification);
    if requires_delivery {
        if *skipped_events > 0 {
            if event_tx
                .send(InProcessServerEvent::Lagged { skipped: *skipped_events })
                .await
                .is_err()
            {
                return NotificationDelivery::Closed;
            }
            *skipped_events = 0;
        }
        return if event_tx
            .send(InProcessServerEvent::ServerNotification(notification))
            .await
            .is_ok()
        {
            NotificationDelivery::Delivered
        } else {
            NotificationDelivery::Closed
        };
    }

    // Reserve the actual event first. An advisory marker must not permanently
    // consume the only slot after one transient drop.
    let permit = match event_tx.try_reserve() {
        Ok(permit) => permit,
        Err(mpsc::error::TrySendError::Full(_)) => {
            if *skipped_events == 0 {
                warn!("dropping in-process server notifications (queue full)");
            }
            *skipped_events = skipped_events.saturating_add(1);
            return NotificationDelivery::Dropped;
        }
        Err(mpsc::error::TrySendError::Closed(_)) => return NotificationDelivery::Closed,
    };
    if *skipped_events > 0 {
        match event_tx.try_send(InProcessServerEvent::Lagged { skipped: *skipped_events }) {
            Ok(()) => *skipped_events = 0,
            Err(mpsc::error::TrySendError::Full(_)) => {}
            Err(mpsc::error::TrySendError::Closed(_)) => return NotificationDelivery::Closed,
        }
    }
    permit.send(InProcessServerEvent::ServerNotification(notification));
    NotificationDelivery::Delivered
}

fn forward_server_request(
    event_tx: &mpsc::Sender<InProcessServerEvent>,
    skipped_events: &mut usize,
    request: ServerRequest,
) -> std::result::Result<(), ServerRequestDeliveryError> {
    // Reserve the actionable request's slot before attempting advisory lag
    // delivery. Capacity one is supported: keep the lag count for a later
    // event rather than letting the marker manufacture a request rejection.
    let permit = match event_tx.try_reserve() {
        Ok(permit) => permit,
        Err(mpsc::error::TrySendError::Full(_)) => {
            *skipped_events = skipped_events.saturating_add(1);
            return Err(ServerRequestDeliveryError::Full(Box::new(request)));
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {
            return Err(ServerRequestDeliveryError::Closed(Box::new(request)));
        }
    };
    if *skipped_events > 0 {
        match event_tx.try_send(InProcessServerEvent::Lagged {
            skipped: *skipped_events,
        }) {
            Ok(()) => *skipped_events = 0,
            Err(mpsc::error::TrySendError::Full(_)) => {}
            Err(mpsc::error::TrySendError::Closed(_)) => {
                return Err(ServerRequestDeliveryError::Closed(Box::new(request)));
            }
        }
    }

    permit.send(InProcessServerEvent::ServerRequest(request));
    Ok(())
}

/// Input needed to start an in-process app-server runtime.
///
/// These fields mirror the pieces of ambient process state that stdio and
/// websocket transports normally assemble before `MessageProcessor` starts.
#[derive(Clone)]
pub struct InProcessStartArgs {
    /// Resolved argv0 dispatch paths used by command execution internals.
    pub arg0_paths: Arg0DispatchPaths,
    /// Shared base config used to initialize core components.
    pub config: Arc<Config>,
    /// CLI config overrides that are already parsed into TOML values.
    pub cli_overrides: Vec<(String, TomlValue)>,
    /// Loader override knobs used by config API paths.
    pub loader_overrides: LoaderOverrides,
    /// Whether config API paths should reject unknown config fields.
    pub strict_config: bool,
    /// Preloaded cloud config bundle provider.
    pub cloud_config_bundle: CloudConfigBundleLoader,
    /// Loader used to fetch typed thread config sources before a thread starts.
    pub thread_config_loader: Arc<dyn ThreadConfigLoader>,
    /// Feedback sink used by app-server/core telemetry and logs.
    pub feedback: CodexFeedback,
    /// SQLite tracing layer used to flush recently emitted logs before feedback upload.
    pub log_db: Option<LogDbLayer>,
    /// Process-wide SQLite state handle shared with embedded app-server consumers.
    pub state_db: Option<StateDbHandle>,
    /// Environment manager used by core execution and filesystem operations.
    pub environment_manager: Arc<EnvironmentManager>,
    /// Startup warnings emitted after initialize succeeds.
    pub config_warnings: Vec<ConfigWarningNotification>,
    /// Session source stamped into thread/session metadata.
    pub session_source: SessionSource,
    /// Initialize params used for initial handshake.
    pub initialize: InitializeParams,
    /// Capacity used for runtime queues and dispatched requests awaiting replies
    /// (clamped to at least 1). Excess requests receive a retryable overload error.
    /// Zero selects one. Startup rejects capacities above Tokio's MAX_PERMITS minus the eight control slots.
    pub channel_capacity: usize,
}

/// Event emitted from the app-server to the in-process client.
///
/// [`Lagged`](Self::Lagged) is a transport health marker, not an application
/// event — it signals that the consumer fell behind and some events were dropped.
#[derive(Debug, Clone)]
// Keep the public in-process event shape aligned with the typed transport API.
#[allow(clippy::large_enum_variant)]
pub enum InProcessServerEvent {
    /// Server request that requires client response/rejection.
    ServerRequest(ServerRequest),
    /// App-server notification directed to the embedded client.
    ServerNotification(ServerNotification),
    /// Indicates one or more events were dropped due to backpressure.
    Lagged { skipped: usize },
}

/// Internal message sent from [`InProcessClientHandle`] methods to the runtime task.
///
/// Requests carry a oneshot sender for the response; notifications and server-request
/// replies are fire-and-forget from the caller's perspective (transport errors are
/// caught by `try_send` on the outer channel).
enum InProcessClientMessage {
    Request {
        request: Box<ClientRequest>,
        trace: Option<codex_protocol::protocol::W3cTraceContext>,
        response_tx: oneshot::Sender<PendingClientRequestResponse>,
    },
    Notification {
        notification: ClientNotification,
    },
    ServerRequestResponse {
        request_id: RequestId,
        result: Result,
    },
    ServerRequestError {
        request_id: RequestId,
        error: JSONRPCErrorError,
    },
    Shutdown {
        done_tx: oneshot::Sender<IoResult<()>>,
    },
}

#[derive(Clone)]
pub struct InProcessClientSender {
    client_tx: ControlReserveSender<InProcessClientMessage>,
}

impl InProcessClientSender {
    /// Sends a typed client request into the in-process runtime.
    ///
    /// The returned value is a transport-level `IoResult` containing either a
    /// JSON-RPC success payload or JSON-RPC error payload. Callers must keep
    /// request IDs unique among concurrent requests; reusing an in-flight ID
    /// produces an `INVALID_REQUEST` response and can make request routing
    /// ambiguous in the caller.
    pub async fn request(&self, request: ClientRequest) -> IoResult<PendingClientRequestResponse> {
        self.request_with_trace(request, codex_otel::current_span_w3c_trace_context())
            .await
    }

    /// Preserve an explicitly captured caller carrier across facade worker hops.
    pub async fn request_with_trace(
        &self,
        request: ClientRequest,
        trace: Option<codex_protocol::protocol::W3cTraceContext>,
    ) -> IoResult<PendingClientRequestResponse> {
        let (response_tx, response_rx) = oneshot::channel();
        self.try_send_client_message(InProcessClientMessage::Request {
            request: Box::new(request),
            trace,
            response_tx,
        })?;
        response_rx.await.map_err(|err| {
            IoError::new(
                ErrorKind::BrokenPipe,
                format!("in-process request response channel closed: {err}"),
            )
        })
    }

    /// Sends a typed client notification into the in-process runtime.
    ///
    /// Notifications do not have an application-level response. Transport
    /// errors indicate queue saturation or closed runtime.
    pub fn notify(&self, notification: ClientNotification) -> IoResult<()> {
        self.try_send_client_message(InProcessClientMessage::Notification { notification })
    }

    /// Resolves a pending [`ServerRequest`](InProcessServerEvent::ServerRequest).
    ///
    /// This should be used only with request IDs received from the current
    /// runtime event stream; sending arbitrary IDs has no effect on app-server
    /// state and can mask a stuck approval flow in the caller.
    pub fn respond_to_server_request(&self, request_id: RequestId, result: Result) -> IoResult<()> {
        self.try_send_client_message(InProcessClientMessage::ServerRequestResponse {
            request_id,
            result,
        })
    }

    /// Rejects a pending [`ServerRequest`](InProcessServerEvent::ServerRequest).
    ///
    /// Use this when the embedder cannot satisfy a server request; leaving
    /// requests unanswered can stall turn progress.
    pub fn fail_server_request(
        &self,
        request_id: RequestId,
        error: JSONRPCErrorError,
    ) -> IoResult<()> {
        self.try_send_client_message(InProcessClientMessage::ServerRequestError {
            request_id,
            error,
        })
    }

    fn try_send_client_message(&self, message: InProcessClientMessage) -> IoResult<()> {
        let control = match &message {
            InProcessClientMessage::Request { request, .. } => {
                in_process_request_is_control(request)
            }
            // Client replies and lifecycle messages also need ingress progress.
            _ => true,
        };
        match self
            .client_tx
            .try_send_with_control_reserve(message, control, CONTROL_REQUEST_CAPACITY)
        {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => Err(IoError::new(
                ErrorKind::WouldBlock,
                "in-process app-server client queue is full",
            )),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(IoError::new(
                ErrorKind::BrokenPipe,
                "in-process app-server runtime is closed",
            )),
        }
    }
}

/// Handle used by an in-process client to call app-server and consume events.
///
/// This is the low-level runtime handle. Higher-level callers should usually go
/// through `codex-app-server-client`, which adds worker-task buffering,
/// request/response helpers, and surface-specific startup policy.
pub struct InProcessClientHandle {
    observation_id: u64,
    client: InProcessClientSender,
    event_rx: mpsc::Receiver<InProcessServerEvent>,
    runtime_handle: tokio::task::JoinHandle<IoResult<()>>,
    initialize_response: Option<codex_app_server_protocol_types::Result>,
}

impl InProcessClientHandle {
    /// Receives the next server event from the in-process runtime.
    ///
    /// Returns `None` when the runtime task exits and no more events are
    /// available.
    pub async fn next_event(&mut self) -> Option<InProcessServerEvent> {
        self.event_rx.recv().await
    }

    /// Requests runtime shutdown and waits for worker termination.
    ///
    /// The deadline bounds observation. Committed cleanup retains its runtime
    /// owner even if this caller is cancelled or times out.
    pub async fn shutdown(self) -> IoResult<()> {
        let owner = tokio::spawn(self.shutdown_owned());
        tokio::time::timeout(SHUTDOWN_TIMEOUT, owner)
            .await
            .map_err(|_| {
                IoError::new(
                    ErrorKind::TimedOut,
                    "in-process runtime shutdown remains owned and pending",
                )
            })?
            .map_err(|error| IoError::other(format!("in-process shutdown owner failed: {error}")))?
    }

    pub async fn shutdown_until_complete(self) -> IoResult<()> {
        self.shutdown_owned().await
    }

    async fn shutdown_owned(mut self) -> IoResult<()> {
        let observation = codex_protocol::timing::observations::Span::start_queued(
            "runtime_shutdown", "", "", &self.observation_id.to_string(),
            serde_json::json!({"custody":"retained_runtime_owner"}));
        let observation_id = self.observation_id;
        codex_protocol::timing::client_probe::record(101, observation_id, 0, 0, 0, [0; 4]);
        // Explicit shutdown abandons unread events. Close the receiver first so
        // a runtime task blocked on a must-deliver event can observe closure,
        // finish cleanup, and avoid leaving both transport directions stalled.
        self.event_rx.close();
        let mut runtime_handle = self.runtime_handle;
        let (done_tx, done_rx) = oneshot::channel();
        let deadline = tokio::time::Instant::now() + SHUTDOWN_TIMEOUT;

        // The public observer is bounded, but the retained owner must never
        // cancel Shutdown admission: sender clones can outlive that deadline.
        if self
            .client
            .client_tx
            .send_unreserved(InProcessClientMessage::Shutdown { done_tx })
            .await
            .is_ok()
        {
            let _ = done_rx.await;
        }

        // A completed join can contain a panic; timeout success is not task success.
        let runtime_result =
            finish_in_process_task("runtime", &mut runtime_handle, None, deadline).await;
        let result = match runtime_result {
            // Closing unread lossless delivery can finish the runtime before it
            // consumes Shutdown. Its joined result is the authoritative barrier,
            // including persistence, even if the queued acknowledgement was lost.
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) | Err(error) => Err(error),
        };
        codex_protocol::timing::client_probe::record(102, observation_id, 0, 0, 0, [u64::from(result.is_ok()), 0, 0, 0]);
        observation.finish(if result.is_ok() {"joined"} else {"failed"}, serde_json::Value::Null);
        result
    }

    pub fn sender(&self) -> InProcessClientSender {
        self.client.clone()
    }

    /// Returns the successful initialize result after [`start`] completes.
    pub fn initialize_response(&self) -> Option<&codex_app_server_protocol_types::Result> {
        self.initialize_response.as_ref()
    }
}

/// Starts an in-process app-server runtime and performs initialize handshake.
///
/// This function sends `initialize` followed by `initialized` before returning
/// the handle, so callers receive a ready-to-use runtime. If initialize fails,
/// the runtime is shut down and an `InvalidData` error is returned.
pub async fn start(mut args: InProcessStartArgs) -> IoResult<InProcessClientHandle> {
    if let Ok(Some(err)) = check_execpolicy_for_warnings(&args.config.config_layer_stack).await {
        args.config_warnings.push(crate::exec_policy_config_warning(&err));
    }
    let initialize = args.initialize.clone();
    let mut client = runtime::start_uninitialized(args).await?;
    let sender = client.sender();

    let initialize_response = sender
        .request(ClientRequest::Initialize {
            request_id: RequestId::Integer(0),
            params: initialize,
        })
        .await?;
    let initialize_response = match initialize_response {
        Ok(response) => response,
        Err(error) => {
            let _ = client.shutdown().await;
            return Err(IoError::new(
                ErrorKind::InvalidData,
                format!("in-process initialize failed: {}", error.message),
            ));
        }
    };
    client.initialize_response = Some(initialize_response);
    sender.notify(ClientNotification::Initialized)?;
    codex_protocol::timing::client_probe::record(100, client.observation_id, 0, 0, 0, [0; 4]);

    Ok(client)
}

async fn finish_in_process_task<T>(
    name: &str,
    handle: &mut tokio::task::JoinHandle<T>,
    completed: Option<std::result::Result<T, tokio::task::JoinError>>,
    deadline: tokio::time::Instant,
) -> IoResult<T> {
    let joined = match completed {
        Some(result) => result,
        None => match tokio::time::timeout_at(deadline, &mut *handle).await {
            Ok(result) => result,
            Err(_) => {
                // The enclosing retained shutdown task keeps joining actual
                // descendants. Never abort a processor between commit and its
                // required background/core persistence cleanup.
                warn!(
                    name,
                    "in-process shutdown observation expired; owner continues draining"
                );
                handle.await
            }
        },
    };
    joined.map_err(|error| IoError::other(format!("in-process {name} task failed: {error}")))
}

