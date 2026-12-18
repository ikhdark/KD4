//! Initialize the remote session and verify its advertised identity before handing off the socket.

use super::INVALID_PARAMS_ERROR_CODE;
use super::METHOD_NOT_FOUND_ERROR_CODE;
use super::events::BudgetedRemoteEvent;
use super::events::PendingRemoteEvents;
use super::events::app_server_event_from_notification;
use super::jsonrpc_notification_from_client_notification;
use super::jsonrpc_request_from_client_request;
use std::io::Error as IoError;
use std::io::ErrorKind;
use std::io::Result as IoResult;
use std::time::Duration;

use crate::AppServerInitializeResponse;
use codex_app_server_protocol_types::ClientNotification;
use codex_app_server_protocol_types::ClientRequest;
use codex_app_server_protocol_types::InitializeParams;
use codex_app_server_protocol_types::JSONRPCError;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::JSONRPCMessage;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::Result as JsonRpcResult;
use codex_app_server_protocol_types::ServerRequest;
use codex_app_server_protocol_types::ServerRuntimeWarning;
use codex_utils_absolute_path::AbsolutePathBuf;
use futures::SinkExt;
use futures::StreamExt;
use serde::de::DeserializeOwned;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tracing::warn;

const INVALID_REQUEST_ERROR_CODE: i64 = -32600;

// Runtime provenance describes the server filesystem, which may not use
// native path syntax. Validate its wire shape without resolving those paths.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)] // Used only to validate the original JSON kept by the facade.
struct RemoteRuntimeInfo {
    executable_path: Option<RemoteAbsolutePath>,
    install_method: String,
    package_layout: Option<RemotePackageLayout>,
    expected_local_binary_path: Option<RemoteAbsolutePath>,
    local_binary_match: Option<bool>,
    warnings: Vec<ServerRuntimeWarning>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
struct RemotePackageLayout {
    package_dir: RemoteAbsolutePath,
    bin_dir: RemoteAbsolutePath,
    resources_dir: Option<RemoteAbsolutePath>,
    path_dir: Option<RemoteAbsolutePath>,
}

#[derive(serde::Deserialize)]
#[serde(try_from = "String")]
struct RemoteAbsolutePath;

impl TryFrom<String> for RemoteAbsolutePath {
    type Error = &'static str;

