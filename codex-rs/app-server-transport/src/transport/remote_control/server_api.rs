use super::REMOTE_CONTROL_INSTALLATION_ID_HEADER;
use super::RemoteControlServiceDeferred;
use super::auth::RemoteControlConnectionAuth;
use super::diagnostic_remote_control_url;
use super::enroll::MissingRemoteAppServer;
use super::enroll::RemoteControlEnrollment;
use super::enroll::RemoteControlServerTokenRefreshRequirement;
use super::enroll::format_headers;
use super::enroll::describe_remote_control_error_body;
use super::enroll::response_reports_missing_remote_app_server;
use super::protocol::EnrollRemoteServerRequest;
use super::protocol::EnrollRemoteServerResponse;
use super::protocol::RefreshRemoteServerRequest;
use super::protocol::RemoteControlTarget;
use super::protocol::remote_control_app_server_version;
use super::protocol::remote_control_user_agent;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use codex_http_client::HttpClient;
use rand::RngExt;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::fmt;
use std::io;
use std::io::ErrorKind;
use std::time::Duration;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tracing::warn;

const REMOTE_CONTROL_ENROLL_TIMEOUT: Duration = Duration::from_secs(30);
const REMOTE_CONTROL_SERVER_TOKEN_REFRESH_BACKOFF_MIN_SECS: u64 = 24;
const REMOTE_CONTROL_SERVER_TOKEN_REFRESH_BACKOFF_MAX_SECS: u64 = 36;

#[derive(Debug)]
struct RemoteControlServerRequestError {
    message: String,
    status: Option<StatusCode>,
    retry_at: Option<OffsetDateTime>,
}

