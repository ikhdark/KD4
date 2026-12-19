mod submission;

use crate::agent::AgentStatus;
use crate::config::ConstraintResult;
use crate::elicitation::OutOfBandElicitationLeaseId;
use crate::elicitation::OutOfBandElicitationLeases;
use crate::session::Codex;
use crate::session::SessionSettingsUpdate;
use codex_features::Feature;
use codex_otel::SessionTelemetry;
use codex_protocol::ThreadId;
use codex_protocol::config_types::Personality;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::config_types::WindowsSandboxLevel;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::mcp::CallToolResult;
use codex_protocol::models::ActivePermissionProfile;
use codex_protocol::models::PermissionProfile;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::GitInfo;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::SessionConfiguredEvent;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::protocol::TokenUsageInfo;
use codex_protocol::protocol::W3cTraceContext;
use codex_thread_store::StoredThread;
use codex_thread_store::StoredThreadHistory;
use codex_thread_store::ThreadMetadataPatch;
use codex_thread_store::ThreadStoreResult;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::LegacyAppPathString;
use codex_utils_path_uri::PathUri;
use rmcp::model::ReadResourceRequestParams;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::watch;

use codex_rollout::state_integration::StateDbHandle;

#[derive(Clone, Debug)]
pub struct ThreadConfigSnapshot {
    pub model: String,
    pub service_tier: Option<String>,
    pub developer_instructions: Option<String>,
    pub approval_policy: AskForApproval,
    pub permission_profile: PermissionProfile,
    pub active_permission_profile: Option<ActivePermissionProfile>,
    pub windows_sandbox_level: WindowsSandboxLevel,
    pub cwd: AbsolutePathBuf,
    pub workspace_roots: Vec<AbsolutePathBuf>,
    pub profile_workspace_roots: Vec<AbsolutePathBuf>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub reasoning_summary: Option<ReasoningSummary>,
    pub personality: Option<Personality>,
    pub session_source: SessionSource,
    pub forked_from_thread_id: Option<ThreadId>,
    pub parent_thread_id: Option<ThreadId>,
    pub thread_source: Option<ThreadSource>,
    pub originator: String,
}

/// Explains why `CodexThread::try_start_turn_if_idle` rejected an automatic
/// idle turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TryStartTurnIfIdleRejectionReason {
    /// Recovered user input or trigger-enabled mailbox work must take
    /// priority over extension-initiated idle work.
    PendingTurnStartWork,
    /// Another turn or task is active, or the idle reservation was lost before
    /// the automatic turn could start.
    Busy,
    /// The session already holds the maximum pending input item or byte budget.
    PendingInputLimitExceeded,
    /// Verified model metadata was unavailable before dispatch.
    ModelCatalogUnavailable,
}

/// A start observer timed out without settling or cancelling the terminal owner.
#[derive(Debug)]
pub struct TurnFinalizationTimeout {
    pub turn_id: String,
}

/// Failed live admission retains the caller's items for an explicit retry.
#[derive(Debug)]
pub enum InjectResponseItemsError {
    NoActiveTurn(Vec<ResponseItem>),
    PendingInputLimitExceeded {
        input: Vec<ResponseItem>,
        max_items: usize,
        max_bytes: usize,
    },
}

impl std::fmt::Display for InjectResponseItemsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoActiveTurn(_) => f.write_str("no active turn"),
            Self::PendingInputLimitExceeded {
                max_items,
                max_bytes,
                ..
            } => write!(
                f,
                "pending input limit exceeded ({max_items} items or {max_bytes} bytes); retry after input is consumed"
            ),
        }
    }
}

impl std::error::Error for InjectResponseItemsError {}

/// Rejection returned when an extension asks to start automatic idle work but
/// the thread is not eligible to run it.
#[derive(Debug)]
pub struct TryStartTurnIfIdleError {
    reason: TryStartTurnIfIdleRejectionReason,
    input: Vec<ResponseItem>,
}

