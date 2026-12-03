use std::future::Future;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use codex_http_client::HttpClientFactory;
use codex_utils_pty::ManagedRootProcess;
use codex_utils_pty::WINDOWS_CREATE_SUSPENDED;
use codex_utils_pty::WINDOWS_PROCESS_OPERATION_TIMEOUT;
use codex_utils_pty::run_windows_process_operation;
use codex_websocket_client::WebSocketConnector;
use tokio::io::AsyncReadExt;
use tokio::process::ChildStderr;
use tokio::process::Command;
use tokio::time::Instant;
use tokio::time::timeout_at;
use tokio_tungstenite::tungstenite::Error as WebSocketError;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tracing::debug;
use tracing::warn;

use codex_utils_rustls_provider::ensure_rustls_crypto_provider;

use crate::ExecServerClient;
use crate::ExecServerError;
use crate::client_api::DEFAULT_REMOTE_EXEC_SERVER_CONNECT_TIMEOUT;
use crate::client_api::DEFAULT_REMOTE_EXEC_SERVER_INITIALIZE_TIMEOUT;
use crate::client_api::ExecServerClientConnectOptions;
use crate::client_api::NoiseRendezvousConnectArgs;
use crate::client_api::NoiseRendezvousConnectBundle;
use crate::client_api::NoiseRendezvousConnectProvider;
use crate::client_api::RemoteExecServerConnectArgs;
use crate::client_api::StdioExecServerCommand;
use crate::client_api::StdioExecServerConnectArgs;
use crate::connection::JsonRpcConnection;
use crate::connection::jsonrpc_websocket_config;
use crate::noise_channel::NoiseChannelIdentity;
use crate::noise_relay::NoiseHarnessConnectionArgs;
use crate::noise_relay::noise_harness_connection_from_websocket;
use crate::noise_relay::noise_relay_websocket_config;
use crate::relay::harness_connection_from_websocket;
use crate::trace_context::current_trace_context_headers;

const ENVIRONMENT_CLIENT_NAME: &str = "codex-environment";
const STDIO_STDERR_PREVIEW_BYTES: usize = 4 * 1024;

/// Reopens the transport for one logical exec-server client session.
///
/// URL connections reuse their configured endpoint. Noise connections retain
/// the harness identity but fetch a fresh single-use authorization bundle for
/// every physical connection attempt.
#[derive(Clone)]
pub(crate) enum ExecServerReconnectStrategy {
    WebSocket(RemoteExecServerConnectArgs),
    NoiseRendezvous {
        provider: Arc<dyn NoiseRendezvousConnectProvider>,
        identity: NoiseChannelIdentity,
        client_name: String,
        connect_timeout: Duration,
        initialize_timeout: Duration,
        http_client_factory: HttpClientFactory,
    },
}

impl ExecServerReconnectStrategy {
    pub(crate) async fn resume(
        &self,
        session_id: &str,
    ) -> Result<(JsonRpcConnection, ExecServerClientConnectOptions), ExecServerError> {
        match self {
            Self::WebSocket(args) => {
                let mut args = args.clone();
                args.resume_session_id = Some(session_id.to_string());
                let connection = ExecServerClient::open_websocket_connection(&args).await?;
                Ok((connection, args.into()))
            }
            Self::NoiseRendezvous {
                provider,
                identity,
                client_name,
                connect_timeout,
                initialize_timeout,
                http_client_factory,
            } => {
                let bundle = provider.connect_bundle(identity.public_key()).await?;
                ExecServerClient::open_noise_rendezvous_connection(NoiseRendezvousConnectArgs {
                    bundle,
                    harness_identity: identity.clone(),
                    client_name: client_name.clone(),
                    connect_timeout: *connect_timeout,
                    initialize_timeout: *initialize_timeout,
                    resume_session_id: Some(session_id.to_string()),
                    http_client_factory: http_client_factory.clone(),
                })
                .await
            }
        }
    }
}

