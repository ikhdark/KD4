mod events;

use events::ForwardEventResult;
use events::QueuedClientEvent;
use events::forward_in_process_event;

use super::AppServerInitializeResponse;
use super::RequestResult;
use super::SHUTDOWN_TIMEOUT;
use super::TypedRequestError;
use super::decode_typed_response;
use super::initialize_params;
use std::io::Error as IoError;
use std::io::ErrorKind;
use std::io::Result as IoResult;
use std::sync::Arc;
use codex_app_server::in_process::InProcessServerEvent;
use codex_app_server::in_process::InProcessStartArgs;
use codex_app_server::in_process::LogDbLayer;
use codex_app_server::in_process::StateDbHandle;
use codex_app_server_protocol_types::ClientNotification;
use codex_app_server_protocol_types::ClientRequest;
use codex_app_server_protocol_types::ConfigWarningNotification;
use codex_app_server_protocol_types::InitializeParams;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::Result as JsonRpcResult;
use codex_app_server_protocol_types::ServerNotification;
use codex_arg0::Arg0DispatchPaths;
use codex_config::CloudConfigBundleLoader;
use codex_config::LoaderOverrides;
use codex_config::thread_config_loader_for_endpoint;
use codex_core::config::Config;
use codex_exec_server::EnvironmentManager;
use codex_feedback::CodexFeedback;
use codex_protocol::protocol::SessionSource;
use serde::de::DeserializeOwned;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use toml::Value as TomlValue;

#[derive(Clone)]
pub struct InProcessClientStartArgs {
    /// Resolved argv0 dispatch paths used by command execution internals.
    pub arg0_paths: Arg0DispatchPaths,
    /// Shared config used to initialize app-server runtime.
    pub config: Arc<Config>,
    /// CLI config overrides that are already parsed into TOML values.
    pub cli_overrides: Vec<(String, TomlValue)>,
    /// Loader override knobs used by config API paths.
    pub loader_overrides: LoaderOverrides,
    /// Whether config API paths should reject unknown config fields.
    pub strict_config: bool,
    /// Preloaded cloud config bundle provider.
    pub cloud_config_bundle: CloudConfigBundleLoader,
    /// Feedback sink used by app-server/core telemetry and logs.
    pub feedback: CodexFeedback,
    /// SQLite tracing layer used to flush recently emitted logs before feedback upload.
    pub log_db: Option<LogDbLayer>,
    /// Process-wide SQLite state handle shared with the embedded app-server.
    pub state_db: Option<StateDbHandle>,
    /// Environment manager used by core execution and filesystem operations.
    pub environment_manager: Arc<EnvironmentManager>,
    /// Additional startup warnings emitted after initialize succeeds.
    ///
    /// Warnings already present on [`Config::startup_warnings`] are added by
    /// the client so embedders do not need to register them independently.
    pub config_warnings: Vec<ConfigWarningNotification>,
    /// Session source recorded in app-server thread metadata.
    pub session_source: SessionSource,
    /// Client name reported during initialize.
    pub client_name: String,
    /// Client version reported during initialize.
    pub client_version: String,
    /// Whether experimental APIs are requested at initialize time.
    pub experimental_api: bool,
    /// Whether MCP servers may send `openai/form` elicitation requests.
    pub mcp_server_openai_form_elicitation: bool,
    /// Notification methods this client opts out of receiving.
    pub opt_out_notification_methods: Vec<String>,
    /// Whether completed file changes should carry settled before/after file bodies.
    pub file_change_effects: bool,
    /// Capacity for command/event channels and dispatched requests awaiting replies
    /// (clamped to at least 1). Excess requests receive a retryable overload error.
    /// Zero selects one. Startup rejects capacities above Tokio's MAX_PERMITS minus the eight control slots.
    pub channel_capacity: usize,
}

fn runtime_config_warnings(
    config: &Config,
    additional_warnings: Vec<ConfigWarningNotification>,
) -> Vec<ConfigWarningNotification> {
    let mut warnings = config
        .startup_warnings
        .iter()
        .map(|warning| ConfigWarningNotification {
            summary: warning.clone(),
            details: None,
            path: None,
            range: None,
        })
        .collect::<Vec<_>>();
    warnings.extend(additional_warnings);
    warnings
}

impl InProcessClientStartArgs {
    /// Builds initialize params from caller-provided metadata.
    pub fn initialize_params(&self) -> InitializeParams {
        initialize_params(
            &self.client_name,
            &self.client_version,
            self.experimental_api,
            self.mcp_server_openai_form_elicitation,
            &self.opt_out_notification_methods,
            self.file_change_effects,
        )
    }

    fn into_runtime_start_args(self) -> InProcessStartArgs {
        let initialize = self.initialize_params();
        let thread_config_loader = thread_config_loader_for_endpoint(
            self.config.experimental_thread_config_endpoint.as_deref(),
        );
        let config_warnings = runtime_config_warnings(&self.config, self.config_warnings);
        InProcessStartArgs {
            arg0_paths: self.arg0_paths,
            config: self.config,
            cli_overrides: self.cli_overrides,
            loader_overrides: self.loader_overrides,
            strict_config: self.strict_config,
            cloud_config_bundle: self.cloud_config_bundle,
            thread_config_loader,
            feedback: self.feedback,
            log_db: self.log_db,
            state_db: self.state_db,
            environment_manager: self.environment_manager,
            config_warnings,
            session_source: self.session_source,
            initialize,
            channel_capacity: self.channel_capacity,
        }
    }
}