impl RemoteControlServerRequestError {
    fn io_error(
        message: String,
        status: Option<StatusCode>,
        retry_at: Option<OffsetDateTime>,
        timed_out: bool,
    ) -> io::Error {
        let kind = match status {
            Some(StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => ErrorKind::PermissionDenied,
            Some(StatusCode::NOT_FOUND) => ErrorKind::NotFound,
            Some(status) if timed_out && !status.is_client_error() => ErrorKind::TimedOut,
            None if timed_out => ErrorKind::TimedOut,
            Some(_) | None => ErrorKind::Other,
        };
        io::Error::new(
            kind,
            Self {
                message,
                status,
                retry_at,
            },
        )
    }

    fn is_transient(&self, kind: ErrorKind) -> bool {
        kind == ErrorKind::TimedOut
            || self.status.is_none()
            || self.status.is_some_and(is_retryable_service_status)
    }
}

impl fmt::Display for RemoteControlServerRequestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for RemoteControlServerRequestError {}


pub(super) async fn enroll_remote_control_server_with_client(
    client: &HttpClient,
    request_state: &super::RemoteControlEnrollmentState,
    remote_control_target: &RemoteControlTarget,
    auth: &RemoteControlConnectionAuth,
    installation_id: &str,
    server_name: &str,
) -> io::Result<RemoteControlEnrollment> {
    let enroll_url = &remote_control_target.enroll_url;
    let request = EnrollRemoteServerRequest {
        name: server_name.to_string(),
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        app_server_version: remote_control_app_server_version(),
        installation_id: installation_id.to_string(),
    };
    let enrollment_response = send_remote_control_server_request::<_, EnrollRemoteServerResponse>(
        client,
        request_state,
        enroll_url,
        auth,
        installation_id,
        &request,
        "enroll",
        "server enrollment",
        REMOTE_CONTROL_ENROLL_TIMEOUT,
    )
    .await?;
    let mut enrollment = RemoteControlEnrollment {
        remote_control_target: remote_control_target.clone(),
        account_id: auth.account_id.clone(),
        environment_id: enrollment_response.environment_id,
        server_id: enrollment_response.server_id,
        server_name: server_name.to_string(),
        remote_control_token: None,
        expires_at: None,
        next_refresh_at: None,
    };
    update_remote_control_server_token(
        &mut enrollment,
        enroll_url,
        enrollment_response.remote_control_token,
        enrollment_response.expires_at,
    )?;
    Ok(enrollment)
}

pub(super) async fn refresh_remote_control_server_with_client(
    client: &HttpClient,
    request_state: &super::RemoteControlEnrollmentState,
    auth: &RemoteControlConnectionAuth,
    installation_id: &str,
    enrollment: &mut RemoteControlEnrollment,
) -> io::Result<()> {
    let now = OffsetDateTime::now_utc();
    let refresh_requirement = enrollment.server_token_refresh_requirement_at(now);
    if refresh_requirement == RemoteControlServerTokenRefreshRequirement::NotNeeded {
        return Ok(());
    }
    if refresh_requirement == RemoteControlServerTokenRefreshRequirement::Required
        && let Some(next_refresh_at) = enrollment.next_refresh_at
        && next_refresh_at > now
    {
        return Err(io::Error::new(
            ErrorKind::WouldBlock,
            RemoteControlServiceDeferred::new(Some(next_refresh_at)),
        ));
    }
    let refresh_url = enrollment.remote_control_target.refresh_url.clone();
    let request = RefreshRemoteServerRequest {
        server_id: enrollment.server_id.clone(),
        installation_id: installation_id.to_string(),
    };
    let refreshed = match send_remote_control_server_request::<_, EnrollRemoteServerResponse>(
        client,
        request_state,
        &refresh_url,
        auth,
        installation_id,
        &request,
        "refresh",
        "server refresh",
        REMOTE_CONTROL_ENROLL_TIMEOUT,
    )
    .await
    {
        Ok(refreshed) => refreshed,
        Err(err) => {
            let Some(refresh_error) = remote_control_server_request_error(&err) else {
                return Err(err);
            };
            if !refresh_error.is_transient(err.kind()) {
                return Err(err);
            }
            let now = OffsetDateTime::now_utc();
            let refresh_is_required = enrollment.server_token_refresh_requirement_at(now)
                == RemoteControlServerTokenRefreshRequirement::Required;
            let (refresh_delay, next_refresh_at) = refresh_deferral(refresh_error.retry_at, now);
            enrollment.next_refresh_at = Some(next_refresh_at);
            if refresh_is_required {
                warn!(
                    refresh_url = %diagnostic_remote_control_url(&refresh_url),
                    server_id = %enrollment.server_id,
                    environment_id = %enrollment.environment_id,
                    error = %err,
                    ?refresh_delay,
                    %next_refresh_at,
                    "required remote control server token refresh failed; deferring next attempt"
                );
                return Err(err);
            }
            warn!(
                refresh_url = %diagnostic_remote_control_url(&refresh_url),
                server_id = %enrollment.server_id,
                environment_id = %enrollment.environment_id,
                error = %err,
                ?refresh_delay,
                %next_refresh_at,
                "proactive remote control server token refresh failed; continuing with valid token"
            );
            return Ok(());
        }
    };
    if refreshed.server_id != enrollment.server_id
        || refreshed.environment_id != enrollment.environment_id
    {
        return Err(io::Error::other(format!(
            "remote control server refresh returned mismatched enrollment: expected server_id={}, environment_id={}; got server_id={}, environment_id={}",
            enrollment.server_id,
            enrollment.environment_id,
            refreshed.server_id,
            refreshed.environment_id
        )));
    }

    update_remote_control_server_token(
        enrollment,
        &refresh_url,
        refreshed.remote_control_token,
        refreshed.expires_at,
    )
}

// Request construction keeps the transport, auth, diagnostics, and timeout inputs explicit.
#[allow(clippy::too_many_arguments)]
async fn send_remote_control_server_request<Request, Response>(
    client: &HttpClient,
    request_state: &super::RemoteControlEnrollmentState,
    url: &str,
    auth: &RemoteControlConnectionAuth,
    installation_id: &str,
    request: &Request,
    action: &str,
    response_kind: &str,
    timeout: Duration,
) -> io::Result<Response>
where
    Request: Serialize,
    Response: DeserializeOwned,
{
    let url_for_log = diagnostic_remote_control_url(url);
    let auth_headers = auth.request_headers()?;
    request_state.admit_request()?;
    let request = client
        .post(url)
        .timeout(timeout)
        .headers(auth_headers)
        .header(REMOTE_CONTROL_INSTALLATION_ID_HEADER, installation_id)
        .header("user-agent", remote_control_user_agent())
        .json(request);
    let response = auth
        .dispatch_request(request.send())
        .await?
        .map_err(|err| {
            let timed_out = err.is_timeout();
            RemoteControlServerRequestError::io_error(
                format!(
                    "failed to {action} remote control server at `{url_for_log}`: {}",
                    err.without_url()
                ),
                /*status*/ None,
                /*retry_at*/ None,
                timed_out,
            )
        })?;
    let headers = response.headers().clone();
    let status = response.status();
    let retry_at = request_state.record_retry_after(status, &headers);
    let body = super::enroll::read_remote_control_response_body_for_status(response)
        .await
        .map_err(|err| {
            let timed_out = err.kind() == ErrorKind::TimedOut;
            RemoteControlServerRequestError::io_error(
                format!(
                    "failed to read remote control {response_kind} response from `{url_for_log}`: {err}"
                ),
                Some(status),
                retry_at,
                timed_out,
            )
        })?;
    let body_preview = || describe_remote_control_error_body(&body);
    if !status.is_success() {
        let headers_str = format_headers(&headers);
        let diagnostic = format!(
            "remote control {response_kind} failed at `{url_for_log}`: HTTP {status}, {headers_str}, body: {}",
            body_preview()
        );
        if response_reports_missing_remote_app_server(status, &body) {
            return Err(MissingRemoteAppServer::io_error(diagnostic));
        }
        return Err(RemoteControlServerRequestError::io_error(
            diagnostic,
            Some(status),
            retry_at,
            /*timed_out*/ false,
        ));
    }

    serde_json::from_slice::<Response>(&body).map_err(|err| {
        let err = super::enroll::format_remote_control_decode_error(&err);
        let headers_str = format_headers(&headers);
        io::Error::other(format!(
            "failed to parse remote control {response_kind} response from `{url_for_log}`: HTTP {status}, {headers_str}, body: {}, decode error: {err}",
            body_preview()
        ))
    })
}

fn update_remote_control_server_token(
    enrollment: &mut RemoteControlEnrollment,
    url: &str,
    token: String,
    expires_at: String,
) -> io::Result<()> {
    let url = diagnostic_remote_control_url(url);
    let expires_at = OffsetDateTime::parse(&expires_at, &Rfc3339).map_err(|err| {
        io::Error::other(format!(
            "failed to parse remote control server token expiry from `{url}`: {err}"
        ))
    })?;
    if token.trim().is_empty() || expires_at <= OffsetDateTime::now_utc() {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("remote control server returned an empty or expired token from `{url}`"),
        ));
    }
    enrollment.remote_control_token = Some(token);
    enrollment.expires_at = Some(expires_at);
    enrollment.next_refresh_at = None;
    Ok(())
}