impl ExecServerClient {
    /// Open the selected transport and run the common JSON-RPC initialization.
    /// Noise connection details are fetched here so reconnects get a fresh URL
    /// and authorization without replacing the harness identity.
    pub(crate) async fn connect_for_transport(
        transport_params: crate::client_api::ExecServerTransportParams,
        http_client_factory: HttpClientFactory,
    ) -> Result<Self, ExecServerError> {
        match transport_params {
            crate::client_api::ExecServerTransportParams::WebSocketUrl {
                websocket_url,
                connect_timeout,
                initialize_timeout,
            } => {
                Self::connect_websocket(RemoteExecServerConnectArgs {
                    websocket_url,
                    client_name: ENVIRONMENT_CLIENT_NAME.to_string(),
                    connect_timeout,
                    initialize_timeout,
                    resume_session_id: None,
                    http_client_factory,
                })
                .await
            }
            crate::client_api::ExecServerTransportParams::NoiseRendezvous {
                provider,
                identity,
            } => {
                let reconnect_strategy = ExecServerReconnectStrategy::NoiseRendezvous {
                    provider: Arc::clone(&provider),
                    identity: identity.clone(),
                    client_name: ENVIRONMENT_CLIENT_NAME.to_string(),
                    connect_timeout: DEFAULT_REMOTE_EXEC_SERVER_CONNECT_TIMEOUT,
                    initialize_timeout: DEFAULT_REMOTE_EXEC_SERVER_INITIALIZE_TIMEOUT,
                    http_client_factory: http_client_factory.clone(),
                };
                let (connection, options) =
                    Self::open_initial_noise_rendezvous_connection(
                        &provider,
                        &identity,
                        &http_client_factory,
                    ).await?;
                Self::connect_with_recovery(connection, options, Some(reconnect_strategy)).await
            }
            crate::client_api::ExecServerTransportParams::StdioCommand {
                command,
                initialize_timeout,
            } => {
                Self::connect_stdio_command(StdioExecServerConnectArgs {
                    command,
                    client_name: ENVIRONMENT_CLIENT_NAME.to_string(),
                    initialize_timeout,
                    resume_session_id: None,
                })
                .await
            }
        }
    }

    async fn open_initial_noise_rendezvous_connection(
        provider: &Arc<dyn NoiseRendezvousConnectProvider>,
        identity: &NoiseChannelIdentity,
        http_client_factory: &HttpClientFactory,
    ) -> Result<(JsonRpcConnection, ExecServerClientConnectOptions), ExecServerError> {
        let open_connection = |bundle: NoiseRendezvousConnectBundle| {
            Self::open_noise_rendezvous_connection(NoiseRendezvousConnectArgs {
                bundle,
                harness_identity: identity.clone(),
                client_name: ENVIRONMENT_CLIENT_NAME.to_string(),
                connect_timeout: DEFAULT_REMOTE_EXEC_SERVER_CONNECT_TIMEOUT,
                initialize_timeout: DEFAULT_REMOTE_EXEC_SERVER_INITIALIZE_TIMEOUT,
                resume_session_id: None,
                http_client_factory: http_client_factory.clone(),
            })
        };
        let bundle = provider.connect_bundle(identity.public_key()).await?;
        match open_connection(bundle).await {
            Err(error)
                if matches!(
                    &error,
                    ExecServerError::WebSocketConnect { source, .. }
                        if matches!(
                            source,
                            tokio_tungstenite::tungstenite::Error::Http(response)
                                if response.status().as_u16() == 401
                        )
                ) =>
            {
                let bundle = provider.connect_bundle(identity.public_key()).await?;
                open_connection(bundle).await
            }
            result => result,
        }
    }

    pub async fn connect_websocket(
        args: RemoteExecServerConnectArgs,
    ) -> Result<Self, ExecServerError> {
        let connection = Self::open_websocket_connection(&args).await?;
        let options = args.clone().into();
        Self::connect_with_recovery(
            connection,
            options,
            Some(ExecServerReconnectStrategy::WebSocket(args)),
        )
        .await
    }

    pub(crate) async fn open_websocket_connection(
        args: &RemoteExecServerConnectArgs,
    ) -> Result<JsonRpcConnection, ExecServerError> {
        ensure_rustls_crypto_provider();
        let websocket_url = args.websocket_url.clone();
        let connect_timeout = args.connect_timeout;
        let deadline = tokio::time::sleep(connect_timeout).deadline();
        let (stream, _) =
            websocket_connect_before_deadline(deadline, connect_timeout, &websocket_url, async {
                let mut connector =
                    routed_websocket_connector(args.http_client_factory.clone()).await?;
                let mut request = websocket_url.as_str().into_client_request()?;
                if let Some(authorization) = crate::server::loopback_authorization(request.uri())? {
                    connector = connector.with_direct_route_only();
                    request
                        .headers_mut()
                        .insert(http::header::AUTHORIZATION, authorization);
                }
                connector
                    .connect_with_deadline(request, jsonrpc_websocket_config(), deadline)
                    .await
            })
            .await?;

        let connection_label = format!("exec-server websocket {websocket_url}");
        let connection = if is_rendezvous_harness_url(&websocket_url) {
            harness_connection_from_websocket(stream, connection_label)
        } else {
            JsonRpcConnection::from_websocket(stream, connection_label)
        };
        Ok(connection)
    }


