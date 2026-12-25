//! Owns checking which thread a request names.

use super::super::JSONRPCErrorError;
use super::super::Result;
use super::super::ThreadId;
use super::super::invalid_request;

/// Result of validating a thread ID at the request boundary.
///
/// Resume and fork may address a rollout by path, so an invalid ID is not
/// always an error. Keeping the validation result lets those flows defer the
/// error until the ID is required without parsing the same input again.
pub(super) enum ParsedThreadId {
    Valid(ThreadId),
    Invalid(String),
}

pub(super) fn invalid_session_id(error: &impl std::fmt::Display) -> String {
    format!("invalid session id: {error}")
}

impl ParsedThreadId {
    pub(super) fn parse(thread_id: &str) -> Self {
        match ThreadId::from_string(thread_id) {
            Ok(thread_id) => Self::Valid(thread_id),
            Err(error) => Self::Invalid(error.to_string()),
        }
    }

    pub(super) fn valid(&self) -> Option<ThreadId> {
        match self {
            Self::Valid(thread_id) => Some(*thread_id),
            Self::Invalid(_) => None,
        }
    }

    pub(super) fn required(&self) -> Result<ThreadId, JSONRPCErrorError> {
        match self {
            Self::Valid(thread_id) => Ok(*thread_id),
            Self::Invalid(error) => Err(invalid_request(invalid_session_id(&error))),
        }
    }
}

pub(super) fn verify_prepared_thread_identity(
    expected: Option<ThreadId>,
    actual: ThreadId,
) -> Result<(), JSONRPCErrorError> {
    if expected.is_some_and(|expected| expected != actual) {
        let mut error = invalid_request("thread request source changed after admission; retry the request");
        error.data = Some(serde_json::json!({"reason": "threadChanged", "retryable": true}));
        return Err(error);
    }
    Ok(())
}
