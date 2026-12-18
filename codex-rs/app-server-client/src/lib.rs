//! Shared app-server client facade for CLI surfaces.
//!
//! This crate presents in-process and remote app-server transports behind a
//! single async API used by surfaces like TUI and exec. It centralizes:
//!
//! - Runtime startup and initialize-capabilities handshake.
//! - Typed caller-provided startup identity (`SessionSource` + client name).
//! - Typed and raw request/notification dispatch.
//! - Server request resolution and rejection.
//! - Event consumption with backpressure signaling ([`AppServerEvent::Lagged`]).
//! - Transport-specific shutdown: embedded cleanup stays owned after a timeout;
//!   remote shutdown cancels and joins the connection worker.
//!
//! Each transport interposes a worker task between the caller and the underlying
//! runtime or connection. Command/event queues and dispatched requests awaiting
//! responses are each bounded by the configured channel capacity. Excess requests
//! receive a retryable `inFlightTaskCapacity` overload error before dispatch.
//! Cancelling a dispatched request's waiter does not cancel server-side work or
//! release its request ID/capacity; the response or transport shutdown does that.

mod in_process;
mod path;
mod remote;
mod thread_lifecycle;

use std::error::Error;
use std::fmt;
use std::io::Error as IoError;
use std::io::Result as IoResult;
use std::time::Duration;

pub use codex_app_server::app_server_control_socket_path;
pub use codex_app_server::in_process::DEFAULT_IN_PROCESS_CHANNEL_CAPACITY;
pub use codex_app_server::in_process::InProcessServerEvent;
pub use codex_app_server::in_process::StateDbHandle;
use codex_app_server_protocol_types::ClientInfo;
use codex_app_server_protocol_types::ClientNotification;
use codex_app_server_protocol_types::ClientRequest;
use codex_app_server_protocol_types::InitializeCapabilities;
use codex_app_server_protocol_types::InitializeParams;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::Result as JsonRpcResult;
use codex_app_server_protocol_types::ServerBuildInfo;
use codex_app_server_protocol_types::ServerCapabilities;
use codex_app_server_protocol_types::ServerLocalWatermark;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ServerRequest;
use codex_app_server_protocol_types::ServerRuntimeWarning;
pub use codex_core::otel_init::build_provider as build_otel_provider;
pub use codex_exec_server::EnvironmentManager;
pub use codex_exec_server::ExecServerRuntimePaths;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde::de::DeserializeOwned;

pub use crate::in_process::InProcessAppServerClient;
pub use crate::in_process::InProcessAppServerRequestHandle;
pub use crate::in_process::InProcessClientStartArgs;
pub use crate::path::AppServerPath;
pub use crate::remote::RemoteAppServerClient;
pub use crate::remote::RemoteAppServerConnectArgs;
pub use crate::remote::RemoteAppServerEndpoint;
pub use crate::thread_lifecycle::ThreadLifecycleOverrides;
pub use crate::thread_lifecycle::thread_config_overrides_from_config;
pub use crate::thread_lifecycle::thread_fork_params_from_config;
pub use crate::thread_lifecycle::thread_resume_params_from_config;
pub use crate::thread_lifecycle::thread_start_params_from_config;

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);


/// Raw app-server request result for typed in-process requests.
///
/// Even on the in-process path, successful responses still travel back through
/// the same JSON-RPC result envelope used by socket/stdio transports because
/// `MessageProcessor` continues to produce that shape internally.
pub type RequestResult = std::result::Result<JsonRpcResult, JSONRPCErrorError>;

/// Initialize metadata retained uniformly by embedded and remote transports.
///
/// The raw result remains available because remote paths may use a different
/// platform's absolute-path syntax, which cannot be safely deserialized into
/// this process's platform-specific path type.
#[derive(Debug, Clone)]
pub struct AppServerInitializeResponse {
    raw: JsonRpcResult,
    user_agent: Option<String>,
    codex_home: Option<String>,
    build_info: Option<ServerBuildInfo>,
    runtime_warnings: Vec<ServerRuntimeWarning>,
    server_capabilities: Option<ServerCapabilities>,
    local_watermark: Option<ServerLocalWatermark>,
}

