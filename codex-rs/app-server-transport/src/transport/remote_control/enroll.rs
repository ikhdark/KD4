use super::RemoteControlEnrollmentLease;
use super::RemoteControlServiceDeferred;
use super::diagnostic_remote_control_url;
use super::protocol::RemoteControlPairingStatusRequest;
use super::protocol::RemoteControlTarget;
use super::protocol::StartRemoteControlPairingRequest;
use super::protocol::StartRemoteControlPairingResponse;
use super::server_api::RemoteControlDeadline;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use codex_app_server_protocol_types::RemoteControlPairingStartResponse;
use codex_app_server_protocol_types::RemoteControlPairingStatusResponse;
use codex_http_client::RouteAwareClientPool;
use codex_state::RemoteControlEnrollmentRecord;
use codex_state::StateRuntime;
use std::fmt;
use std::io;
use std::io::ErrorKind;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tracing::info;
use tracing::warn;

const REMOTE_CONTROL_PAIRING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const REMOTE_CONTROL_RESPONSE_BODY_MAX_BYTES: usize = 4096;
const REMOTE_CONTROL_RESPONSE_READ_MAX_BYTES: usize = 1024 * 1024;
const REMOTE_CONTROL_FAILURE_BODY_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(100);
const REMOTE_CONTROL_SERVER_TOKEN_REFRESH_SKEW_SECS: i64 = 5 * 60;

const REQUEST_ID_HEADER: &str = "x-request-id";
const OAI_REQUEST_ID_HEADER: &str = "x-oai-request-id";
const CF_RAY_HEADER: &str = "cf-ray";
const REMOTE_APP_SERVER_NOT_FOUND_DETAIL: &str = "Remote app server not found";

#[derive(Debug)]
pub(super) struct MissingRemoteAppServer(String);

impl MissingRemoteAppServer {
    pub(super) fn io_error(diagnostic: String) -> io::Error {
        io::Error::new(ErrorKind::NotFound, Self(diagnostic))
    }
}

impl fmt::Display for MissingRemoteAppServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MissingRemoteAppServer {}

pub(super) fn is_missing_remote_app_server(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(<dyn std::error::Error + Send + Sync>::is::<MissingRemoteAppServer>)
}

// A generic routing 404 is not evidence that the selected server was removed.
pub(super) fn response_reports_missing_remote_app_server(status: StatusCode, body: &[u8]) -> bool {
    #[derive(serde::Deserialize)]
    struct MissingServerResponse {
        detail: String,
    }

    status == StatusCode::NOT_FOUND
        && body.len() <= REMOTE_CONTROL_RESPONSE_READ_MAX_BYTES
        && body
            .iter()
            .copied()
            .find(|byte| !byte.is_ascii_whitespace())
            == Some(b'{')
        && serde_json::from_slice::<MissingServerResponse>(body)
            .is_ok_and(|response| response.detail == REMOTE_APP_SERVER_NOT_FOUND_DETAIL)
}

#[derive(Debug)]
enum PairingCredentialError {
    Unavailable,
    Rejected(String),
}

impl fmt::Display for PairingCredentialError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => formatter
                .write_str("remote control pairing is unavailable until enrollment completes"),
            Self::Rejected(diagnostic) => formatter.write_str(diagnostic),
        }
    }
}

impl std::error::Error for PairingCredentialError {}

pub(super) fn pairing_error_requires_server_token_refresh(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(<dyn std::error::Error + Send + Sync>::is::<PairingCredentialError>)
}

pub(super) fn pairing_error_rejected_server_token(error: &io::Error) -> bool {
    matches!(
        error
            .get_ref()
            .and_then(|cause| cause.downcast_ref::<PairingCredentialError>()),
        Some(PairingCredentialError::Rejected(_))
    )
}

#[derive(Debug)]
pub(super) struct ExpiredPairingCode;

impl fmt::Display for ExpiredPairingCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("remote control pairing code expired before it could be returned")
    }
}

impl std::error::Error for ExpiredPairingCode {}

