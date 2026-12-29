//! Owns loading a persisted thread for the runtime.

use std::path::PathBuf;
use std::sync::Arc;

use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::InitialHistory;
use codex_protocol::protocol::ResumedHistory;
use codex_thread_store::ReadThreadParams;
use codex_thread_store::StoredThread;
use codex_thread_store::StoredThreadHistory;
use codex_thread_store::ThreadStoreError;

use super::ThreadManagerState;

impl ThreadManagerState {
    pub(crate) async fn read_stored_thread(
        &self,
        params: ReadThreadParams,
    ) -> CodexResult<StoredThread> {
        let thread_id = params.thread_id;
        self.thread_store
            .read_thread(params)
            .await
            .map_err(|err| stored_thread_read_error(thread_id, err))
    }
}

pub fn missing_persisted_history(thread_id: &impl std::fmt::Display) -> String {
    format!("thread {thread_id} did not include persisted history")
}

/// A thread without a stored history cannot be resumed; what that means is up to the caller.
pub(crate) fn resumable_history(
    thread_id: ThreadId,
    history: StoredThreadHistory,
    rollout_path: Option<PathBuf>,
) -> InitialHistory {
    InitialHistory::Resumed(ResumedHistory {
        conversation_id: thread_id,
        history: Arc::new(history.items),
        rollout_path,
        diagnostic_origins: history.diagnostic_origins,
    })
}

fn stored_thread_read_error(thread_id: ThreadId, err: ThreadStoreError) -> CodexErr {
    match err {
        ThreadStoreError::ThreadNotFound { thread_id } => CodexErr::ThreadNotFound(thread_id),
        // Only this thread is affected, so the session that asked goes on.
        err @ ThreadStoreError::RolloutUnreadable(_) => CodexErr::InvalidRequest(err.to_string()),
        ThreadStoreError::InvalidRequest { message } => CodexErr::Fatal(format!(
            "failed to read stored thread {thread_id}: invalid thread-store request: {message}"
        )),
        err => CodexErr::Fatal(format!("failed to read stored thread {thread_id}: {err}")),
    }
}