    pub(crate) async fn open_noise_rendezvous_connection(
        args: NoiseRendezvousConnectArgs,
    ) -> Result<(JsonRpcConnection, ExecServerClientConnectOptions), ExecServerError> {
        ensure_rustls_crypto_provider();
        // Keep the registry-issued URL, key, and authorization together for this
        // connection attempt.
        let NoiseRendezvousConnectArgs {
            bundle,
            harness_identity,
            client_name,
            connect_timeout,
            initialize_timeout,
            resume_session_id,
            http_client_factory,
        } = args;
        let NoiseRendezvousConnectBundle {
            websocket_url,
            environment_id,
            executor_registration_id,
            executor_public_key,
            harness_key_authorization,
        } = bundle;
        let diagnostic_url = websocket_url
            .split(['?', '#'])
            .next()
            .unwrap_or(websocket_url.as_str())
            .to_string();
        let mut request = websocket_url
            .as_str()
            .into_client_request()
            .map_err(|source| ExecServerError::WebSocketConnect {
                url: diagnostic_url.clone(),
                source,
            })?;
        request
            .headers_mut()
            .extend(current_trace_context_headers());
        let deadline = tokio::time::sleep(connect_timeout).deadline();
        let (stream, _) =
            websocket_connect_before_deadline(deadline, connect_timeout, &diagnostic_url, async {
                let connector = routed_websocket_connector(http_client_factory).await?;
                connector
                    .with_tcp_nodelay()
                    .connect_with_deadline(request, noise_relay_websocket_config(), deadline)
                    .await
            })
            .await?;

        let connection_label = format!("Noise exec-server rendezvous websocket {diagnostic_url}");
        let connection = noise_harness_connection_from_websocket(
            stream,
            NoiseHarnessConnectionArgs {
                connection_label,
                environment_id,
                executor_registration_id,
                identity: harness_identity,
                responder_public_key: executor_public_key,
                harness_key_authorization,
            },
        );
        Ok((
            connection,
            ExecServerClientConnectOptions {
                client_name,
                initialize_timeout,
                resume_session_id,
            },
        ))
    }

    pub(crate) async fn connect_stdio_command(
        args: StdioExecServerConnectArgs,
    ) -> Result<Self, ExecServerError> {
        let connection = spawn_stdio_command(&args.command).await?;
        Self::connect(connection, args.into()).await
    }
}

async fn websocket_connect_before_deadline<T>(
    deadline: Instant,
    connect_timeout: Duration,
    diagnostic_url: &str,
    connect: impl Future<Output = Result<T, WebSocketError>>,
) -> Result<T, ExecServerError> {
    match timeout_at(deadline, connect).await {
        Ok(Ok(connected)) => Ok(connected),
        // The dialer can report the shared deadline before the outer timer does.
        Ok(Err(WebSocketError::Io(error)))
            if error.kind() == std::io::ErrorKind::TimedOut && Instant::now() >= deadline =>
        {
            Err(ExecServerError::WebSocketConnectTimeout {
                url: diagnostic_url.to_string(),
                timeout: connect_timeout,
            })
        }
        Err(_) => Err(ExecServerError::WebSocketConnectTimeout {
            url: diagnostic_url.to_string(),
            timeout: connect_timeout,
        }),
        Ok(Err(source)) => Err(ExecServerError::WebSocketConnect {
            url: diagnostic_url.to_string(),
            source,
        }),
    }
}

pub(crate) async fn routed_websocket_connector(
    http_client_factory: HttpClientFactory,
) -> Result<WebSocketConnector, tokio_tungstenite::tungstenite::Error> {
    tokio::task::spawn_blocking(move || WebSocketConnector::new(&http_client_factory))
        .await
        .map_err(|error| tokio_tungstenite::tungstenite::Error::Io(std::io::Error::other(error)))?
        .map_err(|error| tokio_tungstenite::tungstenite::Error::Io(error.into()))
}

fn is_rendezvous_harness_url(websocket_url: &str) -> bool {
    let Some((_path, query)) = websocket_url.split_once('?') else {
        return false;
    };
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .any(|(key, value)| key == "role" && value == "harness")
}

