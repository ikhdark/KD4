//! Owns whether a failed queue attempt may be retried.

use super::super::JSONRPCErrorError;
use super::super::internal_error;
use super::super::invalid_request;

pub(super) struct QueueAttemptError {
    pub(super) error: JSONRPCErrorError,
    pub(super) retryable: bool,
}

impl From<JSONRPCErrorError> for QueueAttemptError {
    fn from(error: JSONRPCErrorError) -> Self {
        Self { error, retryable: false }
    }
}

impl From<QueueAttemptError> for JSONRPCErrorError {
    fn from(attempt: QueueAttemptError) -> Self {
        attempt.error
    }
}

impl QueueAttemptError {
    pub(super) fn busy() -> Self {
        Self::retryable("another KD4 process holds the thread queue; retry the request")
    }

    /// A start that core never saw. The refusal itself says whether it passes.
    pub(super) fn refused(error: JSONRPCErrorError) -> Self {
        Self {
            retryable: error.data.as_ref().is_some_and(|data| data["retryable"] == true),
            error,
        }
    }

    /// The queue reaches the same point again by itself.
    pub(super) fn retryable(message: &str) -> Self {
        Self { error: invalid_request(message), retryable: true }
    }

    pub(super) fn io(error: std::io::Error) -> Self {
        Self {
            retryable: Self::transient_io(&error),
            error: queue_error(error),
        }
    }

    fn transient_io(error: &std::io::Error) -> bool {
        matches!(error.kind(), std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
    }

    pub(super) fn database(error: anyhow::Error) -> Self {
        Self {
            retryable: error.chain().any(|source| {
                source.downcast_ref::<std::io::Error>().is_some_and(Self::transient_io)
                    || codex_state::sqlite_error_detail_is_lock(&source.to_string())
            }),
            error: queue_error(error),
        }
    }

    pub(super) fn history(error: codex_thread_store::ThreadStoreError) -> Self {
        Self {
            retryable: matches!(&error, codex_thread_store::ThreadStoreError::RolloutNotMaterialized { .. }),
            error: queue_error(error),
        }
    }

    pub(super) fn after_core_admission(mut self, turn_id: &str) -> Self {
        self.error = super::super::turn_processor::uncertain_submission(self.error, Some(turn_id));
        self.retryable = false;
        self
    }
}

/// Refuses a request that needs the queue database. The request changed nothing.
pub(super) fn queue_unavailable(unavailable: &codex_state::QueueDbUnavailable) -> JSONRPCErrorError {
    let mut error = queue_error(format_args!("the request was refused and changed nothing; {unavailable}"));
    error.data = Some(serde_json::json!({ "reason": "queueUnavailable" }));
    error
}

pub(super) fn queue_error(error: impl std::fmt::Display) -> JSONRPCErrorError {
    internal_error(format!("thread queue: {error}"))
}