    fn try_from(path: String) -> Result<Self, Self::Error> {
        if path.starts_with('/') || codex_utils_absolute_path::is_windows_absolute_path(&path) {
            Ok(Self)
        } else {
            Err("expected an absolute server path")
        }
    }
}

fn validate_initialize_result(raw: &JsonRpcResult) -> IoResult<()> {
    let object = raw.as_object().ok_or_else(|| IoError::new(ErrorKind::InvalidData, "initialize result must be an object"))?;
    for key in ["userAgent", "codexHome"] {
        if !object.get(key).is_some_and(|value| value.as_str().is_some_and(|text| !text.is_empty())) {
            return Err(IoError::new(ErrorKind::InvalidData, format!("initialize result requires nonempty string `{key}`")));
        }
    }
    for key in ["platformFamily", "platformOs"] {
        if object.get(key).is_some_and(|value| !value.is_null() && !value.is_string()) {
            return Err(IoError::new(ErrorKind::InvalidData, format!("initialize result has invalid `{key}`")));
        }
    }
    fn optional<T: DeserializeOwned>(raw: &JsonRpcResult, key: &str) -> IoResult<()> {
        if let Some(value) = raw.get(key).filter(|value| !value.is_null()) {
            T::deserialize(value).map_err(|error| IoError::new(ErrorKind::InvalidData, format!("invalid initialize `{key}`: {error}")))?;
        }
        Ok(())
    }
    optional::<codex_app_server_protocol_types::ServerBuildInfo>(raw, "buildInfo")?;
    optional::<RemoteRuntimeInfo>(raw, "runtimeInfo")?;
    optional::<codex_app_server_protocol_types::ServerCapabilities>(raw, "serverCapabilities")?;
    optional::<codex_app_server_protocol_types::ServerLocalWatermark>(raw, "localWatermark")?;
    Ok(())
}

pub(super) async fn initialize_remote_connection<S>(
    stream: &mut WebSocketStream<S>,
    endpoint: &str,
    params: InitializeParams,
    pending_event_capacity: usize,
    initialize_timeout: Duration,
    expected_home: Option<&AbsolutePathBuf>,
) -> IoResult<(PendingRemoteEvents, AppServerInitializeResponse)>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    timeout(initialize_timeout, async {
        let initialize_request_id = RequestId::String("initialize".to_string());
        let mut pending_events = PendingRemoteEvents::default();
        write_jsonrpc_message(
            stream,
            JSONRPCMessage::Request(jsonrpc_request_from_client_request(
                ClientRequest::Initialize {
                    request_id: initialize_request_id.clone(),
                    params,
                },
            )?),
            endpoint,
        )
        .await?;

        let initialize_response = loop {
            match stream.next().await {
                Some(Ok(Message::Text(text))) => {
                    let message = serde_json::from_str::<JSONRPCMessage>(&text).map_err(|err| {
                        IoError::other(format!(
                            "remote app server at `{endpoint}` sent invalid initialize response: {err}"
                        ))
                    })?;
                    match message {
                        JSONRPCMessage::Response(response) if response.id == initialize_request_id => {
                            validate_initialize_result(&response.result)?;
                            break Ok(AppServerInitializeResponse::from_json(response.result));
                        }
                        JSONRPCMessage::Error(error) if error.id == initialize_request_id => {
                            break Err(IoError::other(format!(
                                "remote app server at `{endpoint}` rejected initialize: {}",
                                error.error.message
                            )));
                        }
                        JSONRPCMessage::Notification(notification) => {
                            if let Some(event) = app_server_event_from_notification(notification)? {
                                if pending_events.events.len() >= pending_event_capacity {
                                    break Err(IoError::new(
                                        ErrorKind::InvalidData,
                                        format!(
                                            "remote app server at `{endpoint}` exceeded the pending initialize event capacity of {pending_event_capacity}"
                                        ),
                                    ));
                                }
                                let credit = pending_events.budget.try_acquire_wire(text.len())?;
                                pending_events.push_back(BudgetedRemoteEvent { event, _credit: Some(credit) })?;
                            }
                        }
                        JSONRPCMessage::Request(request) => {
                            let request_id = request.id.clone();
                            let method = request.method.clone();
                            let (code, message) = match ServerRequest::try_from(request) {
                                Ok(_) => (
                                    INVALID_REQUEST_ERROR_CODE,
                                    format!(
                                        "remote app-server request `{method}` is not supported before initialization completes"
                                    ),
                                ),
                                Err(err) => {
                                    warn!(target: super::REMOTE_LOG_TARGET, %err, method, "rejecting unknown remote app-server request during initialize");
                                    (
                                        if ServerRequest::is_known_method(&method) { INVALID_PARAMS_ERROR_CODE } else { METHOD_NOT_FOUND_ERROR_CODE },
                                        if ServerRequest::is_known_method(&method) { format!("invalid parameters for remote app-server request `{method}`: {err}") }
                                        else { format!("unsupported remote app-server request `{method}`") },
                                    )
                                }
                            };
                            write_jsonrpc_message(
                                stream,
                                JSONRPCMessage::Error(JSONRPCError {
                                    error: JSONRPCErrorError {
                                        code,
                                        message,
                                        data: None,
                                    },
                                    id: request_id,
                                }),
                                endpoint,
                            )
                            .await?;
                        }
                        JSONRPCMessage::Response(_) | JSONRPCMessage::Error(_) => {}
                    }
                }
                Some(Ok(Message::Binary(_)))
                | Some(Ok(Message::Ping(_)))
                | Some(Ok(Message::Pong(_)))
                | Some(Ok(Message::Frame(_))) => {}
                Some(Ok(Message::Close(frame))) => {
                    let reason = frame
                        .as_ref()
                        .map(|frame| frame.reason.to_string())
                        .filter(|reason| !reason.is_empty())
                        .unwrap_or_else(|| "connection closed during initialize".to_string());
                    break Err(IoError::new(
                        ErrorKind::ConnectionAborted,
                        format!(
                            "remote app server at `{endpoint}` closed during initialize: {reason}"
                        ),
                    ));
                }
                Some(Err(err)) => {
                    break Err(IoError::other(format!(
                        "remote app server at `{endpoint}` transport failed during initialize: {err}"
                    )));
                }
                None => {
                    break Err(IoError::new(
                        ErrorKind::UnexpectedEof,
                        format!("remote app server at `{endpoint}` closed during initialize"),
                    ));
                }
            }
        }?;

        if let Some(expected) = expected_home {
            validate_discovered_home(endpoint, initialize_response.codex_home(), expected)?;
        }

        write_jsonrpc_message(
            stream,
            JSONRPCMessage::Notification(jsonrpc_notification_from_client_notification(
                ClientNotification::Initialized,
            )),
            endpoint,
        )
        .await?;

        Ok((pending_events, initialize_response))
    })
    .await
    .map_err(|_| {
        IoError::new(
            ErrorKind::TimedOut,
            format!("timed out initializing remote app server at `{endpoint}`"),
        )
    })?
}

fn validate_discovered_home(
    endpoint: &str,
    advertised_home: Option<&str>,
    expected: &AbsolutePathBuf,
) -> IoResult<()> {
    let actual = advertised_home
        .map(std::path::Path::new)
        .filter(|home| home.is_absolute())
        .and_then(|home| AbsolutePathBuf::from_absolute_path(home).ok())
        .ok_or_else(|| {
            IoError::new(
                ErrorKind::InvalidData,
                format!(
                    "local app-server identity unavailable at `{endpoint}`; expected home `{}`",
                    expected.display()
                ),
            )
        })?;
    if !codex_utils_absolute_path::paths_match_after_normalization(expected, &actual) {
        return Err(IoError::new(
            ErrorKind::InvalidData,
            format!(
                "local app-server home mismatch at `{endpoint}`: expected `{}`, actual `{}`",
                expected.display(),
                actual.display()
            ),
        ));
    }
    Ok(())
}

async fn write_jsonrpc_message<S>(
    stream: &mut WebSocketStream<S>,
    message: JSONRPCMessage,
    endpoint: &str,
) -> IoResult<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let payload = serde_json::to_string(&message).map_err(IoError::other)?;
    stream
        .send(Message::Text(payload.into()))
        .await
        .map_err(|err| {
            IoError::other(format!(
                "failed to write websocket message to `{endpoint}`: {err}"
            ))
        })
}