fn stdio_command_process(stdio_command: &StdioExecServerCommand) -> Command {
    let mut command = Command::new(&stdio_command.program);
    command.kill_on_drop(true);
    command.args(&stdio_command.args);
    command.env_clear();
    command.envs(&stdio_command.env);
    command.creation_flags(WINDOWS_CREATE_SUSPENDED);
    if let Some(cwd) = &stdio_command.cwd {
        command.current_dir(cwd);
    }

    command
}

async fn spawn_stdio_command(
    stdio_command: &StdioExecServerCommand,
) -> Result<JsonRpcConnection, ExecServerError> {
    let managed_root = ManagedRootProcess::reserve_with_reclaim()
        .await
        .map_err(ExecServerError::Spawn)?;
    let mut command = stdio_command_process(stdio_command);
    let runtime = tokio::runtime::Handle::current();

    // Install the supervisor before returning from the blocking operation. If
    // the caller times out or is cancelled, dropping the undelivered connection
    // then requests cleanup instead of dropping a bare child and its admission.
    run_windows_process_operation(WINDOWS_PROCESS_OPERATION_TIMEOUT, move || {
        let child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        Ok(runtime.block_on(finish_stdio_command_setup(child, managed_root)))
    })
    .await
    .map_err(ExecServerError::Spawn)?
}

async fn finish_stdio_command_setup(
    mut child: tokio::process::Child,
    managed_root: ManagedRootProcess,
) -> Result<JsonRpcConnection, ExecServerError> {
    let setup = (|| {
        let process_id = child.id().ok_or_else(|| {
            ExecServerError::Spawn(std::io::Error::other(
                "spawned exec-server command has no process id",
            ))
        })?;
        let stdin = child.stdin.take().ok_or_else(|| {
            ExecServerError::Protocol("spawned exec-server command has no stdin".to_string())
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            ExecServerError::Protocol("spawned exec-server command has no stdout".to_string())
        })?;
        managed_root
            .attach_and_resume(process_id)
            .map_err(ExecServerError::Spawn)?;
        Ok((stdin, stdout))
    })();
    let (stdin, stdout) = match setup {
        Ok(pipes) => pipes,
        Err(error) => {
            if let Err(cleanup_error) = managed_root.cleanup_after_failed_attach(child).await {
                warn!(%cleanup_error, "exec-server attachment cleanup still unsettled");
            }
            return Err(error);
        }
    };

    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
            if let Err(err) = drain_stdio_stderr(stderr).await {
                warn!("failed to read exec-server stdio stderr: {err}");
            }
        });
    }
    Ok(
        JsonRpcConnection::from_stdio(stdout, stdin, "exec-server stdio command".to_string())
            .with_managed_child_process(child, managed_root),
    )
}

async fn drain_stdio_stderr(mut stderr: ChildStderr) -> std::io::Result<()> {
    let mut buffer = [0; 8 * 1024];
    // Keep only a bounded byte prefix. Decode after collecting it so code points
    // split across reads are preserved and invalid bytes never close the pipe.
    let preview_capacity = STDIO_STDERR_PREVIEW_BYTES + 1;
    let mut preview = Vec::with_capacity(preview_capacity);
    let mut truncated = false;
    loop {
        let read = stderr.read(&mut buffer).await?;
        if read == 0 {
            if !preview.is_empty() {
                log_stdio_stderr_line(&String::from_utf8_lossy(&preview), truncated, /*newline*/ false);
            }
            return Ok(());
        }

        for segment in buffer[..read].split_inclusive(|&byte| byte == b'\n') {
            let line_end = segment.strip_suffix(b"\n");
            let bytes = line_end.unwrap_or(segment);
            let take = bytes.len().min(preview_capacity - preview.len());
            preview.extend_from_slice(&bytes[..take]);
            truncated |= take < bytes.len();

            if line_end.is_some() {
                log_stdio_stderr_line(&String::from_utf8_lossy(&preview), truncated, /*newline*/ true);
                preview.clear();
                truncated = false;
            }
        }
    }
}

fn log_stdio_stderr_line(preview: &str, truncated: bool, newline: bool) {
    let line = if newline && !truncated {
        preview.strip_suffix('\r').unwrap_or(preview)
    } else {
        preview
    };
    if truncated || line.len() > STDIO_STDERR_PREVIEW_BYTES {
        let line = &line[..line.floor_char_boundary(STDIO_STDERR_PREVIEW_BYTES)];
        debug!("exec-server stdio stderr: {line} [truncated]");
    } else {
        debug!("exec-server stdio stderr: {line}");
    }
}

