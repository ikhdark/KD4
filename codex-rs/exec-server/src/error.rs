/// Failures reported by the process-local owners.
#[derive(Debug, thiserror::Error)]
pub enum ExecServerError {
    #[error("exec-server process start timed out")]
    ProcessStartTimedOut,
    #[error("failed to serialize or deserialize exec-server JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("exec-server protocol error: {0}")]
    Protocol(String),
    #[error("exec-server rejected request ({code}): {message}")]
    Server {
        code: i64,
        message: String,
        data: Option<serde_json::Value>,
    },
}

const PROCESS_START_REFUSED_ERROR_CODE: i64 = -32011;

fn rejected(code: i64, message: String, data: Option<serde_json::Value>) -> ExecServerError {
    ExecServerError::Server { code, message, data }
}

pub(crate) fn process_start_refused(message: String) -> ExecServerError {
    rejected(PROCESS_START_REFUSED_ERROR_CODE, message, None)
}

pub(crate) fn process_start_cancelled_before_launch(message: String) -> ExecServerError {
    rejected(
        PROCESS_START_REFUSED_ERROR_CODE,
        message,
        Some(serde_json::json!({"reason": "process_start_cancelled"})),
    )
}

pub(crate) fn process_start_permission_denied(scope: &'static str, message: String) -> ExecServerError {
    rejected(
        PROCESS_START_REFUSED_ERROR_CODE,
        message,
        Some(serde_json::json!({"reason": "process_start_permission_denied", "scope": scope})),
    )
}

pub(crate) fn invalid_request(message: String) -> ExecServerError {
    rejected(-32600, message, None)
}

pub(crate) fn invalid_params(message: String) -> ExecServerError {
    rejected(-32602, message, None)
}

pub(crate) fn internal_error(message: String) -> ExecServerError {
    rejected(-32603, message, None)
}
