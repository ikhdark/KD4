//! Map upgrade, dispatch, provider and socket failures to API errors.

use crate::error::ApiError;
use crate::responses_stream::json_headers_to_http_headers;
use codex_http_client::TransportError;
use codex_protocol::error::WebsocketRecoveryReason;
use http::HeaderMap;
use http::StatusCode;
use serde::Deserialize;
use serde_json::Value;
use serde_json::map::Map as JsonMap;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::error::ProtocolError;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tracing::debug;
use url::Url;

const WEBSOCKET_CONNECTION_LIMIT_REACHED_CODE: &str = "websocket_connection_limit_reached";
const WEBSOCKET_CONNECTION_LIMIT_REACHED_MESSAGE: &str = "Responses websocket connection limit reached (60 minutes). Create a new websocket connection to continue.";
const PREVIOUS_RESPONSE_NOT_FOUND_CODE: &str = "previous_response_not_found";
const PREVIOUS_RESPONSE_NOT_FOUND_MESSAGE: &str =
    "Previous response was not found. Retrying the full request.";

// Tungstenite returns only the raw bytes read alongside a failed upgrade's
// headers. Don't let a prefix masquerade as a provider/authentication error.
// Preserve bodies that are already complete without attempting further reads.
fn complete_upgrade_rejection_body(
    status: StatusCode,
    headers: &HeaderMap,
    tail: Option<Vec<u8>>,
) -> Option<String> {
    if status.is_informational()
        || matches!(
            status,
            StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT | StatusCode::NOT_MODIFIED
        )
        || headers.contains_key(http::header::TRANSFER_ENCODING)
        || headers
            .get_all(http::header::CONTENT_ENCODING)
            .iter()
            .any(|value| !value.as_bytes().eq_ignore_ascii_case(b"identity"))
    {
        return None;
    }

    let lengths = headers.get_all(http::header::CONTENT_LENGTH);
    let mut lengths = lengths.iter();
    let length = lengths.next()?.to_str().ok()?;
    if lengths.next().is_some()
        || length.is_empty()
        || !length.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }

    let bytes = tail?;
    if length.parse::<usize>().ok()? != bytes.len() {
        return None;
    }
    String::from_utf8(bytes).ok()
}

pub(super) fn map_ws_error(err: WsError, url: &Url) -> ApiError {
    match err {
        WsError::Http(response) => {
            let status = response.status();
            let headers = response.headers().clone();
            let retry_after = codex_http_client::RetryAfter::from_headers(&headers);
            let body = complete_upgrade_rejection_body(status, &headers, response.into_body());
            if body.is_none() {
                debug!(
                    target: super::TRACE_TARGET,
                    %status,
                    "WebSocket upgrade rejection has no verified complete UTF-8 body"
                );
            }
            ApiError::Transport(TransportError::Http {
                status,
                url: Some(url.to_string()),
                headers: Some(headers),
                body,
                retry_after,
            })
        }
        WsError::ConnectionClosed | WsError::AlreadyClosed => {
            ApiError::WebsocketConnect("websocket closed during connection establishment".to_string())
        }
        WsError::Tls(error) if codex_http_client::is_permanent_connection_error(&error) => {
            ApiError::Transport(TransportError::Build(format!(
                "permanent websocket TLS configuration failure: {error}"
            )))
        }
        WsError::Url(err) => ApiError::Transport(TransportError::Build(format!(
            "invalid websocket configuration: {err}"
        ))),
        // Lost dispatch authority before any byte was sent. Match the HTTP and
        // WebSocket send paths: a request-build failure, not a transport fault
        // that would demote WebSockets for the session.
        WsError::Io(err)
            if err
                .get_ref()
                .is_some_and(
                    <dyn std::error::Error + Send + Sync>::is::<codex_websocket_client::DispatchRejected>,
                ) =>
        {
            ApiError::Transport(TransportError::Build(err.to_string()))
        }
        WsError::Io(err) if codex_http_client::is_permanent_connection_error(&err) => {
            ApiError::Transport(TransportError::Build(format!(
                "permanent websocket configuration failure: {err}"
            )))
        }
        // This adapter is only called by connector.connect, before a usable
        // socket or response.create exists. Established reads and ambiguous
        // writes have separate adapters and retain their replay budget.
        WsError::Io(err) => ApiError::WebsocketConnect(err.to_string()),
        other => ApiError::WebsocketConnect(other.to_string()),
    }
}