impl TryStartTurnIfIdleError {
    pub(crate) fn new(reason: TryStartTurnIfIdleRejectionReason, input: Vec<ResponseItem>) -> Self {
        Self { reason, input }
    }

    /// Returns the stable reason the automatic idle turn was rejected.
    pub fn reason(&self) -> TryStartTurnIfIdleRejectionReason {
        self.reason
    }

    /// Consumes the rejection and returns the original model-visible input
    /// unchanged, so callers can retry, drop, or log it explicitly.
    pub fn into_input(self) -> Vec<ResponseItem> {
        self.input
    }
}

impl ThreadConfigSnapshot {
    pub fn cwd(&self) -> &AbsolutePathBuf {
        &self.cwd
    }
}

/// Thread settings overrides that app-server validates before starting a turn.
#[derive(Clone, Default)]
pub struct CodexThreadSettingsOverrides {
    pub cwd: Option<AbsolutePathBuf>,
    pub workspace_roots: Option<Vec<AbsolutePathBuf>>,
    pub profile_workspace_roots: Option<Vec<AbsolutePathBuf>>,
    pub approval_policy: Option<AskForApproval>,
    pub permission_profile: Option<PermissionProfile>,
    pub active_permission_profile: Option<ActivePermissionProfile>,
    pub windows_sandbox_level: Option<WindowsSandboxLevel>,
    pub model: Option<String>,
    pub effort: Option<Option<ReasoningEffort>>,
    pub summary: Option<ReasoningSummary>,
    pub service_tier: Option<Option<String>>,
    pub personality: Option<Personality>,
}

/// A generation can be safe to replace even though its loop did not exit cleanly.
pub(crate) enum StoppedThreadRetirement {
    Orderly,
    ConfirmedAfterDeadline,
    ConfirmedAfterLoopFailure(&'static str),
}

pub struct CodexThread {
    pub(crate) codex: Codex,
    listed_status: std::sync::Mutex<ListedStatusObservation>,
    pub(crate) session_source: SessionSource,
    session_configured: SessionConfiguredEvent,
    rollout_path: Option<PathBuf>,
    fallback_created_at: i64,
    out_of_band_elicitations: OutOfBandElicitationLeases,
    residency_gate: Arc<tokio::sync::RwLock<()>>,
}

struct ListedStatusObservation {
    receiver: watch::Receiver<AgentStatus>,
    current: Option<Arc<AgentStatus>>,
}

#[derive(Debug, Eq, PartialEq)]
pub struct BackgroundTerminalInfo {
    pub item_id: String,
    pub process_id: String,
    pub command: String,
    pub cwd: PathUri,
}

/// Conduit for the bidirectional stream of messages that compose a thread
/// (formerly called a conversation) in Codex.
impl CodexThread {
    pub(crate) fn new(
        codex: Codex,
        session_configured: SessionConfiguredEvent,
        rollout_path: Option<PathBuf>,
        session_source: SessionSource,
    ) -> Self {
        let out_of_band_elicitations =
            OutOfBandElicitationLeases::new(codex.session.services.elicitations.clone());
        let created_at = chrono::Utc::now().timestamp();
        let listed_status = std::sync::Mutex::new(ListedStatusObservation {
            receiver: codex.agent_status.clone(),
            current: None,
        });
        Self {
            codex,
            listed_status,
            session_source,
            session_configured,
            rollout_path,
            fallback_created_at: created_at,
            out_of_band_elicitations,
            residency_gate: Arc::new(tokio::sync::RwLock::new(())),
        }
    }

    pub(crate) fn try_pin_for_eviction(&self) -> Option<tokio::sync::OwnedRwLockWriteGuard<()>> {
        Arc::clone(&self.residency_gate).try_write_owned().ok()
    }

    /// Returns the session telemetry handle for thread-scoped production instrumentation.
    pub fn session_telemetry(&self) -> SessionTelemetry {
        self.codex.session.services.session_telemetry.clone()
    }

