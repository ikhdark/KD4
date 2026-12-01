//! Probe evidence keeps wire values available to callers, never in Debug or Display.

use crate::error::ApiError;
use codex_client::TransportError;
use http::HeaderMap;
use http::StatusCode;
use serde::Deserialize;
use tokio_tungstenite::tungstenite::Message;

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
