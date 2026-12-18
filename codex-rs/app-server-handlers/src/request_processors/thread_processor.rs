mod archive;
mod delete;
mod fork;
mod history;
mod history_store;
mod listeners;
mod listing;
mod metadata;
mod pages;
mod persisted_settings;
mod projection;
mod read;
mod resume;
mod resume_live;
mod resume_source;
mod start;
mod terminals;

pub(crate) use self::pages::normalize_thread_turns_status;
pub(crate) use self::projection::thread_from_stored_thread;
pub(super) use self::pages::build_thread_resume_initial_turns_page;
pub(super) use self::pages::build_thread_resume_initial_turns_page_from_history;
pub(super) use self::pages::omit_initial_turn_timing;
pub(super) use self::pages::serialize_thread_turns_cursor;
pub(super) use self::projection::apply_live_subagent_model;
pub(super) use self::projection::preview_from_rollout_items;

use self::history_store::FallbackHistoryProjection;
use self::projection::set_thread_name_from_title;

use super::AbsolutePathBuf;
use super::Arc;
use super::AuthManager;
use super::ClientResponsePayload;
use super::CodexErr;
use super::CodexResult;
use super::CodexThread;
use super::Config;
use super::ConfigManager;
use super::ConfigOverrides;
use super::ConfigWarningNotification;
use super::ConnectionId;
use super::ConnectionRequestId;
use super::DeprecationNoticeNotification;
use super::Duration;
use super::JSONRPCErrorError;
use super::LogDbLayer;
use super::Mutex;
use super::Op;
use super::OutgoingMessageSender;
use super::PathBuf;
use super::PendingThreadUnloads;
use super::Personality;
use super::Result;
use super::ServerNotification;
use super::SkillsWatcher;
use super::StateDbHandle;
use super::StoreReadThreadParams;
use super::TaskTracker;
use super::Thread;
use super::ThreadCompactStartParams;
use super::ThreadCompactStartResponse;
use super::ThreadDecrementElicitationParams;
use super::ThreadDecrementElicitationResponse;
use super::ThreadId;
use super::ThreadIncrementElicitationParams;
use super::ThreadIncrementElicitationResponse;
use super::ThreadListState;
use super::ThreadManager;
use super::ThreadQueueRequestProcessor;
use super::THREAD_SHUTDOWN_TIMEOUT;
use super::ThreadRollbackParams;
use super::ThreadStateManager;
use super::ThreadStore;
use codex_thread_store::LocalThreadStore;
use super::ThreadWatchManager;
use super::Uuid;
use super::internal_error;
use super::invalid_request;
use super::retry_owned_thread_retirement;
use super::wait_for_thread_shutdown;
use super::warn;
use crate::error_code::method_not_found;
use crate::thread_state::OutOfBandElicitationLeaseKey;
use codex_app_server_protocol_types::ThreadErrorData;
use codex_app_server_protocol_types::ThreadErrorReason;
use std::collections::VecDeque;

pub(super) const THREAD_PAGE_DEFAULT_LIMIT: usize = 25;
pub(super) const THREAD_PAGE_MAX_LIMIT: usize = 100;
const SUBTREE_PREFLIGHT_CONCURRENCY: usize = 8;
const CODEX_TUI_CLIENT_NAME: &str = "codex-tui";
const THREAD_ROLLBACK_DEPRECATION_SUMMARY: &str =
    "thread/rollback is deprecated and will be removed soon";

pub(super) fn thread_page_size(limit: Option<u32>) -> usize {
    limit
        .map(|value| value as usize)
        .unwrap_or(THREAD_PAGE_DEFAULT_LIMIT)
        .clamp(1, THREAD_PAGE_MAX_LIMIT)
}

fn should_finalize_failed_thread_setup(
    rollback_succeeded: bool,
    thread_id_still_loaded: bool,
) -> bool {
    rollback_succeeded || !thread_id_still_loaded
}

#[derive(Clone)]
pub(crate) struct ThreadRequestProcessor {
    pub(super) auth_manager: Arc<AuthManager>,
    pub(super) thread_manager: Arc<ThreadManager>,
    pub(super) outgoing: Arc<OutgoingMessageSender>,
    pub(super) config: Arc<Config>,
    pub(super) config_manager: ConfigManager,
    pub(super) thread_store: Arc<LocalThreadStore>,
    pub(super) pending_thread_unloads: Arc<PendingThreadUnloads>,
    pub(crate) thread_state_manager: ThreadStateManager,
    pub(crate) thread_watch_manager: ThreadWatchManager,
    pub(super) thread_list_state_permit: Arc<ThreadListState>,
    pub(super) state_db: Option<StateDbHandle>,
    pub(super) log_db: Option<LogDbLayer>,
    pub(crate) background_tasks: TaskTracker,
    pub(super) skills_watcher: Arc<SkillsWatcher>,
    pub(super) initial_config_warnings: Arc<Vec<ConfigWarningNotification>>,
    pub(crate) thread_queue_processor: Option<ThreadQueueRequestProcessor>,
    fallback_history_projections: Arc<Mutex<VecDeque<FallbackHistoryProjection>>>,
}