#[derive(Debug, Deserialize)]
struct WrappedWebsocketError {
    code: Option<String>,
    message: Option<String>,
    headers: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct WrappedWebsocketErrorEvent {
    status: Option<u16>,
    #[serde(default)]
    error: Option<WrappedWebsocketError>,
    #[serde(default)]
    headers: Option<JsonMap<String, Value>>,
}

pub(super) fn map_wrapped_websocket_error_event(
    envelope: &Value,
    original_payload: &str,
    received_at: Instant,
    admits_response_id: impl FnOnce(&str) -> bool,
) -> Option<ApiError> {
    // A late error can be the first frame dequeued after a new send. Honor
    // explicit response identities before granting any replay classification.
    let mut ids = [
        envelope.get("response_id"),
        envelope.get("response").and_then(|response| response.get("id")),
        envelope.get("error").and_then(|error| error.get("response_id")),
    ]
    .into_iter()
    .flatten()
    .filter(|id| !id.is_null());
    if let Some(id) = ids.next()
        && (id.as_str().is_none_or(|id| !admits_response_id(id))
            || ids.any(|other| id != other))
    {
        return Some(ApiError::invalid_response(
            "websocket error belongs to a different response",
        ));
    }
    let WrappedWebsocketErrorEvent { status, error, headers } =
        WrappedWebsocketErrorEvent::deserialize(envelope).ok()?;
    // Nested error headers describe this rejection, not the surrounding frame.
    // Keep top-level headers as a compatibility fallback.
    let mut headers = headers.as_ref().map(json_headers_to_http_headers);
    let mut retry_after = headers
        .as_ref()
        .and_then(|headers| codex_http_client::RetryAfter::from_headers_at(headers, received_at));
    if let Some(nested) = error.as_ref()
        .and_then(|error| error.headers.as_ref())
        .and_then(Value::as_object)
    {
        let nested = json_headers_to_http_headers(nested);
        retry_after = codex_http_client::RetryAfter::from_headers_at(&nested, received_at)
            .or(retry_after);
        headers.get_or_insert_with(HeaderMap::new)
            .extend(nested);
    }

    if let Some(error) = error.as_ref()
        && let Some(code) = error.code.as_deref()
        && let Some((reason, fallback_message)) = match code {
            WEBSOCKET_CONNECTION_LIMIT_REACHED_CODE => Some((
                WebsocketRecoveryReason::ConnectionLimitReached,
                WEBSOCKET_CONNECTION_LIMIT_REACHED_MESSAGE,
            )),
            PREVIOUS_RESPONSE_NOT_FOUND_CODE => Some((
                WebsocketRecoveryReason::PreviousResponseNotFound,
                PREVIOUS_RESPONSE_NOT_FOUND_MESSAGE,
            )),
            _ => None,
        }
    {
        return Some(ApiError::WebsocketRejected {
            reason,
            message: error
                .message
                .clone()
                .unwrap_or_else(|| fallback_message.to_string()),
            delay: retry_after,
        });
    }

    let status = StatusCode::from_u16(status?).ok()?;
    if status.is_success() {
        return None;
    }

    Some(ApiError::Transport(TransportError::Http {
        status,
        url: None,
        headers,
        body: Some(original_payload.to_owned()),
        retry_after,
    }))
}

pub(super) fn websocket_response_close_error(
    frame: Option<CloseFrame>,
    received_text: bool,
) -> ApiError {
    let mut message = "websocket closed by server before response.completed".to_string();
    let code = frame.as_ref().map(|frame| u16::from(frame.code));
    if let Some(frame) = frame {
        message.push_str(&format!(
            " (code {}, reason: {:?})",
            frame.code,
            frame.reason.as_str()
        ));
    }
    if code == Some(1009) && !received_text {
        return ApiError::WebsocketRejected {
            reason: codex_protocol::error::WebsocketRecoveryReason::MessageTooLarge,
            message,
            delay: None,
        };
    }
    ApiError::WebsocketClosed { code, message }
}

/// The pump or tungstenite proved rejection before writing this request.
pub(super) fn websocket_closed_before_dispatch() -> ApiError {
    ApiError::WebsocketRejected {
        reason: codex_protocol::error::WebsocketRecoveryReason::ConnectionClosedBeforeDispatch,
        message: "websocket closed before the request could be written".into(),
        delay: None,
    }
}

pub(super) fn websocket_dispatch_outcome_unknown(reason: impl std::fmt::Display) -> ApiError {
    ApiError::dispatch_outcome_unknown(format!(
        "{reason}; automatic replay was stopped to avoid duplicate generation."
    ))
}

pub(super) fn websocket_read_error(err: WsError, from_socket: bool) -> ApiError {
    let connection_interrupted = from_socket
        && match &err {
            WsError::ConnectionClosed
            | WsError::Protocol(ProtocolError::ResetWithoutClosingHandshake) => true,
            WsError::Io(error) => {
                matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::BrokenPipe
                        | std::io::ErrorKind::NotConnected
                        | std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::TimedOut
                ) || (cfg!(windows) && error.raw_os_error() == Some(10054)) // WSAECONNRESET
            }
            _ => false,
        };
    let message = match err {
        WsError::Protocol(ProtocolError::ResetWithoutClosingHandshake) => {
            "websocket closed before response.completed".to_string()
        }
        WsError::Protocol(_) => return ApiError::invalid_response("invalid websocket protocol frame"),
        WsError::Capacity(_) => return ApiError::invalid_response("websocket frame exceeds capacity"),
        WsError::Utf8(_) => return ApiError::invalid_response("invalid websocket UTF-8 message"),
        err => err.to_string(),
    };
    if connection_interrupted {
        ApiError::WebsocketStreamInterrupted(message)
    } else {
        ApiError::Stream(message)
    }
}