/// Internal command sent from public facade methods to the worker task.
///
/// Each variant carries a oneshot sender so the caller can `await` the
/// result without holding a mutable reference to the client.
enum ClientCommand {
    Request {
        request: Box<ClientRequest>,
        trace: Option<codex_protocol::protocol::W3cTraceContext>,
        response_tx: oneshot::Sender<IoResult<RequestResult>>,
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
        response_tx: oneshot::Sender<IoResult<()>>,
    },
}

impl ClientCommand {
    /// A request whose caller was cancelled before the worker dequeued it must
    /// not run later and hold up newer work with a result nobody can receive.
    fn is_abandoned_request(&self) -> bool {
        matches!(
            self,
            Self::Request { response_tx, .. } if response_tx.is_closed()
        )
    }
}

/// Async facade over the in-process app-server runtime.
///
/// This type owns a worker task that bridges between:
/// - caller-facing async `mpsc` channels used by TUI/exec
/// - [`codex_app_server::in_process::InProcessClientHandle`], which speaks to
///   the embedded `MessageProcessor`
///
/// The facade intentionally preserves the server's request/notification/event
/// model instead of exposing direct core runtime handles. That keeps in-process
/// callers aligned with app-server behavior while still avoiding a process
/// boundary.
pub struct InProcessAppServerClient {
    observation_id: u64,
    command_tx: mpsc::Sender<ClientCommand>,
    event_rx: mpsc::Receiver<QueuedClientEvent>,
    initialize_response: AppServerInitializeResponse,
    worker_handle: tokio::task::JoinHandle<IoResult<()>>,
}

#[derive(Clone)]
pub struct InProcessAppServerRequestHandle {
    command_tx: mpsc::Sender<ClientCommand>,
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
        let (command_tx, mut command_rx) = mpsc::channel::<ClientCommand>(channel_capacity);
        let (event_tx, event_rx) = mpsc::channel::<QueuedClientEvent>(channel_capacity);

        let worker_handle = tokio::spawn(async move {
            let mut shutdown_ack = None;
            let mut skipped_events = 0usize;
            let mut pending_delivery = std::collections::VecDeque::new();
            let mut forwarding = tokio::task::JoinSet::new();
            let ordinary_slots = std::sync::Arc::new(tokio::sync::Semaphore::new(channel_capacity));
            let control_slots = std::sync::Arc::new(tokio::sync::Semaphore::new(8));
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
                            Some(ClientCommand::Request { request, trace, response_tx }) => {
                                let control = codex_app_server_protocol_types::client_request_is_control(request.method_name());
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
                            Some(ClientCommand::Notify {
                                notification,
                                response_tx,
                            }) => {
                                let result = request_sender.notify(notification);
                                let _ = response_tx.send(result);
                            }
                            Some(ClientCommand::ResolveServerRequest {
                                request_id,
                                result,
                                response_tx,
                            }) => {
                                let send_result =
                                    request_sender.respond_to_server_request(request_id, result);
                                let _ = response_tx.send(send_result);
                            }
                            Some(ClientCommand::RejectServerRequest {
                                request_id,
                                error,
                                response_tx,
                            }) => {
                                let send_result = request_sender.fail_server_request(request_id, error);
                                let _ = response_tx.send(send_result);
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
        let (response_tx, response_rx) = oneshot::channel();
        self.command_tx
            .send(ClientCommand::Notify {
                notification,
                response_tx,
            })
            .await
            .map_err(|_| {
                IoError::new(
                    ErrorKind::BrokenPipe,
                    "in-process app-server worker channel is closed",
                )
            })?;
        response_rx.await.map_err(|_| {
            IoError::new(
                ErrorKind::BrokenPipe,
                "in-process app-server notify channel is closed",
            )
        })?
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
        let (response_tx, response_rx) = oneshot::channel();
        self.command_tx
            .send(ClientCommand::ResolveServerRequest {
                request_id,
                result,
                response_tx,
            })
            .await
            .map_err(|_| {
                IoError::new(
                    ErrorKind::BrokenPipe,
                    "in-process app-server worker channel is closed",
                )
            })?;
        response_rx.await.map_err(|_| {
            IoError::new(
                ErrorKind::BrokenPipe,
                "in-process app-server resolve channel is closed",
            )
        })?
    }

    /// Rejects a pending server request with JSON-RPC error payload.
    pub async fn reject_server_request(
        &self,
        request_id: RequestId,
        error: JSONRPCErrorError,
    ) -> IoResult<()> {
        let (response_tx, response_rx) = oneshot::channel();
        self.command_tx
            .send(ClientCommand::RejectServerRequest {
                request_id,
                error,
                response_tx,
            })
            .await
            .map_err(|_| {
                IoError::new(
                    ErrorKind::BrokenPipe,
                    "in-process app-server worker channel is closed",
                )
            })?;
        response_rx.await.map_err(|_| {
            IoError::new(
                ErrorKind::BrokenPipe,
                "in-process app-server reject channel is closed",
            )
        })?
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
        if command_tx
            .send(ClientCommand::Shutdown { response_tx })
            .await
            .is_ok()
        {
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
        let (response_tx, response_rx) = oneshot::channel();
        self.command_tx
            .send(ClientCommand::Request {
                request: Box::new(request),
                trace: codex_otel::current_span_w3c_trace_context(),
                response_tx,
            })
            .await
            .map_err(|_| {
                IoError::new(
                    ErrorKind::BrokenPipe,
                    "in-process app-server worker channel is closed",
                )
            })?;
        response_rx.await.map_err(|_| {
            IoError::new(
                ErrorKind::BrokenPipe,
                "in-process app-server request channel is closed",
            )
        })?
    }

    pub async fn request_typed<T>(&self, request: ClientRequest) -> Result<T, TypedRequestError>
    where
        T: DeserializeOwned,
    {
        let method = request.method_name().to_string();
        decode_typed_response(method, self.request(request).await)
    }
}