/// Result of validating a thread ID at the request boundary.
///
/// Resume and fork may address a rollout by path, so an invalid ID is not
/// always an error. Keeping the validation result lets those flows defer the
/// error until the ID is required without parsing the same input again.
enum ParsedThreadId {
    Valid(ThreadId),
    Invalid(String),
}

impl ParsedThreadId {
    fn parse(thread_id: &str) -> Self {
        match ThreadId::from_string(thread_id) {
            Ok(thread_id) => Self::Valid(thread_id),
            Err(error) => Self::Invalid(error.to_string()),
        }
    }

    fn valid(&self) -> Option<ThreadId> {
        match self {
            Self::Valid(thread_id) => Some(*thread_id),
            Self::Invalid(_) => None,
        }
    }

    fn required(&self) -> Result<ThreadId, JSONRPCErrorError> {
        match self {
            Self::Valid(thread_id) => Ok(*thread_id),
            Self::Invalid(error) => Err(invalid_request(format!("invalid session id: {error}"))),
        }
    }
}

fn verify_prepared_thread_identity(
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

impl ThreadRequestProcessor {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        auth_manager: Arc<AuthManager>,
        thread_manager: Arc<ThreadManager>,
        outgoing: Arc<OutgoingMessageSender>,
        config: Arc<Config>,
        config_manager: ConfigManager,
        thread_store: Arc<LocalThreadStore>,
        pending_thread_unloads: Arc<PendingThreadUnloads>,
        thread_state_manager: ThreadStateManager,
        thread_watch_manager: ThreadWatchManager,
        thread_list_state_permit: Arc<ThreadListState>,
        state_db: Option<StateDbHandle>,
        log_db: Option<LogDbLayer>,
        skills_watcher: Arc<SkillsWatcher>,
        initial_config_warnings: Vec<ConfigWarningNotification>,
    ) -> Self {
        let background_tasks = TaskTracker::new();
        Self {
            auth_manager,
            thread_manager,
            outgoing,
            config,
            config_manager,
            thread_store,
            pending_thread_unloads,
            thread_state_manager,
            thread_watch_manager,
            thread_list_state_permit,
            state_db,
            log_db,
            background_tasks,
            skills_watcher,
            initial_config_warnings: Arc::new(initial_config_warnings),
            thread_queue_processor: None,
            fallback_history_projections: Arc::default(),
        }
    }

    pub(crate) async fn thread_rollback(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadRollbackParams,
        app_server_client_name: Option<&str>,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        if app_server_client_name != Some(CODEX_TUI_CLIENT_NAME) {
            self.send_thread_rollback_deprecation_notice(request_id.connection_id)
                .await;
        }
        self.thread_rollback_start(request_id, params)
            .await
            .map(|()| None)
    }

    async fn send_thread_rollback_deprecation_notice(&self, connection_id: ConnectionId) {
        self.outgoing
            .send_server_notification_to_connections(
                &[connection_id],
                ServerNotification::DeprecationNotice(DeprecationNoticeNotification {
                    summary: THREAD_ROLLBACK_DEPRECATION_SUMMARY.to_string(),
                    details: None,
                }),
            )
            .await;
    }

    async fn load_thread(
        &self,
        thread_id: &str,
    ) -> Result<(ThreadId, Arc<CodexThread>), JSONRPCErrorError> {
        // Resolve the core conversation handle from a v2 thread id string.
        let thread_id = ThreadId::from_string(thread_id)
            .map_err(|err| invalid_request(format!("invalid thread id: {err}")))?;

        let thread = self
            .thread_manager
            .get_thread(thread_id)
            .await
            .map_err(|_| invalid_request(format!("thread not found: {thread_id}")))?;

        Ok((thread_id, thread))
    }

    async fn acquire_thread_list_state_permit(
        &self,
    ) -> tokio::sync::RwLockWriteGuard<'_, ()> {
        self.thread_list_state_permit.acquire().await
    }

    async fn acquire_owned_thread_list_state_permit(
        &self,
    ) -> tokio::sync::OwnedRwLockWriteGuard<()> {
        Arc::clone(&self.thread_list_state_permit)
            .acquire_owned()
            .await
    }

    async fn set_app_server_client_info(
        thread: &CodexThread,
        app_server_client_name: Option<String>,
        app_server_client_version: Option<String>,
    ) -> Result<(), JSONRPCErrorError> {
        thread
            .set_app_server_client_info(
                app_server_client_name,
                app_server_client_version,
                MCP_ELICITATIONS_AUTO_DENY,
            )
            .await
            .map_err(|err| internal_error(format!("failed to set app server client info: {err}")))
    }

    async fn finalize_thread_teardown(&self, thread_id: ThreadId) {
        self.finalize_thread_teardown_with_disposition(thread_id, /*deleted*/ false)
            .await;
    }

    async fn finalize_thread_teardown_with_disposition(&self, thread_id: ThreadId, deleted: bool) {
        self.thread_manager
            .cleanup_absent_thread_with(thread_id, || {
                self.cleanup_retired_thread_state(thread_id, deleted)
            })
            .await;
    }

    async fn cleanup_retired_thread_state(&self, thread_id: ThreadId, deleted: bool) {
        if let Some(queue) = &self.thread_queue_processor {
            if deleted {
                queue.retire_deleted_thread(thread_id).await;
            } else {
                queue.retire_thread(thread_id).await;
            }
        }
        // Only the task owning an unload may release its closing marker.
        self.outgoing
            .cancel_requests_for_thread(thread_id, /*error*/ None)
            .await;
        self.thread_state_manager
            .remove_thread_state(thread_id)
            .await;
        self.thread_watch_manager
            .remove_thread(&thread_id.to_string())
            .await;
    }

    async fn retire_subtree_thread_runtime(
        &self,
        thread_id: ThreadId,
        expected_thread: &Arc<CodexThread>,
        deleted: bool,
    ) -> Result<bool, CodexErr> {
        self.thread_manager
            .retire_thread_with_cleanup(
                thread_id,
                expected_thread,
                THREAD_SHUTDOWN_TIMEOUT,
                /*allow_confirmed_loop_failure*/ false,
                |_, replacement_present| async move {
                    if !replacement_present {
                        self.cleanup_retired_thread_state(thread_id, deleted).await;
                    }
                },
            )
            .await
    }

    async fn quiesce_thread_for_removal(
        &self,
        thread_id: ThreadId,
    ) -> Result<(), JSONRPCErrorError> {
        if let Ok(conversation) = self.thread_manager.get_thread(thread_id).await
            && wait_for_thread_shutdown(&conversation).await.is_err()
        {
            return Err(internal_error(format!(
                "thread {thread_id} shutdown or persistence retirement is unconfirmed; deletion was not performed"
            )));
        }
        Ok(())
    }

    async fn prepare_thread_for_removal(&self, thread_id: ThreadId) {
        // The durable commit permanently fences this ID before handing its
        // physical owner to the post-commit retirement task. It can disappear,
        // but no replacement can be installed.
        let mut evicted = Vec::new();
        self.fallback_history_projections.lock().await.retain(|entry| {
            if entry.thread_id == thread_id {
                evicted.push(Arc::clone(&entry.projection));
                false
            } else {
                true
            }
        });
        drop(evicted);
        if let Some(thread) = self.thread_manager.committed_thread_cleanup_owner(thread_id).await {
            if !retry_owned_thread_retirement(thread_id, || {
                self.retire_subtree_thread_runtime(thread_id, &thread, /*deleted*/ true)
            })
            .await
            {
                warn!(%thread_id, "preserving unexpected replacement during committed thread teardown");
            }
        } else {
            self.finalize_thread_teardown_with_disposition(thread_id, /*deleted*/ true)
                .await;
        }
    }

    pub(crate) async fn drain_background_tasks(&self) {
        self.close_background_tasks();
        if tokio::time::timeout(Duration::from_secs(10), self.background_tasks.wait())
            .await
            .is_err()
        {
            warn!("timed out waiting for background tasks to shut down; proceeding");
        }
    }

    pub(crate) async fn wait_for_background_tasks(&self) {
        self.close_background_tasks();
        self.background_tasks.wait().await;
    }

    fn close_background_tasks(&self) {
        if let Some(queue) = &self.thread_queue_processor {
            queue.shutdown_automatic_starts();
        }
        self.background_tasks.close();
    }

    pub(crate) async fn shutdown_threads(&self) {
        // Other transports already receive the per-thread diagnostics below.
        let _ = self.shutdown_threads_with_result().await;
    }

    pub(crate) async fn shutdown_threads_with_result(&self) -> std::io::Result<()> {
        // The manager's retained per-instance owners include accepted terminal
        // and persistence drains. Its timeout observes those owners without
        // cancelling them; do not add another unbounded observer here.
        let report = self
            .thread_manager
            .shutdown_all_threads_bounded(Duration::from_secs(10))
            .await;
        self.thread_state_manager
            .clear_all_out_of_band_elicitation_leases()
            .await;
        for thread_id in &report.submit_failed {
            warn!("failed to submit Shutdown to thread {thread_id}");
        }
        for thread_id in &report.timed_out {
            warn!("timed out waiting for thread {thread_id} to shut down");
        }
        if !report.submit_failed.is_empty() || !report.timed_out.is_empty() {
            return Err(std::io::Error::other(format!(
                "session persistence unconfirmed: failures={:?}, timed_out={:?}",
                report.failures, report.timed_out
            )));
        }
        Ok(())
    }

    async fn request_trace_context(
        &self,
        request_id: &ConnectionRequestId,
    ) -> Option<codex_protocol::protocol::W3cTraceContext> {
        self.outgoing.request_trace_context(request_id).await
    }

    async fn submit_core_op(
        &self,
        request_id: &ConnectionRequestId,
        thread: &CodexThread,
        op: Op,
    ) -> CodexResult<String> {
        thread
            .submit_with_trace(op, self.request_trace_context(request_id).await)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    fn build_thread_config_overrides(
        &self,
        model: Option<String>,
        service_tier: Option<Option<String>>,
        cwd: Option<String>,
        runtime_workspace_roots: Option<Vec<AbsolutePathBuf>>,
        approval_policy: Option<codex_app_server_protocol_types::AskForApproval>,
        permissions: Option<String>,
        base_instructions: Option<String>,
        developer_instructions: Option<String>,
        personality: Option<Personality>,
    ) -> ConfigOverrides {
        ConfigOverrides {
            model,
            service_tier,
            cwd: cwd.map(PathBuf::from),
            workspace_roots: runtime_workspace_roots,
            default_permissions: permissions,
            approval_policy: approval_policy
                .map(codex_app_server_protocol_types::AskForApproval::to_core),
            base_instructions,
            developer_instructions,
            personality,
            ..Default::default()
        }
    }

    pub(crate) async fn thread_increment_elicitation(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadIncrementElicitationParams,
    ) -> Result<ThreadIncrementElicitationResponse, JSONRPCErrorError> {
        let (thread_id, thread) = self.load_thread(&params.thread_id).await?;
        let lease_id = Uuid::now_v7().to_string();
        let lease = OutOfBandElicitationLeaseKey::new(request_id.connection_id, lease_id.clone());
        let count = self
            .thread_state_manager
            .acquire_out_of_band_elicitation_lease(thread_id, lease, &thread, params.hold_dispatch)
            .await
            .map_err(|err| match err {
                CodexErr::InvalidRequest(message) => invalid_request(message),
                err => internal_error(format!(
                    "failed to acquire out-of-band elicitation lease: {err}"
                )),
            })?;
        Ok(ThreadIncrementElicitationResponse {
            lease_id,
            count,
            paused: count > 0,
        })
    }

    pub(crate) async fn thread_decrement_elicitation(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadDecrementElicitationParams,
    ) -> Result<ThreadDecrementElicitationResponse, JSONRPCErrorError> {
        let ThreadDecrementElicitationParams {
            thread_id,
            lease_id,
        } = params;
        let thread_id = ThreadId::from_string(&thread_id)
            .map_err(|err| invalid_request(format!("invalid thread id: {err}")))?;
        let lease = OutOfBandElicitationLeaseKey::new(request_id.connection_id, lease_id);
        let released_count = self
            .thread_state_manager
            .release_out_of_band_elicitation_lease(thread_id, &lease)
            .await;
        let count = match released_count {
            Some(count) => count,
            None => self
                .thread_manager
                .get_thread(thread_id)
                .await
                .map_or(0, |thread| {
                    thread.active_out_of_band_elicitation_lease_count()
                }),
        };
        Ok(ThreadDecrementElicitationResponse {
            count,
            paused: count > 0,
        })
    }

    async fn thread_rollback_start(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadRollbackParams,
    ) -> Result<(), JSONRPCErrorError> {
        let ThreadRollbackParams {
            thread_id,
            num_turns,
        } = params;

        if num_turns == 0 {
            return Err(invalid_request("numTurns must be >= 1"));
        }

        let (thread_id, thread) = self.load_thread(&thread_id).await?;

        let reservation = {
            let thread_state = self.thread_state_manager.thread_state(thread_id).await;
            thread_state
                .lock()
                .await
                .reserve_rollback(request_id.clone())
        };
        let Some(reservation) = reservation else {
            return Err(invalid_request(
                "rollback already in progress for this thread",
            ));
        };

        self.submit_core_op(
            request_id,
            thread.as_ref(),
            Op::ThreadRollback { num_turns },
        )
        .await
        .map_err(|err| internal_error(format!("failed to start rollback: {err}")))?;
        // Core enqueue is the last suspension in submit_core_op. Transfer the
        // reservation to the rollback event owner in the same poll; cancelling
        // earlier instead invalidates it synchronously through the drop guard.
        reservation.disarm();
        Ok(())
    }

    pub(crate) async fn thread_compact_start(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadCompactStartParams,
    ) -> Result<ThreadCompactStartResponse, JSONRPCErrorError> {
        let ThreadCompactStartParams { thread_id } = params;

        let (_, thread) = self.load_thread(&thread_id).await?;
        let turn_id = self
            .submit_core_op(request_id, thread.as_ref(), Op::Compact)
            .await
            .map_err(|err| internal_error(format!("failed to start compaction: {err}")))?;
        Ok(ThreadCompactStartResponse {
            turn_id: Some(turn_id),
        })
    }

    async fn attach_thread_name(&self, thread_id: ThreadId, thread: &mut Thread) {
        if let Ok(stored_thread) = self
            .thread_store
            .read_thread(StoreReadThreadParams {
                thread_id,
                include_archived: true,
                include_history: false,
            })
            .await
            && let Some(title) = stored_thread.name.as_deref().map(str::trim)
            && !title.is_empty()
            && stored_thread.preview.trim() != title
        {
            set_thread_name_from_title(thread, title.to_string());
        }
    }
}