pub(super) fn ensure_pairing_code_unexpired(expires_at: i64) -> io::Result<()> {
    if expires_at <= OffsetDateTime::now_utc().unix_timestamp() {
        return Err(io::Error::new(ErrorKind::TimedOut, ExpiredPairingCode));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RemoteControlEnrollment {
    pub(super) remote_control_target: RemoteControlTarget,
    pub(super) account_id: String,
    pub(super) environment_id: String,
    pub(super) server_id: String,
    pub(super) server_name: String,
    pub(super) remote_control_token: Option<String>,
    pub(super) expires_at: Option<OffsetDateTime>,
    pub(super) next_refresh_at: Option<RemoteControlDeadline>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RemoteControlServerTokenRefreshRequirement {
    Required,
    Proactive,
    NotNeeded,
}

impl RemoteControlEnrollment {
    pub(super) fn from_persisted(
        target: &RemoteControlTarget,
        record: RemoteControlEnrollmentRecord,
    ) -> Self {
        Self {
            remote_control_target: target.clone(),
            account_id: record.account_id,
            environment_id: record.environment_id,
            server_id: record.server_id,
            server_name: record.server_name,
            remote_control_token: None,
            expires_at: None,
            next_refresh_at: None,
        }
    }


    pub(super) async fn start_pairing_with_client(
        &self,
        client: &RouteAwareClientPool,
        request_state: &super::RemoteControlEnrollmentState,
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


    pub(super) async fn pairing_status_with_client(
        &self,
        client: &RouteAwareClientPool,
        request_state: &super::RemoteControlEnrollmentState,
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

    pub(super) fn server_token_refresh_requirement(
        &self,
    ) -> RemoteControlServerTokenRefreshRequirement {
        self.server_token_refresh_requirement_at(OffsetDateTime::now_utc())
    }

    pub(super) fn should_refresh_server_token(&self) -> bool {
        // Critical-path consumers can already use a proactive-window token.
        // Do not race a potentially rotating refresh against that bearer; defer
        // refresh until expiry/missing credentials or an actual auth rejection.
        self.server_token_refresh_requirement()
            == RemoteControlServerTokenRefreshRequirement::Required
    }

    pub(super) fn server_token_refresh_requirement_at(
        &self,
        now: OffsetDateTime,
    ) -> RemoteControlServerTokenRefreshRequirement {
        let Some(expires_at) = self
            .remote_control_token
            .as_deref()
            .filter(|token| !token.trim().is_empty())
            .and(self.expires_at)
        else {
            return RemoteControlServerTokenRefreshRequirement::Required;
        };
        if expires_at <= now {
            return RemoteControlServerTokenRefreshRequirement::Required;
        }
        if expires_at > now + time::Duration::seconds(REMOTE_CONTROL_SERVER_TOKEN_REFRESH_SKEW_SECS)
            || self
                .next_refresh_at
                .is_some_and(|deadline| {
                    !deadline.remaining_at(now, tokio::time::Instant::now()).is_zero()
                })
        {
            return RemoteControlServerTokenRefreshRequirement::NotNeeded;
        }
        RemoteControlServerTokenRefreshRequirement::Proactive
    }

    pub(super) fn clear_server_token(&mut self) {
        self.remote_control_token = None;
        self.expires_at = None;
    }
}

fn pairing_http_error(
    status: StatusCode,
    retry_at: Option<OffsetDateTime>,
    body: &[u8],
    error_kind: ErrorKind,
    diagnostic: String,
) -> io::Error {
    if super::server_api::is_retryable_service_status(status) {
        RemoteControlServiceDeferred::from_response(retry_at, diagnostic)
    } else if response_reports_missing_remote_app_server(status, body) {
        MissingRemoteAppServer::io_error(diagnostic)
    } else if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        io::Error::new(error_kind, PairingCredentialError::Rejected(diagnostic))
    } else {
        io::Error::new(error_kind, diagnostic)
    }
}

pub(super) async fn load_persisted_remote_control_enrollment(
    state_db: Option<&StateRuntime>,
    remote_control_target: &RemoteControlTarget,
    account_id: &str,
    app_server_client_name: Option<&str>,
) -> io::Result<Option<RemoteControlEnrollment>> {
    let Some(state_db) = state_db else {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            format!(
                "remote control enrollment cache unavailable because sqlite state db is disabled: websocket_url={}, account_id={}, app_server_client_name={:?}",
                diagnostic_remote_control_url(&remote_control_target.websocket_url),
                account_id,
                app_server_client_name,
            ),
        ));
    };
    let enrollment = match state_db
        .get_remote_control_enrollment(
            &remote_control_target.websocket_url,
            account_id,
            app_server_client_name,
        )
        .await
    {
        Ok(enrollment) => enrollment,
        Err(err) => {
            warn!(
                "failed to load persisted remote control enrollment: websocket_url={}, account_id={}, app_server_client_name={:?}, err={err}",
                diagnostic_remote_control_url(&remote_control_target.websocket_url),
                account_id,
                app_server_client_name,
            );
            return Err(io::Error::other(err));
        }
    };

    match enrollment {
        Some(enrollment) => {
            info!(
                "reusing persisted remote control enrollment: websocket_url={}, account_id={}, app_server_client_name={:?}, server_id={}, environment_id={}",
                diagnostic_remote_control_url(&remote_control_target.websocket_url),
                account_id,
                app_server_client_name,
                enrollment.server_id,
                enrollment.environment_id
            );
            Ok(Some(RemoteControlEnrollment::from_persisted(
                remote_control_target,
                enrollment,
            )))
        }
        None => {
            info!(
                "no persisted remote control enrollment found: websocket_url={}, account_id={}, app_server_client_name={:?}",
                diagnostic_remote_control_url(&remote_control_target.websocket_url),
                account_id,
                app_server_client_name,
            );
            Ok(None)
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn persist_remote_control_enrollment<G: Send + 'static>(
    lease: &RemoteControlEnrollmentLease<'_>,
    state_db: &StateRuntime,
    remote_control_target: &RemoteControlTarget,
    account_id: &str,
    app_server_client_name: Option<&str>,
    enrollment: &RemoteControlEnrollment,
    remote_control_enabled: Option<bool>,
    guards: G,
) -> io::Result<G> {
    let state_db = state_db.clone();
    let remote_control_target = remote_control_target.clone();
    let account_id = account_id.to_string();
    let app_server_client_name = app_server_client_name.map(str::to_string);
    let enrollment = enrollment.clone();
    let ((guards, _), ()) = lease
        .state
        .run_persistence(
            Some(&lease.lifecycle),
            (guards, lease.permit.clone()),
            async move {
                update_persisted_remote_control_enrollment(
                    Some(&state_db),
                    &remote_control_target,
                    &account_id,
                    app_server_client_name.as_deref(),
                    Some(&enrollment),
                    remote_control_enabled,
                )
                .await
            },
        )
        .await?;
    Ok(guards)
}

pub(super) async fn update_persisted_remote_control_enrollment(
    state_db: Option<&StateRuntime>,
    remote_control_target: &RemoteControlTarget,
    account_id: &str,
    app_server_client_name: Option<&str>,
    enrollment: Option<&RemoteControlEnrollment>,
    remote_control_enabled: Option<bool>,
) -> io::Result<()> {
    let Some(state_db) = state_db else {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            format!(
                "remote control enrollment persistence unavailable because sqlite state db is disabled: websocket_url={}, account_id={}, app_server_client_name={:?}, has_enrollment={}",
                diagnostic_remote_control_url(&remote_control_target.websocket_url),
                account_id,
                app_server_client_name,
                enrollment.is_some()
            ),
        ));
    };
    if let &Some(enrollment) = &enrollment
        && enrollment.account_id != account_id
    {
        return Err(io::Error::other(format!(
            "enrollment account_id does not match expected account_id `{account_id}`"
        )));
    }

    if let Some(enrollment) = enrollment {
        state_db
            .upsert_remote_control_enrollment(&RemoteControlEnrollmentRecord {
                websocket_url: remote_control_target.websocket_url.clone(),
                account_id: account_id.to_string(),
                app_server_client_name: app_server_client_name.map(str::to_string),
                server_id: enrollment.server_id.clone(),
                environment_id: enrollment.environment_id.clone(),
                server_name: enrollment.server_name.clone(),
                remote_control_enabled,
            })
            .await
            .map_err(io::Error::other)?;
        info!(
            "persisted remote control enrollment: websocket_url={}, account_id={}, app_server_client_name={:?}, server_id={}, environment_id={}",
            diagnostic_remote_control_url(&remote_control_target.websocket_url),
            account_id,
            app_server_client_name,
            enrollment.server_id,
            enrollment.environment_id
        );
        Ok(())
    } else {
        let rows_affected = state_db
            .delete_remote_control_enrollment(
                &remote_control_target.websocket_url,
                account_id,
                app_server_client_name,
            )
            .await
            .map_err(io::Error::other)?;
        info!(
            "cleared persisted remote control enrollment: websocket_url={}, account_id={}, app_server_client_name={:?}, rows_affected={rows_affected}",
            diagnostic_remote_control_url(&remote_control_target.websocket_url),
            account_id,
            app_server_client_name,
        );
        Ok(())
    }
}

// Enrollment and pairing consume the full bounded body to distinguish a
// deleted server from a generic 404. These requests have a total HTTP timeout,
// including the body; a read error must leave the original 404 unclassified.
pub(super) async fn read_remote_control_enrollment_response_body(
    response: codex_http_client::HttpResponse,
) -> io::Result<Vec<u8>> {
    if response.status() == StatusCode::NOT_FOUND {
        return Ok(read_remote_control_response_body(response).await.unwrap_or_default());
    }
    read_remote_control_response_body_for_status(response).await
}

// For other statuses, body reads are best-effort diagnostics, not recovery input.
pub(super) async fn read_remote_control_response_body_for_status(
    mut response: codex_http_client::HttpResponse,
) -> io::Result<Vec<u8>> {
    if response.status().is_success() {
        return read_remote_control_response_body(response).await;
    }
    let diagnostics = async {
        let mut body = Vec::new();
        // Only report the size of a complete diagnostic body.
        while let Some(chunk) = response.chunk().await.ok()? {
            if chunk.len() > REMOTE_CONTROL_RESPONSE_BODY_MAX_BYTES - body.len() {
                return None;
            }
            body.extend_from_slice(&chunk);
        }
        Some(body)
    };
    Ok(tokio::time::timeout(REMOTE_CONTROL_FAILURE_BODY_TIMEOUT, diagnostics)
        .await
        .ok()
        .flatten()
        .unwrap_or_default())
}

pub(super) async fn read_remote_control_response_body(
    mut response: codex_http_client::HttpResponse,
) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|err| {
        io::Error::new(
            if err.is_timeout() {
                ErrorKind::TimedOut
            } else {
                ErrorKind::Other
            },
            err.without_url(),
        )
    })? {
        if chunk.len() > REMOTE_CONTROL_RESPONSE_READ_MAX_BYTES - body.len() {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "remote control response exceeds 1 MiB limit",
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

pub(super) fn format_remote_control_decode_error(err: &serde_json::Error) -> String {
    // Serde's display text can echo a credential supplied as an unexpected value.
    format!(
        "{:?} at line {} column {}",
        err.classify(),
        err.line(),
        err.column()
    )
}

pub(super) fn describe_remote_control_error_body(body: &[u8]) -> String {
    // Error bodies can echo the original credential-bearing URL, including
    // inside free-form JSON messages. Log size, not server-controlled content.
    format!("{} bytes (content omitted)", body.len())
}

pub(crate) fn format_headers(headers: &HeaderMap) -> String {
    let request_id_str = headers
        .get(REQUEST_ID_HEADER)
        .or_else(|| headers.get(OAI_REQUEST_ID_HEADER))
        .map(|value| value.to_str().unwrap_or("<invalid utf-8>").to_owned())
        .unwrap_or_else(|| "<none>".to_owned());
    let cf_ray_str = headers
        .get(CF_RAY_HEADER)
        .map(|value| value.to_str().unwrap_or("<invalid utf-8>").to_owned())
        .unwrap_or_else(|| "<none>".to_owned());
    format!("request-id: {request_id_str}, cf-ray: {cf_ray_str}")
}

