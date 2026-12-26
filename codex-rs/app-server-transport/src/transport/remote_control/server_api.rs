use super::REMOTE_CONTROL_INSTALLATION_ID_HEADER;
use super::RemoteControlServiceDeferred;
use super::auth::RemoteControlConnectionAuth;
use super::diagnostic_remote_control_url;
use super::enroll::MissingRemoteAppServer;
use super::enroll::RemoteControlEnrollment;
use super::enroll::RemoteControlServerTokenRefreshRequirement;
use super::enroll::describe_remote_control_error_body;
use super::enroll::format_headers;
use super::enroll::read_remote_control_enrollment_response_body;
use super::enroll::response_reports_missing_remote_app_server;
use super::protocol::EnrollRemoteServerRequest;
use super::protocol::EnrollRemoteServerResponse;
use super::protocol::RefreshRemoteServerRequest;
use super::protocol::RemoteControlTarget;
use super::protocol::remote_control_app_server_version;
use super::protocol::remote_control_user_agent;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use codex_http_client::RouteAwareClientPool;
use rand::RngExt;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::fmt;
use std::io;
use std::io::ErrorKind;
use std::time::Duration;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::time::Instant;
use tracing::warn;

const REMOTE_CONTROL_ENROLL_TIMEOUT: Duration = Duration::from_secs(30);
const REMOTE_CONTROL_SERVER_TOKEN_REFRESH_BACKOFF_MIN_SECS: u64 = 24;
const REMOTE_CONTROL_SERVER_TOKEN_REFRESH_BACKOFF_MAX_SECS: u64 = 36;

/// Relative advice uses elapsed time; an HTTP-date remains a wall deadline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RemoteControlDeadline {
    reported_at: Option<OffsetDateTime>,
    relative: Option<(Instant, Duration)>,
}

impl RemoteControlDeadline {
    /// RFC3339 wall-clock projection for callers, not an elapsed-time gate.
    pub(super) fn reported_at(self) -> Option<OffsetDateTime> {
        self.reported_at
    }

    pub(super) fn remaining(self) -> Duration {
        self.remaining_at(OffsetDateTime::now_utc(), Instant::now())
    }

    pub(super) fn remaining_at(self, wall_now: OffsetDateTime, elapsed_now: Instant) -> Duration {
        match self.relative {
            Some((start, duration)) => duration.saturating_sub(elapsed_now.saturating_duration_since(start)),
            None => self.reported_at.and_then(|date| Duration::try_from(date - wall_now).ok()).unwrap_or_default(),
        }
    }
}

#[derive(Default)]
pub(super) struct RemoteControlCooldown {
    relative: Option<RemoteControlDeadline>,
    absolute: Option<RemoteControlDeadline>,
}

impl RemoteControlCooldown {
    pub(super) fn extend(&mut self, deadline: RemoteControlDeadline) {
        // Preserve both clock domains: a wall-clock correction can reverse
        // which of the two deadlines imposes the longer remaining cooldown.
        let (slot, extends) = if deadline.relative.is_some() {
            let now = Instant::now();
            let wall = OffsetDateTime::now_utc();
            let extends = self.relative.is_none_or(|previous|
                deadline.remaining_at(wall, now) > previous.remaining_at(wall, now));
            (&mut self.relative, extends)
        } else {
            let extends = self
                .absolute
                .is_none_or(|previous| deadline.reported_at > previous.reported_at);
            (&mut self.absolute, extends)
        };
        if extends {
            *slot = Some(deadline);
        }
    }

    pub(super) fn active_deadline(&self) -> Option<RemoteControlDeadline> {
        let wall_now = OffsetDateTime::now_utc();
        let elapsed_now = Instant::now();
        [self.relative, self.absolute]
            .into_iter()
            .flatten()
            .map(|deadline| (deadline.remaining_at(wall_now, elapsed_now), deadline))
            .filter(|(remaining, _)| !remaining.is_zero())
            .max_by_key(|(remaining, _)| *remaining)
            .map(|(_, deadline)| deadline)
    }
}

#[derive(Debug)]
struct RemoteControlServerRequestError {
    message: String,
    status: Option<StatusCode>,
    retry_at: Option<RemoteControlDeadline>,
}