fn request_phase_observation(operation: Option<&str>, phase: &str) -> Option<codex_protocol::timing::observations::Span> {
    operation.map(|operation| {
        if phase.starts_with("thread_resume_") && !operation.starts_with("local:") {
            // Use the bounded mobile lane; a busy runtime lane must not hide remote resume phases.
            codex_protocol::timing::observations::Span::start(
                &format!("mobile_{phase}"), "", "", operation, serde_json::Value::Null,
            )
        } else {
            codex_protocol::timing::observations::Span::start(phase, "", "", operation, serde_json::Value::Null)
        }
    })
}

const MCP_ELICITATIONS_AUTO_DENY: bool = false;

fn thread_invalid_request(
    message: impl Into<String>,
    reason: ThreadErrorReason,
) -> JSONRPCErrorError {
    let mut error = invalid_request(message);
    match serde_json::to_value(ThreadErrorData { reason }) {
        Ok(data) => error.data = Some(data),
        Err(err) => warn!("failed to serialize thread error data: {err}"),
    }
    error
}

fn unsupported_thread_store_operation(operation: &'static str) -> JSONRPCErrorError {
    method_not_found(format!("{operation} is not supported yet"))
}

pub(super) fn core_thread_write_error(operation: &str, err: CodexErr) -> JSONRPCErrorError {
    match err {
        CodexErr::ThreadNotFound(thread_id) => thread_invalid_request(
            format!("thread not found: {thread_id}"),
            ThreadErrorReason::NotFound,
        ),
        CodexErr::InvalidRequest(message) => invalid_request(message),
        CodexErr::UnsupportedOperation(message) => method_not_found(message),
        CodexErr::GitCompatibilityPending {
            thread_id,
            intent_id,
            outcome_unknown,
        } => {
            let message = if outcome_unknown {
                "Thread metadata committed; Git compatibility write outcome is unknown."
            } else {
                "Thread metadata committed; Git compatibility write is pending."
            };
            let mut error = internal_error(message);
            error.data = Some(serde_json::json!({
                "reason": "gitCompatibilityPending",
                "threadId": thread_id.to_string(),
                // Keep the full SQLite i64 exact even for JavaScript clients.
                "intentId": intent_id.to_string(),
                "outcomeUnknown": outcome_unknown,
                "metadataCommitted": true,
                "retryable": false,
            }));
            error
        }
        err => internal_error(format!("failed to {operation}: {err}")),
    }
}
