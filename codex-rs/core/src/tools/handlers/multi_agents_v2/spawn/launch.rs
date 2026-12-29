//! Bound pre-admission waits and retain launch custody until the caller commits or rolls back.
//! Read-only probes can race cancellation; a reserved attempt stays fenced during cleanup.
use crate::FunctionCallError;
use codex_protocol::error::CodexErr;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

pub(super) fn spawn_cancelled() -> FunctionCallError {
    FunctionCallError::RespondToModel("agent_control/spawn cancelled".to_string())
}

// Race only read-only pre-admission work, never reservation consumption or
// durable admission. Abort queued work on drop; an already-running blocking
// probe has no commit authority and stays tracked until it actually returns.
pub(super) async fn await_spawn_read_only<T: Send + 'static>(
    session: &crate::session::session::Session,
    cancellation_token: &CancellationToken,
    probe: impl FnOnce() -> T + Send + 'static,
) -> Result<Result<T, tokio::task::JoinError>, FunctionCallError> {
    tokio::select! {
        biased;
        _ = cancellation_token.cancelled() => Err(spawn_cancelled()),
        result = async {
            AbortOnDropHandle::new(session.terminal_tasks.spawn_blocking(probe)).await
        } => Ok(result),
    }
}

pub(super) async fn await_spawn_or_cancel<T, E: From<CodexErr>>(
    cancellation_token: &CancellationToken,
    spawn: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, E> {
    tokio::select! {
        biased;
        _ = cancellation_token.cancelled() => Err(CodexErr::TurnAborted.into()),
        result = spawn => result,
    }
}
