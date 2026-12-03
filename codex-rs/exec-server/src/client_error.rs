//! Classifies typed executor failures without treating error text as a retry signal.

use std::io::ErrorKind;

use http::StatusCode;
use tokio_tungstenite::tungstenite::Error as WebSocketError;
use tokio_tungstenite::tungstenite::error::ProtocolError;

use crate::ExecServerError;
use crate::client::is_retryable_registry_error;
use crate::rpc::SESSION_ALREADY_ATTACHED_ERROR_CODE;

impl ExecServerError {
    /// Accept a pre-launch OS refusal only from the executor's structured
    /// start response. An unacknowledged start or legacy error proves nothing.
    pub fn process_start_permission_scope(&self) -> Option<&'static str> {
        let data = self.process_start_refusal_data()?;
        if data.get("reason")?.as_str()? != "process_start_permission_denied" {
            return None;
        }
        match data.get("scope")?.as_str()? {
            "remote_process_cwd" => Some("remote_process_cwd"),
            "remote_process_executable" => Some("remote_process_executable"),
            "remote_process_launch" => Some("remote_process_launch"),
            _ => None,
        }
    }

    pub fn process_start_was_cancelled_before_launch(&self) -> bool {
        self.process_start_refusal_data()
            .and_then(|data| data.get("reason"))
            .and_then(serde_json::Value::as_str)
            == Some("process_start_cancelled")
    }

    fn process_start_refusal_data(&self) -> Option<&serde_json::Value> {
        let error = match self {
            Self::ProcessStart { source, .. } => source.as_ref(),
            other => other,
        };
        match error {
            Self::Server {
                code: crate::rpc::PROCESS_START_REFUSED_ERROR_CODE,
                data: Some(data),
                ..
            } => Some(data),
            _ => None,
        }
    }

    /// Identifies transient failures that read-only preparation can retry.
    ///
    /// Includes transient handshake responses and connection EOFs, including wrapped
    /// failures. Authentication, TLS, and malformed protocol errors are excluded.
    pub fn is_retryable_preparation_error(&self) -> bool {
        let mut error = self;
        while let Self::ConnectionAttempt(source) = error {
            error = source;
        }
        if is_retryable_registry_error(error) {
            return true;
        }
        match error {
            Self::Closed
            | Self::Disconnected(_)
            | Self::WebSocketConnectTimeout { .. }
            | Self::InitializeTimedOut { .. } => true,
            Self::WebSocketConnect { source, .. } => match source {
                WebSocketError::ConnectionClosed
                | WebSocketError::AlreadyClosed
                | WebSocketError::Protocol(
                    ProtocolError::HandshakeIncomplete
                    | ProtocolError::ResetWithoutClosingHandshake,
                ) => true,
                WebSocketError::Http(response) => {
                    response.status().is_server_error()
                        || matches!(
                            response.status(),
                            StatusCode::REQUEST_TIMEOUT
                                | StatusCode::CONFLICT
                                | StatusCode::TOO_MANY_REQUESTS
                        )
                }
                WebSocketError::Io(error) => matches!(
                    error.kind(),
                    ErrorKind::ConnectionRefused
                        | ErrorKind::ConnectionReset
                        | ErrorKind::ConnectionAborted
                        | ErrorKind::NetworkDown
                        | ErrorKind::NetworkUnreachable
                        | ErrorKind::HostUnreachable
                        | ErrorKind::BrokenPipe
                        | ErrorKind::NotConnected
                        | ErrorKind::UnexpectedEof
                        | ErrorKind::TimedOut
                ),
                _ => false,
            },
            Self::Server { code, .. } if *code == SESSION_ALREADY_ATTACHED_ERROR_CODE => true,
            _ => false,
        }
    }
}
