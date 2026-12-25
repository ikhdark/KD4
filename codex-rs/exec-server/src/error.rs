/// Failures reported by the process-local owners.
#[derive(Debug, thiserror::Error)]
pub enum ExecServerError {
    #[error("exec-server protocol error: {0}")]
    Protocol(String),
}
