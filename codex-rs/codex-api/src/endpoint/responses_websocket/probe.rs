//! Probe evidence keeps wire values available to callers, never in Debug or Display.

use super::ResponsesWebsocketClient;
use super::connect_websocket;
use super::merge_request_headers;
use super::pump::WsReceiveFailure;
use crate::error::ApiError;
use codex_client::TransportError;
use codex_http_client::HttpClientFactory;
use http::HeaderMap;
use http::StatusCode;
use serde::Deserialize;
use std::time::Duration;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;

/// Close frame information captured by a handshake probe.
#[derive(Clone, PartialEq, Eq)]
pub struct ResponsesWebsocketClose {
    /// WebSocket close code returned by the server, absent for an empty close frame.
    pub code: Option<String>,
    /// Human-readable close reason returned by the server.
    pub reason: String,
}

/// Result of a handshake-only Responses WebSocket probe.
#[derive(Clone, PartialEq, Eq)]
pub struct ResponsesWebsocketProbe {
    /// Redacted by callers before displaying or serializing support reports.
    pub url: String,
    /// HTTP status returned by the successful WebSocket upgrade.
    pub status: StatusCode,
    /// Allowlisted tracking headers, never included in Debug output.
    pub headers: HeaderMap,
    /// Whether the server reported reasoning support in the upgrade response.
    pub reasoning_included: bool,
    /// Whether the server returned a model catalog ETag in the upgrade response.
    pub models_etag_present: bool,
    /// Whether the server returned a server-selected model in the upgrade response.
    pub server_model_present: bool,
    /// Whether an explicit provider error envelope arrived after upgrade.
    pub rejection_observed: bool,
    /// Close frame received immediately after upgrade, when one arrives quickly.
    pub immediate_close: Option<ResponsesWebsocketClose>,
}

impl std::fmt::Debug for ResponsesWebsocketClose {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResponsesWebsocketClose")
            .field("code", &self.code)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for ResponsesWebsocketProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResponsesWebsocketProbe")
            .field("status", &self.status)
            .field("reasoning_included", &self.reasoning_included)
            .field("models_etag_present", &self.models_etag_present)
            .field("server_model_present", &self.server_model_present)
            .field("rejection_observed", &self.rejection_observed)
            .field("immediate_close", &self.immediate_close)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponsesWebsocketProbeFailureStage {
    Tls,
    Unknown,
}

/// A probe failure, including upgrade evidence observed before a later read failed.
#[derive(thiserror::Error)]
#[error("Responses WebSocket probe failed")]
pub struct ResponsesWebsocketProbeError {
    #[source]
    pub error: Box<ApiError>,
    pub stage: ResponsesWebsocketProbeFailureStage,
    pub status: Option<StatusCode>,
    /// Whether an explicit provider error envelope preceded the read failure.
    pub rejection_observed: bool,
    /// Only allowlisted tracking headers; values still require caller redaction.
    pub headers: Option<HeaderMap>,
}

impl ResponsesWebsocketProbeError {
    pub(super) fn before_upgrade(error: ApiError, stage: ResponsesWebsocketProbeFailureStage) -> Self {
        let (status, headers) = match &error {
            ApiError::Transport(TransportError::Http {
                status, headers, ..
            }) => (Some(*status), headers.as_ref().map(probe_tracking_headers)),
            _ => (None, None),
        };
        Self {
            error: Box::new(error),
            stage,
            status,
            rejection_observed: false,
            headers,
        }
    }
}

impl From<ApiError> for ResponsesWebsocketProbeError {
    fn from(error: ApiError) -> Self {
        Self::before_upgrade(error, ResponsesWebsocketProbeFailureStage::Unknown)
    }
}

impl std::fmt::Debug for ResponsesWebsocketProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResponsesWebsocketProbeError")
            .field("stage", &self.stage)
            .field("status", &self.status)
            .field("rejection_observed", &self.rejection_observed)
            .finish_non_exhaustive()
    }
}

impl ResponsesWebsocketClient {
    /// Opens a WebSocket connection long enough to validate the upgrade response.
    ///
    /// The probe uses the same URL construction, headers, authentication, TLS,
    /// and custom-CA path as a real Responses WebSocket connection, but it does
    /// not send a request frame. After the HTTP 101 upgrade succeeds, it waits
    /// briefly for an immediate server close frame so diagnostics can distinguish
    /// a usable connection from a policy rejection that closes right away.
    pub async fn probe_handshake(
        &self,
        http_client_factory: &HttpClientFactory,
        extra_headers: HeaderMap,
        default_headers: HeaderMap,
        immediate_close_timeout: Duration,
    ) -> Result<ResponsesWebsocketProbe, ResponsesWebsocketProbeError> {
        self.probe_handshake_inner(
            http_client_factory,
            extra_headers,
            default_headers,
            immediate_close_timeout,
            /*setup_deadline*/ None,
        )
        .await
    }

