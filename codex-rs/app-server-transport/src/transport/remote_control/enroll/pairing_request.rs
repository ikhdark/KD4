//! Owns the pairing calls made with an enrolled server's token.

use std::fmt;
use std::io::ErrorKind;
use std::io;

use axum::http::StatusCode;
use codex_app_server_protocol_types::RemoteControlPairingStartResponse;
use codex_app_server_protocol_types::RemoteControlPairingStatusResponse;
use codex_http_client::RouteAwareClientPool;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::MissingRemoteAppServer;
use super::RemoteControlEnrollment;
use super::RemoteControlServerTokenRefreshRequirement;
use super::response_body::describe_remote_control_error_body;
use super::response_body::format_headers;
use super::response_body::format_remote_control_decode_error;
use super::response_body::read_remote_control_enrollment_response_body;
use super::response_reports_missing_remote_app_server;
use super::super::RemoteControlServiceDeferred;
use super::super::diagnostic_remote_control_url;
use super::super::protocol::RemoteControlPairingStatusRequest;
use super::super::protocol::StartRemoteControlPairingRequest;
use super::super::protocol::StartRemoteControlPairingResponse;

pub(in crate::transport::remote_control) const PAIRING_UNAVAILABLE: &str =
    "remote control pairing is unavailable until enrollment completes";

const REMOTE_CONTROL_PAIRING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Debug)]
enum PairingCredentialError {
    Unavailable,
    Rejected(String),
}

impl fmt::Display for PairingCredentialError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => formatter
                .write_str(PAIRING_UNAVAILABLE),
            Self::Rejected(diagnostic) => formatter.write_str(diagnostic),
        }
    }
}

impl std::error::Error for PairingCredentialError {}

pub(in crate::transport::remote_control) fn pairing_error_requires_server_token_refresh(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(<dyn std::error::Error + Send + Sync>::is::<PairingCredentialError>)
}

pub(in crate::transport::remote_control) fn pairing_error_rejected_server_token(error: &io::Error) -> bool {
    matches!(
        error
            .get_ref()
            .and_then(|cause| cause.downcast_ref::<PairingCredentialError>()),
        Some(PairingCredentialError::Rejected(_))
    )
}

#[derive(Debug)]
pub(in crate::transport::remote_control) struct ExpiredPairingCode;

impl fmt::Display for ExpiredPairingCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("remote control pairing code expired before it could be returned")
    }
}

impl std::error::Error for ExpiredPairingCode {}

pub(in crate::transport::remote_control) fn ensure_pairing_code_unexpired(expires_at: i64) -> io::Result<()> {
    if expires_at <= OffsetDateTime::now_utc().unix_timestamp() {
        return Err(io::Error::new(ErrorKind::TimedOut, ExpiredPairingCode));
    }
    Ok(())
}

impl RemoteControlEnrollment {
    pub(in crate::transport::remote_control) async fn start_pairing_with_client(
        &self,
        client: &RouteAwareClientPool,
        request_state: &super::super::RemoteControlEnrollmentState,
        request: StartRemoteControlPairingRequest,
    ) -> io::Result<RemoteControlPairingStartResponse> {
        let remote_control_token = self.pairing_server_token()?;

        request_state.admit_request()?;
        let response = client
            .post(&self.remote_control_target.pair_url)
            .timeout(REMOTE_CONTROL_PAIRING_TIMEOUT)
            .bearer_auth(remote_control_token)
            .json(&request)
            .send()
            .await
            .map_err(|err| {
                io::Error::other(format!(
                    "failed to start remote control pairing at `{}`: {}",
                    diagnostic_remote_control_url(&self.remote_control_target.pair_url),
                    err.without_url(),
                ))
            })?;
        let headers = response.headers().clone();
        let status = response.status();
        let retry_at = request_state.record_retry_after(status, &headers);
        let body = read_remote_control_enrollment_response_body(response)
            .await
            .map_err(|err| {
                io::Error::other(format!(
                    "failed to read remote control pairing response from `{}`: {err}",
                    diagnostic_remote_control_url(&self.remote_control_target.pair_url),
                ))
            })?;
        let body_preview = || describe_remote_control_error_body(&body);
        if !status.is_success() {
            let error_kind = match status.as_u16() {
                401 | 403 => ErrorKind::PermissionDenied,
                404 => ErrorKind::NotFound,
                _ => ErrorKind::Other,
            };
            return Err(pairing_http_error(
                status,
                retry_at,
                &body,
                error_kind,
                format!(
                    "remote control pairing failed at `{}`: HTTP {status}, {}, body: {}",
                    diagnostic_remote_control_url(&self.remote_control_target.pair_url),
                    format_headers(&headers),
                    body_preview()
                ),
            ));
        }

        let pairing = serde_json::from_slice::<StartRemoteControlPairingResponse>(&body).map_err(
            |err| {
                let err = format_remote_control_decode_error(&err);
                io::Error::other(format!(
                    "failed to parse remote control pairing response from `{}`: HTTP {status}, {}, body: {}, decode error: {err}",
                    diagnostic_remote_control_url(&self.remote_control_target.pair_url),
                    format_headers(&headers),
                    body_preview()
                ))
            },
        )?;
        let StartRemoteControlPairingResponse {
            pairing_code,
            manual_pairing_code,
            server_id,
            environment_id,
            expires_at,
        } = pairing;
        if server_id != self.server_id || environment_id != self.environment_id {
            return Err(io::Error::other(format!(
                "remote control pairing returned mismatched enrollment: expected server_id={}, environment_id={}; got server_id={}, environment_id={}",
                self.server_id, self.environment_id, server_id, environment_id
            )));
        }
        let expires_at = OffsetDateTime::parse(&expires_at, &Rfc3339)
            .map_err(|err| {
                io::Error::new(
                    ErrorKind::InvalidData,
                    format!(
                        "failed to parse remote control pairing response from `{}`: HTTP {status}, {}, body: {}, expires_at parse error: {err}",
                        diagnostic_remote_control_url(&self.remote_control_target.pair_url),
                        format_headers(&headers),
                        body_preview()
                    ),
                )
            })?
            .unix_timestamp();
        ensure_pairing_code_unexpired(expires_at)?;

        Ok(RemoteControlPairingStartResponse {
            pairing_code,
            manual_pairing_code,
            environment_id,
            expires_at,
        })
    }

