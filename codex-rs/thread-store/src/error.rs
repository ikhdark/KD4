use codex_protocol::ThreadId;
use codex_protocol::error::git_compatibility_pending_text;
use std::path::PathBuf;

/// Result type returned by thread-store operations.
pub type ThreadStoreResult<T> = Result<T, ThreadStoreError>;

pub(crate) fn thread_store_io_error(err: std::io::Error) -> ThreadStoreError {
    ThreadStoreError::Internal {
        message: err.to_string(),
    }
}

/// What clients read when a store cannot do an operation.
pub fn unsupported_operation(operation: &str) -> String {
    format!("{operation} is not supported yet")
}

/// Why a thread-store operation failed.
#[derive(Debug, thiserror::Error)]
pub enum ThreadStoreError {
    /// The requested thread does not exist in this store.
    #[error("thread {thread_id} not found")]
    ThreadNotFound {
        /// Thread id requested by the caller.
        thread_id: ThreadId,
    },

    /// The thread is known, but its rollout file cannot currently be read.
    #[error("failed to resolve rollout path `{}`: {reason}", path.display())]
    RolloutNotMaterialized {
        /// Rollout path requested by the caller.
        path: PathBuf,
        /// Diagnostic detail retained for logs and user-facing errors.
        reason: String,
    },

    /// The thread's rollout file is there, but its bytes cannot be read as a session.
    #[error("session file `{}` cannot be read: {}", .0.path.display(), .0.cause)]
    RolloutUnreadable(codex_state::UnreadableRollout),

    /// The caller supplied invalid request data.
    #[error("invalid thread-store request: {message}")]
    InvalidRequest {
        /// User-facing explanation of the invalid request.
        message: String,
    },

    /// The operation conflicted with current store state.
    #[error("thread-store conflict: {message}")]
    Conflict {
        /// User-facing explanation of the conflict.
        message: String,
    },

    /// The operation needs the state database, and this store has none.
    #[error("thread-store unsupported operation: {operation}")]
    Unsupported {
        /// Stable operation name for callers that need to map unsupported operations.
        operation: &'static str,
    },

    /// This update's SQLite metadata patch committed, but its Git compatibility
    /// projection is still pending. Do not retry the metadata mutation.
    #[error("{}", git_compatibility_pending_text(.thread_id, *.intent_id, *.outcome_unknown))]
    GitCompatibilityPending {
        /// Thread whose metadata was committed.
        thread_id: ThreadId,
        /// Durable compatibility intent for the committed patch.
        intent_id: i64,
        /// Whether the compatibility write may already have taken effect.
        outcome_unknown: bool,
    },

    /// Catch-all for implementation failures that do not fit a more specific category.
    #[error("thread-store internal error: {message}")]
    Internal {
        /// User-facing explanation of the implementation failure.
        message: String,
    },
}
