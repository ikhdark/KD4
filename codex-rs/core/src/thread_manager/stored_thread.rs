//! Owns loading a persisted thread for the runtime.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::InitialHistory;
use codex_protocol::protocol::ResumedHistory;
use codex_thread_store::ReadThreadParams;
use codex_thread_store::StoredThread;
use codex_thread_store::StoredThreadHistory;
use codex_thread_store::ThreadStoreError;

use super::ThreadManager;
use super::ThreadManagerState;

impl ThreadManager {
    /// Resolve a materialized rollout path through the configured thread store.
    pub async fn resolve_existing_rollout_path(
        &self,
        thread_id: ThreadId,
        include_archived: bool,
    ) -> CodexResult<Option<PathBuf>> {
        self.state
            .thread_store
            .resolve_existing_rollout_path(thread_id, include_archived)
            .await
            .map_err(|err| stored_thread_read_error(thread_id, err))
    }
}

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

    /// Recover an existing routing identity from stored ancestry, not the
    /// immediate parent's thread ID (which can itself be a legacy child).
    pub(super) async fn legacy_worker_session_id(&self, mut thread: StoredThread) -> Option<SessionId> {
        let mut visited = HashSet::new();
        // This is a compatibility read, not a reason for unbounded startup
        // traversals or for joining an unproven session when metadata is missing.
        for _ in 0..32 {
            if !visited.insert(thread.thread_id) {
                return None;
            }
            let own_id = SessionId::from(thread.thread_id);
            let parent = thread
                .parent_thread_id
                .or_else(|| thread.source.parent_thread_id());
            if let Some(id) = thread.session_id
                && id != own_id
            {
                return Some(id);
            }
            let Some(parent) = parent else {
                return (!thread.source.is_non_root_agent()).then_some(own_id);
            };
            thread = self
                .read_stored_thread(ReadThreadParams {
                    thread_id: parent,
                    include_archived: true,
                    include_history: false,
                })
                .await
                .ok()?;
            if thread.thread_id != parent {
                return None;
            }
        }
        None
    }
}

pub fn missing_persisted_history(thread_id: &impl std::fmt::Display) -> String {
    format!("thread {thread_id} did not include persisted history")
}

pub(super) fn stored_thread_to_initial_history(
    stored_thread: StoredThread,
    rollout_path: Option<PathBuf>,
) -> CodexResult<InitialHistory> {
    let thread_id = stored_thread.thread_id;
    let history = stored_thread.history.ok_or_else(|| {
        CodexErr::Fatal(missing_persisted_history(&thread_id))
    })?;
    Ok(resumable_history(thread_id, history, rollout_path.or(stored_thread.rollout_path)))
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

pub(super) fn thread_store_rollout_read_error(err: ThreadStoreError) -> CodexErr {
    match err {
        ThreadStoreError::ThreadNotFound { thread_id } => CodexErr::ThreadNotFound(thread_id),
        err @ ThreadStoreError::RolloutNotMaterialized { .. } => {
            CodexErr::InvalidRequest(err.to_string())
        }
        ThreadStoreError::InvalidRequest { message } => CodexErr::InvalidRequest(message),
        err => CodexErr::Fatal(format!("failed to read thread by rollout path: {err}")),
    }
}

fn stored_thread_read_error(thread_id: ThreadId, err: ThreadStoreError) -> CodexErr {
    match err {
        ThreadStoreError::ThreadNotFound { thread_id } => CodexErr::ThreadNotFound(thread_id),
        ThreadStoreError::InvalidRequest { message } => CodexErr::Fatal(format!(
            "failed to read stored thread {thread_id}: invalid thread-store request: {message}"
        )),
        err => CodexErr::Fatal(format!("failed to read stored thread {thread_id}: {err}")),
    }
}