    pub(in crate::transport::remote_control) async fn pairing_status_with_client(
        &self,
        client: &RouteAwareClientPool,
        request_state: &super::super::RemoteControlEnrollmentState,
        request: RemoteControlPairingStatusRequest,
    ) -> io::Result<RemoteControlPairingStatusResponse> {
        let remote_control_token = self.pairing_server_token()?;

        request_state.admit_request()?;
        let response = client
            .post(&self.remote_control_target.pair_status_url)
            .timeout(REMOTE_CONTROL_PAIRING_TIMEOUT)
            .bearer_auth(remote_control_token)
            .json(&request)
            .send()
            .await
            .map_err(|err| {
                io::Error::other(format!(
                    "failed to check remote control pairing status at `{}`: {}",
                    diagnostic_remote_control_url(&self.remote_control_target.pair_status_url),
                    err.without_url(),
                ))
            })?;
        let headers = response.headers().clone();
        let status = response.status();
        let retry_at = request_state.record_retry_after(status, &headers);
        let body = read_remote_control_enrollment_response_body(response)
            .await
            .map_err(|err| {
                io::Error::other(format!(
                    "failed to read remote control pairing status response from `{}`: {err}",
                    diagnostic_remote_control_url(&self.remote_control_target.pair_status_url),
                ))
            })?;
        let body_preview = || describe_remote_control_error_body(&body);
        if !status.is_success() {
            let error_kind = match status.as_u16() {
                401 | 403 => ErrorKind::PermissionDenied,
                404 | 410 => ErrorKind::InvalidInput,
                _ => ErrorKind::Other,
            };
            return Err(pairing_http_error(
                status,
                retry_at,
                &body,
                error_kind,
                format!(
                    "remote control pairing status failed at `{}`: HTTP {status}, {}, body: {}",
                    diagnostic_remote_control_url(&self.remote_control_target.pair_status_url),
                    format_headers(&headers),
                    body_preview()
                ),
            ));
        }

        let response = serde_json::from_slice::<RemoteControlPairingStatusResponse>(&body)
            .map_err(|err| {
                let err = format_remote_control_decode_error(&err);
                io::Error::other(format!(
                    "failed to parse remote control pairing status response from `{}`: HTTP {status}, {}, body: {}, decode error: {err}",
                    diagnostic_remote_control_url(&self.remote_control_target.pair_status_url),
                    format_headers(&headers),
                    body_preview()
                ))
            })?;
        Ok(response)
    }

    fn pairing_server_token(&self) -> io::Result<&str> {
        if self.server_token_refresh_requirement()
            != RemoteControlServerTokenRefreshRequirement::Required
            && let Some(token) = self.remote_control_token.as_deref()
        {
            return Ok(token);
        }
        Err(io::Error::new(
            ErrorKind::InvalidInput,
            PairingCredentialError::Unavailable,
        ))
    }
}

fn pairing_http_error(
    status: StatusCode,
    retry_at: Option<OffsetDateTime>,
    body: &[u8],
    error_kind: ErrorKind,
    diagnostic: String,
) -> io::Error {
    if super::super::server_api::is_retryable_service_status(status) {
        RemoteControlServiceDeferred::from_response(retry_at, diagnostic)
    } else if response_reports_missing_remote_app_server(status, body) {
        MissingRemoteAppServer::io_error(diagnostic)
    } else if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        io::Error::new(error_kind, PairingCredentialError::Rejected(diagnostic))
    } else {
        io::Error::new(error_kind, diagnostic)
    }
}
