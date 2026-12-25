/// Failures reported by the process-local owners.
#[derive(Debug, thiserror::Error)]
pub enum ExecServerError {
    #[error("failed to serialize or deserialize exec-server JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("exec-server protocol error: {0}")]
    Protocol(String),
}