    pub async fn shutdown_and_wait(&self) -> CodexResult<()> {
        self.out_of_band_elicitations.close();
        self.codex.shutdown_and_wait().await
    }

    /// Submit an irreversible shutdown request without waiting for session termination.
    pub async fn request_shutdown(&self) -> CodexResult<()> {
        self.out_of_band_elicitations.close();
        self.codex.request_shutdown().await
    }

    /// Signal this exact agent without acquiring the ordinary submission/residency gate.
    /// Preserve lazy rollouts in the shutdown persistence owner, not before signaling.
    pub(crate) async fn request_agent_shutdown(&self) -> CodexResult<String> {
        self.codex.session.materialize_rollout_on_shutdown
            .store(true, std::sync::atomic::Ordering::Release);
        self.out_of_band_elicitations.close();
        self.codex.submit(Op::Shutdown).await
    }

    /// Wait until the underlying session loop has terminated.
    pub async fn wait_until_terminated(&self) {
        let _ = self.codex.session_loop_termination.clone().await;
    }

    /// The settled failure of the session loop, if it ended abnormally. The
    /// completion is immutable: `wait_until_drained` reports this same failure
    /// on every later call, so retrying a drain that failed on it can never
    /// confirm retirement.
    pub fn session_loop_failure(&self) -> Option<&'static str> {
        self.codex
            .submission_loop_termination()
            .peek()
            .and_then(|termination| termination.as_ref().err().copied())
    }

    /// Confirm orderly shutdown including the exact generation's accepted
    /// owners and, for V2 residency, the durable writer retirement barrier.
    #[doc(hidden)]
    pub async fn wait_for_orderly_retirement(&self) -> CodexResult<()> {
        self.confirm_orderly_retirement().await.map(|_| ())
    }

    pub(crate) async fn confirm_orderly_retirement(&self) -> CodexResult<StoppedThreadRetirement> {
        self.request_shutdown().await?;
        let receipt = self.confirm_orderly_drain().await?;
        crate::agent::control::AgentControl::confirm_stopped_v2_residency(self)?;
        Ok(receipt)
    }

    /// Wait for actual accepted owners, not just the bounded loop observer.
    /// Callers retiring a runtime must retain its identity/capacity until this
    /// completes. Cancelling this observer does not cancel any of the owners.
    pub async fn wait_until_drained(&self) -> CodexResult<()> {
        self.confirm_orderly_drain().await.map(|_| ())
    }

    async fn confirm_orderly_drain(&self) -> CodexResult<StoppedThreadRetirement> {
        self.codex.submission_loop_termination().await
            .map_err(|failure| CodexErr::Fatal(failure.to_string()))?;
        self.confirm_retirement().await.map_err(CodexErr::Fatal)
    }

    /// Replacement needs a positive retirement receipt, not a successful loop
    /// join by itself. Keep the abnormal outcome distinct from an orderly drain.
    pub(crate) async fn retire_stopped_generation(&self) -> CodexResult<StoppedThreadRetirement> {
        self.request_shutdown().await?;
        self.wait_for_stopped_generation().await
    }

    pub(crate) async fn wait_for_stopped_generation(&self) -> CodexResult<StoppedThreadRetirement> {
        let termination = self.codex.submission_loop_termination().await;
        let confirmation = self.confirm_retirement().await;
        match termination {
            Ok(()) => confirmation.map_err(CodexErr::Fatal),
            Err(failure) => confirmation
                .map(|_| StoppedThreadRetirement::ConfirmedAfterLoopFailure(failure))
                .map_err(|reason| CodexErr::Fatal(format!(
                    "{failure}; stopped thread retirement is unconfirmed: {reason}"
                ))),
        }
    }