impl AppServerInitializeResponse {
    pub(crate) fn from_json(raw: JsonRpcResult) -> Self {
        let user_agent = raw
            .get("userAgent")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        let codex_home = raw
            .get("codexHome")
            .and_then(serde_json::Value::as_str)
            .filter(|codex_home| !codex_home.is_empty())
            .map(str::to_string);
        let build_info = raw
            .get("buildInfo")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok());
        let runtime_warnings = raw
            .pointer("/runtimeInfo/warnings")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default();
        let server_capabilities = raw
            .get("serverCapabilities")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok());
        let local_watermark = raw
            .get("localWatermark")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok());

        Self {
            raw,
            user_agent,
            codex_home,
            build_info,
            runtime_warnings,
            server_capabilities,
            local_watermark,
        }
    }

    pub fn raw(&self) -> &JsonRpcResult {
        &self.raw
    }

    pub fn user_agent(&self) -> Option<&str> {
        self.user_agent.as_deref()
    }

    pub fn server_version(&self) -> Option<&str> {
        let (_, rest) = self.user_agent()?.split_once('/')?;
        rest.split_whitespace().next()
    }

    pub fn codex_home(&self) -> Option<&str> {
        self.codex_home.as_deref()
    }

    pub fn build_info(&self) -> Option<&ServerBuildInfo> {
        self.build_info.as_ref()
    }

    pub fn runtime_info(&self) -> Option<&serde_json::Value> {
        self.raw.get("runtimeInfo")
    }

    pub fn runtime_warnings(&self) -> &[ServerRuntimeWarning] {
        &self.runtime_warnings
    }

    pub fn server_capabilities(&self) -> Option<&ServerCapabilities> {
        self.server_capabilities.as_ref()
    }

    pub fn local_watermark(&self) -> Option<&ServerLocalWatermark> {
        self.local_watermark.as_ref()
    }
}

pub fn format_runtime_warning(warning: &ServerRuntimeWarning) -> String {
    match warning.action.as_deref() {
        Some(action) => format!(
            "App-server warning [{}]: {}\nSuggested action: {action}",
            warning.code, warning.message
        ),
        None => format!("App-server warning [{}]: {}", warning.code, warning.message),
    }
}

#[derive(Debug, Clone)]
// Keep the client event API aligned across remote and in-process transports.
#[allow(clippy::large_enum_variant)]
pub enum AppServerEvent {
    Lagged { skipped: usize },
    ServerNotification(ServerNotification),
    ServerRequest(ServerRequest),
    Disconnected { message: String },
}

impl From<InProcessServerEvent> for AppServerEvent {
    fn from(value: InProcessServerEvent) -> Self {
        match value {
            InProcessServerEvent::Lagged { skipped } => Self::Lagged { skipped },
            InProcessServerEvent::ServerNotification(notification) => {
                Self::ServerNotification(notification)
            }
            InProcessServerEvent::ServerRequest(request) => Self::ServerRequest(request),
        }
    }
}

/// Layered error for [`InProcessAppServerClient::request_typed`].
///
/// This keeps transport failures, server-side JSON-RPC failures, and response
/// decode failures distinct so callers can decide whether to retry, surface a
/// server error, or treat the response as an internal request/response mismatch.
#[derive(Debug)]
pub enum TypedRequestError {
    Transport {
        method: String,
        source: IoError,
    },
    Server {
        method: String,
        source: JSONRPCErrorError,
    },
    Deserialize {
        method: String,
        source: serde_json::Error,
    },
}

impl fmt::Display for TypedRequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport { method, source } => {
                write!(f, "{method} transport error: {source}")
            }
            Self::Server { method, source } => {
                write!(
                    f,
                    "{method} failed: {} (code {})",
                    source.message, source.code
                )?;
                if let Some(data) = source.data.as_ref() {
                    write!(f, ", data: {data}")?;
                }
                Ok(())
            }
            Self::Deserialize { method, source } => {
                write!(f, "{method} response decode error: {source}")
            }
        }
    }
}

impl Error for TypedRequestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Transport { source, .. } => Some(source),
            Self::Server { .. } => None,
            Self::Deserialize { source, .. } => Some(source),
        }
    }
}

