//! Owns the conversion between typed messages and remote JSON-RPC envelopes.

use std::io::Error as IoError;
use std::io::ErrorKind;
use std::io::Result as IoResult;

use codex_app_server_protocol_types::ClientNotification;
use codex_app_server_protocol_types::ClientRequest;
use codex_app_server_protocol_types::INVALID_PARAMS_ERROR_CODE;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::JSONRPCNotification;
use codex_app_server_protocol_types::JSONRPCRequest;
use codex_app_server_protocol_types::METHOD_NOT_FOUND_ERROR_CODE;
use codex_app_server_protocol_types::ServerRequest;
use codex_app_server_protocol_types::ServerNotification;
use crate::AppServerEvent;

pub(super) fn invalid_server_request(method: &str, error: &serde_json::Error) -> JSONRPCErrorError {
    let (code, message) = if ServerRequest::is_known_method(method) {
        (
            INVALID_PARAMS_ERROR_CODE,
            format!("invalid parameters for remote app-server request `{method}`: {error}"),
        )
    } else {
        (
            METHOD_NOT_FOUND_ERROR_CODE,
            format!("unsupported remote app-server request `{method}`"),
        )
    };
    JSONRPCErrorError { code, message, data: None }
}

pub(super) fn jsonrpc_request_from_client_request(request: ClientRequest) -> IoResult<JSONRPCRequest> {
    let mut request = JSONRPCRequest::try_from(request)
        .map_err(|err| IoError::new(ErrorKind::InvalidInput, err))?;
    request.trace = codex_otel::current_span_w3c_trace_context();
    Ok(request)
}

pub(super) fn jsonrpc_notification_from_client_notification(
    notification: ClientNotification,
) -> JSONRPCNotification {
    match JSONRPCNotification::try_from(notification) {
        Ok(notification) => notification,
        Err(err) => panic!("client notification should encode as JSON-RPC notification: {err}"),
    }
}

pub(in crate::remote) fn app_server_event_from_notification(
    notification: JSONRPCNotification,
) -> IoResult<Option<AppServerEvent>> {
    if !ServerNotification::is_known_method(&notification.method) {
        return Ok(None);
    }
    let method = notification.method.clone();
    ServerNotification::try_from(notification)
        .map(|notification| Some(AppServerEvent::ServerNotification(notification)))
        .map_err(|_| {
            IoError::new(
                ErrorKind::InvalidData,
                format!("invalid payload for known app-server notification `{method}`"),
            )
        })
}