pub(super) fn retryable_service_deadline(error: &io::Error) -> Option<Option<OffsetDateTime>> {
    let error = remote_control_server_request_error(error)?;
    error
        .status
        .is_some_and(is_retryable_service_status)
        .then_some(error.retry_at)
}

pub(super) fn is_retryable_service_status(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

fn remote_control_server_request_error(
    err: &io::Error,
) -> Option<&RemoteControlServerRequestError> {
    err.get_ref()?.downcast_ref()
}

pub(super) fn parse_retry_after(
    headers: &HeaderMap,
    received_at: OffsetDateTime,
) -> Option<OffsetDateTime> {
    let retry_after = headers
        .get(axum::http::header::RETRY_AFTER)?
        .to_str()
        .ok()?;
    let retry_at = if let Ok(seconds) = retry_after.parse::<u64>() {
        let seconds = i64::try_from(seconds).ok()?;
        received_at.checked_add(time::Duration::seconds(seconds))?
    } else {
        OffsetDateTime::from(httpdate::parse_http_date(retry_after).ok()?)
    };
    Some(retry_at)
}

fn refresh_deferral(
    retry_at: Option<OffsetDateTime>,
    now: OffsetDateTime,
) -> (Duration, OffsetDateTime) {
    if let Some(retry_at) = retry_at {
        // A deadline accepted at headers stays accepted even if diagnostics
        // consumed its remaining delay. Only an absent/invalid header uses jitter.
        let delay = Duration::try_from(retry_at - now).unwrap_or(Duration::ZERO);
        return (delay, retry_at);
    }
    let delay = remote_control_server_token_refresh_backoff();
    let next_refresh_at = now + time::Duration::seconds(delay.as_secs() as i64);
    (delay, next_refresh_at)
}

fn remote_control_server_token_refresh_backoff() -> Duration {
    Duration::from_secs(rand::rng().random_range(
        REMOTE_CONTROL_SERVER_TOKEN_REFRESH_BACKOFF_MIN_SECS
            ..=REMOTE_CONTROL_SERVER_TOKEN_REFRESH_BACKOFF_MAX_SECS,
    ))
}