impl RemoteControlServerRequestError {
    fn io_error(
        message: String,
        status: Option<StatusCode>,
        retry_at: Option<RemoteControlDeadline>,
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
    client: &RouteAwareClientPool,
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
    client: &RouteAwareClientPool,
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
        && !next_refresh_at.remaining_at(now, Instant::now()).is_zero()
    {
        return Err(io::Error::new(
            ErrorKind::WouldBlock,
            RemoteControlServiceDeferred::new(next_refresh_at.reported_at()),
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
            let next_refresh_at = refresh_deferral(refresh_error.retry_at, now);
            let refresh_delay = next_refresh_at.remaining();
            enrollment.next_refresh_at = Some(next_refresh_at);
            let next_refresh_at = next_refresh_at.reported_at();
            if refresh_is_required {
                warn!(
                    refresh_url = %diagnostic_remote_control_url(&refresh_url),
                    server_id = %enrollment.server_id,
                    environment_id = %enrollment.environment_id,
                    error = %err,
                    ?refresh_delay,
                    ?next_refresh_at,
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
                ?next_refresh_at,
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
    client: &RouteAwareClientPool,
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
    let retry_at = request_state.record_retry_after_deadline(status, &headers);
    let body = read_remote_control_enrollment_response_body(response)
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
        let mfa_marker = mfa_diagnostic_marker(status, &body);
        let diagnostic = format!(
            "remote control {response_kind} failed at `{url_for_log}`: HTTP {status}{mfa_marker}, {headers_str}, body: {}",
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

fn mfa_diagnostic_marker(status: StatusCode, body: &[u8]) -> &'static str {
    #[derive(serde::Deserialize)]
    struct ForbiddenResponse {
        detail: String,
    }

    // Require an object: Serde can also decode structs from positional arrays.
    if status == StatusCode::FORBIDDEN
        && body.trim_ascii_start().starts_with(b"{")
        && serde_json::from_slice::<ForbiddenResponse>(body)
            .is_ok_and(|response| response.detail == "Multi-factor authentication required")
    {
        " (MFA required)"
    } else {
        ""
    }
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

// Enrollment and refresh use ChatGPT credentials. A 403 denies access, not
// a request to rotate those credentials. Relay tokens are handled separately.
pub(super) fn needs_account_auth_recovery(error: &io::Error) -> bool {
    remote_control_server_request_error(error)
        .is_some_and(|error| error.status == Some(StatusCode::UNAUTHORIZED))
}

pub(super) fn retryable_service_deadline(error: &io::Error) -> Option<Option<OffsetDateTime>> {
    let error = remote_control_server_request_error(error)?;
    error
        .status
        .is_some_and(is_retryable_service_status)
        .then_some(error.retry_at.and_then(RemoteControlDeadline::reported_at))
}

pub(super) fn is_retryable_service_status(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

fn remote_control_server_request_error(
    err: &io::Error,
) -> Option<&RemoteControlServerRequestError> {
    err.get_ref()?.downcast_ref()
}

pub(super) fn parse_retry_after(headers: &HeaderMap) -> Option<RemoteControlDeadline> {
    let retry_after = headers
        .get(axum::http::header::RETRY_AFTER)?
        .to_str()
        .ok()?;
    if !retry_after.is_empty() && retry_after.bytes().all(|b| b.is_ascii_digit()) {
        let delay = Duration::from_secs(retry_after.parse::<u64>().unwrap_or(u64::MAX));
        let start = Instant::now();
        let reported_at = time::Duration::try_from(delay).ok()
            .and_then(|duration| OffsetDateTime::now_utc().checked_add(duration));
        Some(RemoteControlDeadline {
            reported_at,
            relative: Some((start, delay)),
        })
    } else {
        Some(RemoteControlDeadline {
            reported_at: Some(OffsetDateTime::from(httpdate::parse_http_date(retry_after).ok()?)),
            relative: None,
        })
    }
}

fn refresh_deferral(
    retry_at: Option<RemoteControlDeadline>,
    wall_now: OffsetDateTime,
) -> RemoteControlDeadline {
    // Use accepted advice even if the body read consumed the entire delay.
    // Only an absent/invalid header uses jitter.
    retry_at.unwrap_or_else(|| {
        let delay = remote_control_server_token_refresh_backoff();
        let start = Instant::now();
        RemoteControlDeadline {
            reported_at: wall_now.checked_add(time::Duration::seconds(delay.as_secs() as i64)),
            relative: Some((start, delay)),
        }
    })
}

fn remote_control_server_token_refresh_backoff() -> Duration {
    Duration::from_secs(rand::rng().random_range(
        REMOTE_CONTROL_SERVER_TOKEN_REFRESH_BACKOFF_MIN_SECS
            ..=REMOTE_CONTROL_SERVER_TOKEN_REFRESH_BACKOFF_MAX_SECS,
    ))
}