    async fn confirm_retirement(&self) -> Result<StoppedThreadRetirement, String> {
        use crate::session::ShutdownObservation;

        let session = &self.codex.session;
        // A failed loop can exit before it hands off shutdown at all.
        // Closed/empty trackers and an absent writer are not receipts.
        let observed = session.shutdown_observation()
            .ok_or_else(|| "no confirmed runtime teardown".to_string())?;
        let receipt = match observed {
            ShutdownObservation::Complete => StoppedThreadRetirement::Orderly,
            ShutdownObservation::Pending(_) => StoppedThreadRetirement::ConfirmedAfterDeadline,
            ShutdownObservation::Failed(error) => return Err(error),
        };
        if !session.terminal_tasks.is_closed() || !session.persistence_tasks.is_closed() {
            return Err("no confirmed runtime teardown".to_string());
        }
        session.terminal_tasks.wait().await;
        session.wait_for_ordered_history_commits().await;
        session.persistence_tasks.wait().await;
        session.retirement_result()
            .ok_or_else(|| "thread persistence retirement was not confirmed".to_string())??;
        session.check_retirement_durability()?;
        Ok(receipt)
    }

    pub(crate) async fn emit_thread_resume_lifecycle(&self) {
        for contributor in self
            .codex
            .session
            .services
            .extensions
            .thread_lifecycle_contributors()
        {
            contributor
                .on_thread_resume(codex_extension_api::ThreadResumeInput {
                    session_store: &self.codex.session.services.session_extension_data,
                    thread_store: &self.codex.session.services.thread_extension_data,
                })
                .await;
        }
    }

    pub async fn emit_thread_idle_lifecycle_if_idle(&self) {
        self.codex
            .session
            .emit_thread_idle_lifecycle_if_idle()
            .await;
    }

    #[doc(hidden)]
    pub async fn ensure_rollout_materialized(&self) {
        self.codex.session.ensure_rollout_materialized().await;
    }

    pub(crate) async fn try_ensure_rollout_materialized(&self) -> std::io::Result<()> {
        self.codex.session.try_ensure_rollout_materialized().await
    }

    #[doc(hidden)]
    pub async fn flush_rollout(&self) -> std::io::Result<()> {
        self.codex.session.flush_rollout().await
    }

    /// A live writer can prove queued input custody after its persistence
    /// barrier. Unknown/ambiguous history requires the caller's replay fallback.
    pub async fn durable_input_recorded(&self, turn_id: &str) -> ThreadStoreResult<Option<bool>> {
        let live_thread = self.codex.session.live_thread();
        live_thread.durable_input_recorded(turn_id).await
    }

    /// Terminate the background terminals owned at dispatch, in submission order.
    /// Success confirms the process manager's cleanup result, not just enqueueing.
    pub async fn clean_background_terminals(
        &self,
        trace: Option<W3cTraceContext>,
    ) -> Result<(), String> {
        self.codex.clean_background_terminals(trace).await
    }

    pub async fn set_app_server_client_info(
        &self,
        app_server_client_name: Option<String>,
        app_server_client_version: Option<String>,
        mcp_elicitations_auto_deny: bool,
    ) -> ConstraintResult<()> {
        self.codex
            .set_app_server_client_info(
                app_server_client_name,
                app_server_client_version,
                mcp_elicitations_auto_deny,
            )
            .await
    }

    /// Declares that this thread has a consumer for `RawResponseItem` events.
    ///
    /// Producing raw events clones every recorded history item, so the runtime suppresses
    /// them until a consumer opts in. Callers invoke this when a subscriber attaches with
    /// raw events enabled.
    pub fn request_raw_response_items(&self) {
        self.codex.session.request_raw_response_items();
    }

    /// Internal history indexes need raw input boundaries without opting into
    /// cloning all tool outputs or exposing raw events to ordinary clients.
    pub fn request_raw_user_turn_boundaries(&self) {
        self.codex.session.request_raw_user_turn_boundaries();
    }

    pub async fn set_openai_form_elicitation_support(&self, supported: bool) -> anyhow::Result<()> {
        self.codex
            .session
            .set_openai_form_elicitation_support(supported)
            .await
    }