    /// Uses the caller's absolute setup deadline for the dial. The caller can still
    /// bound the entire probe, including its post-upgrade observation.
    pub async fn probe_handshake_with_deadline(
        &self,
        http_client_factory: &HttpClientFactory,
        extra_headers: HeaderMap,
        default_headers: HeaderMap,
        immediate_close_timeout: Duration,
        deadline: Instant,
    ) -> Result<ResponsesWebsocketProbe, ResponsesWebsocketProbeError> {
        self.probe_handshake_inner(
            http_client_factory,
            extra_headers,
            default_headers,
            immediate_close_timeout,
            Some(deadline),
        )
        .await
    }

    async fn probe_handshake_inner(
        &self,
        http_client_factory: &HttpClientFactory,
        extra_headers: HeaderMap,
        default_headers: HeaderMap,
        immediate_close_timeout: Duration,
        setup_deadline: Option<Instant>,
    ) -> Result<ResponsesWebsocketProbe, ResponsesWebsocketProbeError> {
        let ws_url = self
            .provider
            .websocket_url_for_path("responses")
            .map_err(|err| {
                ApiError::Transport(TransportError::Build(format!(
                    "failed to build websocket URL: {err}"
                )))
            })?;

        let mut headers =
            merge_request_headers(&self.provider.headers, extra_headers, default_headers);
        self.auth
            .try_add_auth_headers(&mut headers)
            .map_err(TransportError::from)
            .map_err(ApiError::from)?;

        let connected = codex_http_client::with_dispatch_guard(
            self.auth.dispatch_guard(),
            connect_websocket(
                ws_url.clone(),
                headers,
                http_client_factory,
                /*turn_state*/ None,
                setup_deadline,
            ),
        )
        .await?;
        let status = connected.response.status();
        let headers = probe_tracking_headers(connected.response.headers());
        let mut stream = connected.stream;
        let deadline = Instant::now() + immediate_close_timeout;
        let mut rejection_observed = false;
        let immediate_close = loop {
            if Instant::now() >= deadline {
                break None;
            }
            let message = match tokio::time::timeout_at(deadline, stream.next()).await {
                Ok(Some(Ok(message))) => message.message,
                Ok(Some(Err(WsReceiveFailure::Socket(err) | WsReceiveFailure::Local(err)))) => {
                    return Err(ResponsesWebsocketProbeError {
                        error: Box::new(ApiError::Stream(format!(
                            "failed to read websocket probe event: {err}"
                        ))),
                        stage: ResponsesWebsocketProbeFailureStage::Unknown,
                        status: Some(status),
                        rejection_observed,
                        headers: Some(headers.clone()),
                    });
                }
                Ok(Some(Err(WsReceiveFailure::Eof)) | None) | Err(_) => break None,
            };
            rejection_observed |= is_probe_rejection(&message);
            if let Some(close) = immediate_close_from_message(message) {
                break Some(close);
            }
        };

        Ok(ResponsesWebsocketProbe {
            url: ws_url.to_string(),
            status,
            headers,
            reasoning_included: connected.metadata.reasoning_included(),
            models_etag_present: connected.metadata.models_etag_present(),
            server_model_present: connected.metadata.server_model_present(),
            rejection_observed,
            immediate_close,
        })
    }
}

fn immediate_close_from_message(message: Message) -> Option<ResponsesWebsocketClose> {
    let Message::Close(frame) = message else {
        return None;
    };
    Some(
        frame
            .map(close_frame_to_probe)
            .unwrap_or(ResponsesWebsocketClose {
                code: None,
                reason: String::new(),
            }),
    )
}

fn close_frame_to_probe(frame: CloseFrame) -> ResponsesWebsocketClose {
    ResponsesWebsocketClose {
        code: Some(frame.code.to_string()),
        reason: frame.reason.to_string(),
    }
}

/// Reports only the presence of an explicit rejection, never any payload values.
pub(super) fn is_probe_rejection(message: &Message) -> bool {
    #[derive(Deserialize)]
    struct EventKind {
        #[serde(rename = "type")]
        kind: String,
    }

    let Message::Text(text) = message else {
        return false;
    };
    // Require a JSON object: serde structs can also deserialize from positional arrays.
    text.trim_start().starts_with('{')
        && serde_json::from_str::<EventKind>(text).is_ok_and(|event| event.kind == "error")
}

pub(super) fn probe_tracking_headers(source: &HeaderMap) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for name in ["x-request-id", "x-oai-request-id", "cf-ray", "x-ms-request-id"] {
        for value in source.get_all(name) {
            headers.append(name, value.clone());
        }
    }
    headers
}
