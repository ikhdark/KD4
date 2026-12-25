//! The enrollment record with its token freshness, plus the missing-server signal.

mod pairing_request;
mod persistence;
mod response_body;

use super::protocol::RemoteControlTarget;
use super::server_api::RemoteControlDeadline;
use axum::http::StatusCode;
use codex_state::RemoteControlEnrollmentRecord;
use std::fmt;
use std::io;
use std::io::ErrorKind;
use time::OffsetDateTime;
pub(crate) use response_body::format_headers;
pub(super) use pairing_request::ExpiredPairingCode;
pub(super) use pairing_request::PAIRING_UNAVAILABLE;
pub(super) use pairing_request::ensure_pairing_code_unexpired;
pub(super) use pairing_request::pairing_error_rejected_server_token;
pub(super) use pairing_request::pairing_error_requires_server_token_refresh;
pub(super) use persistence::load_persisted_remote_control_enrollment;
pub(super) use persistence::persist_remote_control_enrollment;
pub(super) use response_body::describe_remote_control_error_body;
pub(super) use response_body::format_remote_control_decode_error;
pub(super) use response_body::read_remote_control_enrollment_response_body;
pub(super) use response_body::read_remote_control_response_body_for_status;
use response_body::REMOTE_CONTROL_RESPONSE_READ_MAX_BYTES;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

const REMOTE_CONTROL_SERVER_TOKEN_REFRESH_SKEW_SECS: i64 = 5 * 60;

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
