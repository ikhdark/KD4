//! Owns observing the termination of a cell.

use std::sync::Arc;
use std::time::Duration;

use codex_protocol::protocol::TurnAbortReason;
use tracing::warn;

use crate::tools::code_mode::ExecContext;

// The runtime may spend two seconds draining already-issued notifications.
// Give it time to commit the terminal response and retained output afterward;
// matching that inner deadline races cleanup and discards recoverable evidence.
const INTERRUPTED_CELL_TERMINATION_GRACE: Duration = Duration::from_secs(5);

// Bounds the detached termination observer for runtimes without their own
// deadline. The remote session keeps an accepted terminate in its own task
// until the host's stall-compensated deadline settles it (dropping it would
// fail the shared host connection closed for every thread), so this limit
// ends only the observation, never that request.
const DETACHED_TERMINATION_OBSERVATION_LIMIT: Duration = Duration::from_secs(60);

pub(in crate::tools::code_mode) async fn terminate_interrupted_cell(
    exec: &ExecContext,
    cell_id: &codex_code_mode::CellId,
) -> Result<codex_code_mode::WaitOutcome, String> {
    // A cancelled wait is not itself a user interrupt. The turn records its
    // abort reason before waking this handler; only that recorded origin can
    // request typed interruption of the cell.
    let interrupt_cause = exec
        .turn
        .cancellation_cause
        .get()
        .filter(|cause| {
            matches!(
                cause,
                codex_code_mode::CancellationCause::TurnAborted {
                    reason: TurnAbortReason::Interrupted,
                }
            )
        })
        .cloned();
    observe_cell_termination(exec, cell_id, interrupt_cause, None).await
}

pub(super) async fn observe_cell_termination(
    exec: &ExecContext,
    cell_id: &codex_code_mode::CellId,
    interrupt_cause: Option<codex_code_mode::CancellationCause>,
    cancellation: Option<&tokio_util::sync::CancellationToken>,
) -> Result<codex_code_mode::WaitOutcome, String> {
    if cancellation.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
        return Err("termination cancelled before request admission; cell state is unknown".into());
    }
    // Bound the foreground observation, not the already-owned request.
    let session = Arc::clone(&exec.session);
    let detached_cell_id = cell_id.clone();
    let mut termination = tokio::spawn(async move {
        tokio::time::timeout(
            DETACHED_TERMINATION_OBSERVATION_LIMIT,
            session
                .services
                .code_mode_service
                .terminate_with_interrupt_cause(detached_cell_id, interrupt_cause),
        )
        .await
        .unwrap_or_else(|_| Err("code-mode cell termination observation expired".to_string()))
    });
    let observation_failure = |status: &str| {
        format!("code-mode cell {cell_id} termination observation {status}; effects and buffered output are unknown")
    };
    let observation = tokio::select! {
        biased;
        result = tokio::time::timeout(INTERRUPTED_CELL_TERMINATION_GRACE, &mut termination) => result,
        _ = async {
            match cancellation {
                Some(cancellation) => cancellation.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        } => return Err(observation_failure("cancelled; the termination owner continues")),
    };
    match observation {
        Ok(Ok(Ok(response))) => Ok(response),
        Ok(Ok(Err(error))) => {
            warn!(
                target: crate::tools::code_mode::wait_handler::LOG_TARGET, turn_id = %exec.turn.sub_id,
                runtime_cell_id = %cell_id,
                %error,
                "failed to terminate code mode cell"
            );
            Err(error)
        }
        Ok(Err(join_error)) => {
            warn!(
                target: crate::tools::code_mode::wait_handler::LOG_TARGET, turn_id = %exec.turn.sub_id,
                runtime_cell_id = %cell_id,
                error = %join_error,
                "code mode cell termination task failed"
            );
            Err(observation_failure("failed"))
        }
        Err(_) => {
            warn!(
                target: crate::tools::code_mode::wait_handler::LOG_TARGET, turn_id = %exec.turn.sub_id,
                runtime_cell_id = %cell_id,
                grace_ms = INTERRUPTED_CELL_TERMINATION_GRACE.as_millis(),
                "timed out terminating code mode cell"
            );
            Err(observation_failure("timed out"))
        }
    }
}