    /// Preview persistent thread settings overrides without committing them.
    pub async fn preview_thread_settings_overrides(
        &self,
        overrides: CodexThreadSettingsOverrides,
    ) -> ConstraintResult<ThreadConfigSnapshot> {
        let updates = Self::thread_settings_update(overrides);
        self.codex.session.preview_settings(&updates).await
    }

    fn thread_settings_update(
        overrides: CodexThreadSettingsOverrides,
    ) -> SessionSettingsUpdate {
        let CodexThreadSettingsOverrides {
            cwd,
            workspace_roots,
            profile_workspace_roots,
            approval_policy,
            permission_profile,
            active_permission_profile,
            windows_sandbox_level,
            model,
            effort,
            summary,
            service_tier,
            personality,
        } = overrides;
        SessionSettingsUpdate {
            cwd,
            workspace_roots,
            profile_workspace_roots,
            approval_policy,
            permission_profile,
            active_permission_profile,
            windows_sandbox_level,
            model,
            reasoning_effort: effort,
            reasoning_summary: summary,
            service_tier,
            personality,
            ..Default::default()
        }
    }

    pub async fn next_event(&self) -> CodexResult<Event> {
        self.codex.next_event().await
    }

    /// Why required live delivery ended this thread's event stream early, if
    /// it did. That is not agent death: work persisted before live publication
    /// stays in the durable history, and recovery resumes from that record.
    pub fn delivery_incomplete_reason(&self) -> Option<&'static str> {
        self.codex.delivery_incomplete_reason()
    }

    pub fn creation_git_info(&self) -> Option<&GitInfo> {
        self.codex.session.live_thread().creation_git_info()
    }

    /// Stable runtime metadata when no persistent record exists. Reads are not activity.
    pub fn fallback_metadata_timestamps(&self) -> (i64, i64) {
        (
            self.fallback_created_at,
            self.codex.session.fallback_activity_at
                .load(std::sync::atomic::Ordering::Relaxed)
                .max(self.fallback_created_at),
        )
    }

    pub async fn agent_status(&self) -> AgentStatus {
        self.codex.agent_status().await
    }

    /// Give report polling a stable immutable status identity without
    /// changing the public status watcher or copying a repeated report.
    pub(crate) fn listed_agent_status(&self) -> Arc<AgentStatus> {
        let mut cache = self.listed_status.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(status) = &cache.current
            && matches!(cache.receiver.has_changed(), Ok(false))
        {
            return Arc::clone(status);
        }
        let ListedStatusObservation { receiver, current } = &mut *cache;
        let observed = receiver.borrow_and_update();
        if let Some(status) = current.as_ref().filter(|status| status.as_ref() == &*observed) {
            return Arc::clone(status);
        }
        let status = Arc::new(observed.clone());
        *current = Some(Arc::clone(&status));
        status
    }

    pub async fn list_background_terminals(&self) -> Vec<BackgroundTerminalInfo> {
        self.codex.session.list_background_terminals().await
    }

    pub async fn terminate_background_terminal(&self, process_id: u32) -> bool {
        self.codex
            .session
            .terminate_background_terminal(process_id)
            .await
    }

    pub fn subscribe_status(&self) -> watch::Receiver<AgentStatus> {
        self.codex.agent_status.clone()
    }

    /// Returns the complete token usage snapshot currently cached for this thread.
    ///
    /// This accessor is intentionally narrower than direct session access: it lets
    /// app-server lifecycle paths replay restored usage after resume or fork without
    /// exposing broader session mutation authority. A caller that only reads
    /// `total_token_usage` would drop last-turn usage and make the v2
    /// `thread/tokenUsage/updated` payload incomplete.
    pub async fn token_usage_info(&self) -> Option<TokenUsageInfo> {
        self.codex.session.token_usage_info().await
    }

    pub fn rollout_path(&self) -> Option<PathBuf> {
        self.rollout_path.clone()
    }

    pub fn session_configured(&self) -> SessionConfiguredEvent {
        self.session_configured.clone()
    }

    pub fn is_running(&self) -> bool {
        !self.codex.tx_sub.is_closed() && !self.codex.rx_event.is_closed()
    }

    pub async fn load_history(
        &self,
        include_archived: bool,
    ) -> ThreadStoreResult<StoredThreadHistory> {
        let live_thread = self.codex.session.live_thread();
        live_thread.load_history(include_archived).await
    }

    pub async fn read_thread(
        &self,
        include_archived: bool,
        include_history: bool,
    ) -> ThreadStoreResult<StoredThread> {
        let live_thread = self.codex.session.live_thread();
        live_thread
            .read_thread(include_archived, include_history)
            .await
    }

    pub async fn update_thread_metadata(
        &self,
        patch: ThreadMetadataPatch,
        include_archived: bool,
    ) -> ThreadStoreResult<StoredThread> {
        let live_thread = self.codex.session.live_thread();
        live_thread.update_metadata(patch, include_archived).await
    }

    /// Appends rollout items through the live thread so derived metadata stays in sync.
    pub async fn append_rollout_items(&self, items: &[RolloutItem]) -> ThreadStoreResult<()> {
        let live_thread = self.codex.session.live_thread();
        live_thread.append_items(items).await
    }

    pub fn state_db(&self) -> Option<StateDbHandle> {
        self.codex.state_db()
    }

    /// Read the effective config and thread settings at the same state boundary.
    pub async fn config_snapshot_with_runtime_config(
        &self,
    ) -> (ThreadConfigSnapshot, Arc<crate::config::Config>, Arc<codex_login::AuthManager>) {
        self.codex.session.snapshot_with_runtime_config().await
    }

    pub async fn config_snapshot(&self) -> ThreadConfigSnapshot {
        self.codex.thread_config_snapshot().await
    }

    /// Compares an explicit resume hint without copying instructions into every settings snapshot.
    pub async fn base_instructions_match(&self, requested: &str) -> bool {
        self.codex.session.get_base_instructions().await.text == requested
    }

    /// Returns the files that supplied the thread's loaded model instructions.
    pub async fn instruction_sources(&self) -> Vec<PathUri> {
        self.codex.instruction_sources().await
    }

    /// Returns loaded instruction sources rendered as legacy app-server path strings.
    pub async fn legacy_instruction_sources(&self) -> Vec<LegacyAppPathString> {
        self.instruction_sources()
            .await
            .into_iter()
            .map(Into::into)
            .collect()
    }

    pub async fn config(&self) -> Arc<crate::config::Config> {
        self.codex.session.get_config().await
    }

    pub async fn config_for_project_discovery(&self) -> Arc<crate::config::Config> {
        self.codex.session.get_config_for_project_discovery().await
    }

    /// Resolves the MCP runtime configuration using this thread's extension data.
    pub async fn runtime_mcp_config(&self, config: &crate::config::Config) -> codex_mcp::McpConfig {
        self.codex.session.runtime_mcp_config(config).await
    }

    /// Returns the exact MCP config, environment bindings, and manager most recently published.
    pub async fn current_mcp_runtime(&self) -> Arc<crate::session::McpRuntimeSnapshot> {
        self.codex
            .session
            .capture_current_mcp_runtime()
            .await
            .unwrap_or_else(|_| self.codex.session.services.latest_mcp_runtime())
    }

    /// Returns the exact request lifetime for transport- and turn-owned prompts.
    pub fn mcp_elicitation_lifetime(
        &self,
        server_name: &str,
        request_id: &codex_protocol::mcp::RequestId,
    ) -> Option<tokio_util::sync::CancellationToken> {
        let session = &self.codex.session;
        session.turn_mcp_elicitation_lifetime(request_id).or_else(|| {
            session.services.latest_mcp_runtime()
                .manager()
                .elicitation_router()
                .request_lifetime(server_name, request_id)
        })
    }

    /// Refresh the thread's layer-backed user config from a caller-supplied snapshot.
    /// Thread-scoped layers and session-static settings remain unchanged.
    pub async fn refresh_runtime_config(&self, next_config: crate::config::Config) {
        self.codex.session.refresh_runtime_config(next_config).await;
    }

    /// Refreshes runtime config while also publishing the listed materialized feature gates.
    pub async fn refresh_runtime_config_features(
        &self,
        next_config: crate::config::Config,
        refreshed_features: &[Feature],
    ) {
        self.codex
            .session
            .refresh_runtime_config_features(next_config, refreshed_features)
            .await;
    }

    /// Best-effort runtime refresh after the caller invalidated discovery.
    pub async fn refresh_runtime_config_features_after_discovery_invalidation(
        &self,
        next_config: crate::config::Config,
        refreshed_features: &[Feature],
    ) {
        let _ = self
            .try_refresh_runtime_config_features_after_discovery_invalidation(
                next_config,
                refreshed_features,
            )
            .await;
    }

    /// Refresh after shared discovery invalidation, reporting a rejected publication.
    pub async fn try_refresh_runtime_config_features_after_discovery_invalidation(
        &self,
        next_config: crate::config::Config,
        refreshed_features: &[Feature],
    ) -> std::io::Result<()> {
        self.codex
            .session
            .refresh_runtime_config_features_after_discovery_invalidation(
                next_config,
                refreshed_features,
            )
            .await
    }

    /// Reports whether the local shell is ready for this thread.
    /// `None` means local environment resolution is not ready.
    pub async fn primary_environment_has_shell(&self) -> Option<bool> {
        self.codex.thread_primary_environment_has_shell().await
    }

    pub async fn read_mcp_resource(
        &self,
        server: &str,
        uri: &str,
    ) -> anyhow::Result<serde_json::Value> {
        let result = self
            .current_mcp_runtime()
            .await
            .manager_arc()
            .read_resource(server, ReadResourceRequestParams::new(uri))
            .await?;

        Ok(serde_json::to_value(result)?)
    }

    pub async fn call_mcp_tool(
        &self,
        server: &str,
        tool: &str,
        arguments: Option<serde_json::Value>,
        meta: Option<serde_json::Value>,
    ) -> anyhow::Result<CallToolResult> {
        self.current_mcp_runtime()
            .await
            .manager_arc()
            .call_tool(server, tool, arguments, meta)
            .await
    }

    pub fn enabled(&self, feature: Feature) -> bool {
        self.codex.enabled(feature)
    }

    pub fn acquire_out_of_band_elicitation_lease(
        &self,
        lease_id: OutOfBandElicitationLeaseId,
        hold_dispatch: bool,
    ) -> CodexResult<i64> {
        self.out_of_band_elicitations.acquire(lease_id, hold_dispatch)
    }

    pub fn release_out_of_band_elicitation_lease(
        &self,
        lease_id: &OutOfBandElicitationLeaseId,
    ) -> i64 {
        self.out_of_band_elicitations.release(lease_id)
    }

    pub async fn wait_for_pending_dispatches(&self, lease_id: &OutOfBandElicitationLeaseId) -> bool {
        let Some(released) = self.out_of_band_elicitations.release_token(lease_id) else {
            return false;
        };
        tokio::select! {
            biased;
            _ = released.cancelled() => false,
            _ = self.codex.session.services.elicitations.wait_for_pending_dispatches() => !released.is_cancelled(),
        }
    }

    pub fn has_out_of_band_elicitation_lease(&self, lease_id: &OutOfBandElicitationLeaseId) -> bool {
        self.out_of_band_elicitations.contains(lease_id)
    }

    pub fn active_out_of_band_elicitation_lease_count(&self) -> i64 {
        self.out_of_band_elicitations.active_count()
    }
}