fn initialize_params(
    client_name: &str,
    client_version: &str,
    experimental_api: bool,
    mcp_server_openai_form_elicitation: bool,
    opt_out_notification_methods: &[String],
    file_change_effects: bool,
) -> InitializeParams {
    InitializeParams {
        client_info: ClientInfo {
            name: client_name.to_string(),
            title: None,
            version: client_version.to_string(),
        },
        capabilities: Some(InitializeCapabilities {
            experimental_api,
            request_attestation: false,
            opt_out_notification_methods: (!opt_out_notification_methods.is_empty())
                .then(|| opt_out_notification_methods.to_vec()),
            mcp_server_openai_form_elicitation,
            file_change_effects,
            stdio_reattach: false,
        }),
    }
}

#[derive(Clone)]
pub enum AppServerRequestHandle {
    InProcess(InProcessAppServerRequestHandle),
    Remote(crate::remote::RemoteAppServerRequestHandle),
}

pub enum AppServerClient {
    InProcess(InProcessAppServerClient),
    Remote(RemoteAppServerClient),
}

fn decode_typed_response<T>(
    method: String,
    response: IoResult<RequestResult>,
) -> Result<T, TypedRequestError>
where
    T: DeserializeOwned,
{
    let response = response.map_err(|source| TypedRequestError::Transport {
        method: method.clone(),
        source,
    })?;
    let result = response.map_err(|source| TypedRequestError::Server {
        method: method.clone(),
        source,
    })?;
    serde_json::from_value(result)
        .map_err(|source| TypedRequestError::Deserialize { method, source })
}

impl AppServerRequestHandle {
    pub async fn request(&self, request: ClientRequest) -> IoResult<RequestResult> {
        match self {
            Self::InProcess(handle) => handle.request(request).await,
            Self::Remote(handle) => handle.request(request).await,
        }
    }

    pub async fn request_typed<T>(&self, request: ClientRequest) -> Result<T, TypedRequestError>
    where
        T: DeserializeOwned,
    {
        match self {
            Self::InProcess(handle) => handle.request_typed(request).await,
            Self::Remote(handle) => handle.request_typed(request).await,
        }
    }
}

impl AppServerClient {
    pub fn initialize_response(&self) -> &AppServerInitializeResponse {
        match self {
            Self::InProcess(client) => client.initialize_response(),
            Self::Remote(client) => client.initialize_response(),
        }
    }

    pub fn codex_home(&self, local_codex_home: &AbsolutePathBuf) -> Option<AppServerPath> {
        match self {
            Self::InProcess(_) => Some(AppServerPath::from_app_server(
                local_codex_home.display().to_string(),
            )),
            Self::Remote(client) => client.codex_home().map(AppServerPath::from_app_server),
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
        match self {
            Self::InProcess(client) => client.notify(notification).await,
            Self::Remote(client) => client.notify(notification).await,
        }
    }

    pub async fn resolve_server_request(
        &self,
        request_id: RequestId,
        result: JsonRpcResult,
    ) -> IoResult<()> {
        match self {
            Self::InProcess(client) => client.resolve_server_request(request_id, result).await,
            Self::Remote(client) => client.resolve_server_request(request_id, result).await,
        }
    }

    pub async fn reject_server_request(
        &self,
        request_id: RequestId,
        error: JSONRPCErrorError,
    ) -> IoResult<()> {
        match self {
            Self::InProcess(client) => client.reject_server_request(request_id, error).await,
            Self::Remote(client) => client.reject_server_request(request_id, error).await,
        }
    }

    pub async fn next_event(&mut self) -> Option<AppServerEvent> {
        match self {
            Self::InProcess(client) => client.next_event().await.map(Into::into),
            Self::Remote(client) => client.next_event().await,
        }
    }

    pub async fn shutdown(self) -> IoResult<()> {
        match self {
            Self::InProcess(client) => client.shutdown().await,
            Self::Remote(client) => client.shutdown().await,
        }
    }

    pub fn request_handle(&self) -> AppServerRequestHandle {
        match self {
            Self::InProcess(client) => AppServerRequestHandle::InProcess(client.request_handle()),
            Self::Remote(client) => AppServerRequestHandle::Remote(client.request_handle()),
        }
    }
}

