use crate::agent::AgentStatus;
use crate::agent::control::AgentExecutionGuard;
use crate::config::ConstraintResult;
use crate::elicitation::OutOfBandElicitationLeaseId;
use crate::elicitation::OutOfBandElicitationLeases;
use crate::session::Codex;
use crate::session::SessionSettingsUpdate;
use crate::session::SteerInputError;
use codex_exec_server::SelectedCapabilityRootsStatus;
use codex_features::Feature;
use codex_otel::SessionTelemetry;
use codex_protocol::ThreadId;
use codex_protocol::config_types::CollaborationMode;
use codex_protocol::config_types::Personality;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::config_types::WindowsSandboxLevel;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::mcp::CallToolResult;
use codex_protocol::models::ActivePermissionProfile;
use codex_protocol::models::ContentItem;
use codex_protocol::models::PermissionProfile;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::AdditionalContextEntry;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::SandboxPolicy;
use codex_protocol::protocol::SessionConfiguredEvent;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::Submission;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::protocol::TokenUsageInfo;
use codex_protocol::protocol::TurnEnvironmentSelection;
use codex_protocol::protocol::TurnEnvironmentSelections;
use codex_protocol::protocol::W3cTraceContext;
use codex_protocol::user_input::UserInput;
use codex_thread_store::StoredThread;
use codex_thread_store::StoredThreadHistory;
use codex_thread_store::ThreadMetadataPatch;
use codex_thread_store::ThreadStoreError;
use codex_thread_store::ThreadStoreResult;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::LegacyAppPathString;
use codex_utils_path_uri::PathUri;
use indexmap::IndexMap;
use rmcp::model::ReadResourceRequestParams;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::watch;

use codex_rollout::state_integration::StateDbHandle;

#[derive(Clone, Debug)]
pub struct ThreadConfigSnapshot {
    pub model: String,
    pub model_provider_id: String,
    pub service_tier: Option<String>,
    pub developer_instructions: Option<String>,
    pub approval_policy: AskForApproval,
    pub permission_profile: PermissionProfile,
    pub active_permission_profile: Option<ActivePermissionProfile>,
    pub windows_sandbox_level: WindowsSandboxLevel,
    pub environments: TurnEnvironmentSelections,
    pub workspace_roots: Vec<AbsolutePathBuf>,
    pub profile_workspace_roots: Vec<AbsolutePathBuf>,
    pub ephemeral: bool,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub reasoning_summary: Option<ReasoningSummary>,
    pub personality: Option<Personality>,
    pub collaboration_mode: CollaborationMode,
    pub session_source: SessionSource,
    pub history_mode: ThreadHistoryMode,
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
    /// The thread is in Plan mode, where automatic idle work must not start a
    /// new model turn.
    PlanMode,
    /// Another turn or task is active, or the idle reservation was lost before
    /// the automatic turn could start.
    Busy,
    /// The session already holds the maximum pending input item or byte budget.
    PendingInputLimitExceeded,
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
        &self.environments.legacy_fallback_cwd
    }

    pub fn environment_selections(&self) -> &[TurnEnvironmentSelection] {
        &self.environments.environments
    }

    pub fn sandbox_policy(&self) -> SandboxPolicy {
        codex_sandboxing::compatibility_sandbox_policy_for_permission_profile(
            &self.permission_profile,
            self.cwd().as_path(),
        )
    }
}

/// Thread settings overrides that app-server validates before starting a turn.
#[derive(Clone, Default)]
pub struct CodexThreadSettingsOverrides {
    pub environments: Option<TurnEnvironmentSelections>,
    pub workspace_roots: Option<Vec<AbsolutePathBuf>>,
    pub profile_workspace_roots: Option<Vec<AbsolutePathBuf>>,
    pub approval_policy: Option<AskForApproval>,
    pub sandbox_policy: Option<SandboxPolicy>,
    pub permission_profile: Option<PermissionProfile>,
    pub active_permission_profile: Option<ActivePermissionProfile>,
    pub windows_sandbox_level: Option<WindowsSandboxLevel>,
    pub model: Option<String>,
    pub effort: Option<Option<ReasoningEffort>>,
    pub summary: Option<ReasoningSummary>,
    pub service_tier: Option<Option<String>>,
    pub collaboration_mode: Option<CollaborationMode>,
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

    pub async fn submit(&self, op: Op) -> CodexResult<String> {
        self.submit_with_trace(op, /*trace*/ None).await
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
        let Some(live_thread) = self.codex.session.live_thread() else {
            return Ok(None);
        };
        live_thread.durable_input_recorded(turn_id).await
    }

    pub(crate) async fn fork_history_snapshot(
        &self,
    ) -> ThreadStoreResult<Option<Arc<StoredThreadHistory>>> {
        let Some(live_thread) = self.codex.session.live_thread() else {
            return Ok(None);
        };
        live_thread.fork_history_snapshot().await.map(Some)
    }

    /// Terminate the background terminals owned at dispatch, in submission order.
    /// Success confirms the process manager's cleanup result, not just enqueueing.
    pub async fn clean_background_terminals(
        &self,
        trace: Option<W3cTraceContext>,
    ) -> Result<(), String> {
        self.codex.clean_background_terminals(trace).await
    }

    pub async fn submit_with_trace(
        &self,
        op: Op,
        trace: Option<W3cTraceContext>,
    ) -> CodexResult<String> {
        if matches!(&op, Op::Shutdown) {
            self.out_of_band_elicitations.close();
        }
        let execution_guard = self.reserve_execution_guard(&op).await?;
        self.submit_op_with_execution_guard(
            op,
            trace,
            /*client_user_message_id*/ None,
            execution_guard,
            /*validation_origin*/ None,
            /*task_message*/ None,
        )
        .await
    }

    pub async fn submit_user_input_with_client_user_message_id(
        &self,
        op: Op,
        trace: Option<W3cTraceContext>,
        client_user_message_id: Option<String>,
    ) -> CodexResult<String> {
        debug_assert!(matches!(op, Op::UserInput { .. }));
        let execution_guard = self.reserve_execution_guard(&op).await?;
        self.submit_op_with_execution_guard(
            op,
            trace,
            client_user_message_id,
            execution_guard,
            /*validation_origin*/ None,
            /*task_message*/ None,
        )
        .await
    }

    /// Reserves the public turn ID with the same canonical generator used by
    /// normal core submissions.
    pub fn reserve_turn_id(&self) -> String {
        self.codex.reserve_turn_id()
    }

    pub async fn find_start_input_receipt(&self, client_id: &str, fingerprint: &str) -> CodexResult<Option<String>> {
        self.codex.session.find_start_receipt(client_id, fingerprint).await
    }

    pub async fn reserve_start_input_receipt(&self, client_id: &str, fingerprint: &str, turn_id: &str) -> CodexResult<String> {
        self.codex.session.reserve_start_receipt(client_id, fingerprint, turn_id).await
    }

    /// Record an additional client identity for a turn the caller has reconciled.
    pub async fn bind_start_input_replay_alias(
        &self,
        client_id: &str,
        fingerprint: &str,
        turn_id: &str,
    ) -> CodexResult<()> {
        let owner = self.codex.session.reserve_start_receipt_with_mode(client_id, fingerprint, turn_id, /*replay_only*/ true).await?;
        if owner != turn_id {
            return Err(CodexErr::InvalidRequest("client submission already belongs to another turn".into()));
        }
        Ok(())
    }

    pub async fn turn_terminal_event(&self, turn_id: &str) -> CodexResult<Option<codex_protocol::protocol::EventMsg>> {
        match self.codex.session.live_thread() {
            Some(thread) => thread.terminal_event(turn_id, false).await.map_err(|error| CodexErr::Fatal(error.to_string())),
            None => Ok(None),
        }
    }

    pub async fn cancel_start_input_receipts(&self, turn_id: &str) -> CodexResult<()> {
        self.codex.session.cancel_turn_receipts(turn_id).await
    }

    pub async fn submit_user_input_with_reserved_turn_id(
        &self,
        turn_id: String,
        op: Op,
        trace: Option<W3cTraceContext>,
        client_user_message_id: Option<String>,
    ) -> CodexResult<()> {
        self.submit_user_input_with_reserved_turn_id_and_cancellation(
            turn_id, op, trace, client_user_message_id,
            tokio_util::sync::CancellationToken::new(),
        ).await
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "The residency pin excludes idle eviction until start admission completes"
    )]
    pub async fn submit_user_input_with_reserved_turn_id_and_cancellation(
        &self,
        turn_id: String,
        op: Op,
        trace: Option<W3cTraceContext>,
        client_user_message_id: Option<String>,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> CodexResult<()> {
        if cancellation.is_cancelled() {
            self.codex.session.reject_unaccepted_start_receipt(&turn_id).await?;
            return Err(CodexErr::TurnAborted);
        }
        debug_assert!(matches!(op, Op::UserInput { .. }));
        let preparation = async {
            let guard = self.reserve_execution_guard(&op).await?;
            let pin = self.residency_gate.read().await;
            Ok((guard, pin))
        };
        let (guard, _residency_pin) = match tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(CodexErr::TurnAborted),
            result = preparation => result,
        } {
            Ok(prepared) => prepared,
            Err(error) => {
                self.codex.session.reject_unaccepted_start_receipt(&turn_id).await?;
                return Err(error);
            }
        };
        let reserved_turn_id = turn_id.clone();
        let result = self.codex
            .submit_with_start_admission(
                Submission {
                    id: turn_id,
                    op,
                    trace,
                    client_user_message_id,
                },
                guard,
                cancellation,
            )
            .await;
        if matches!(&result, Err(CodexErr::TurnAborted | CodexErr::InvalidRequest(_))) {
            self.codex.session.reject_unaccepted_start_receipt(&reserved_turn_id).await?;
        }
        result
    }

    /// Revoke queued compactions without waiting for older ordered operations.
    /// Return any dispatch that already claimed the task-start gate so the
    /// caller can fence installation and stop that exact turn.
    pub fn cancel_pending_manual_compacts(&self, turn_id: Option<&str>) -> (bool, Option<String>) {
        self.codex.cancel_pending_manual_compacts(turn_id)
    }

    /// An acknowledged startup stop must not be overtaken by an older installer.
    /// A timeout reports pending cancellation rather than claiming completion.
    pub async fn wait_for_startup_cancellation(&self) -> CodexResult<()> {
        let _permit = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.codex.session.task_start_gate.acquire(),
        ).await.map_err(|_| CodexErr::InvalidRequest(
            "startup cancellation requested; preparation is still pending".to_string(),
        ))?.map_err(|_| CodexErr::InternalAgentDied)?;
        Ok(())
    }

    pub async fn steer_input(
        &self,
        input: Vec<UserInput>,
        additional_context: IndexMap<String, AdditionalContextEntry>,
        expected_turn_id: Option<&str>,
        client_user_message_id: Option<String>,
        responsesapi_client_metadata: Option<HashMap<String, String>>,
    ) -> Result<String, SteerInputError> {
        self.codex
            .steer_input(
                input,
                additional_context,
                expected_turn_id,
                client_user_message_id,
                responsesapi_client_metadata,
            )
            .await
    }

    /// Injects model-visible items into the currently active turn.
    ///
    /// This is the thread-level bridge to `Session::inject_if_running` for
    /// callers that only hold a `CodexThread`.
    /// It returns the unchanged items when this thread has no active turn.
    pub async fn inject_if_running(
        &self,
        items: Vec<ResponseItem>,
    ) -> Result<(), InjectResponseItemsError> {
        self.codex.session.inject_if_running(items).await
    }

    /// Starts an automatic regular turn with model-visible items only when idle
    /// work is allowed for this thread.
    ///
    /// This is the required entry point for extensions that want to launch
    /// model-visible work from `ThreadLifecycleContributor::on_thread_idle`.
    /// Admission requires that no user/client-triggered turn is queued, no
    /// task is currently active, and the thread is not in Plan mode. Active
    /// Review tasks are rejected by the active-task check because Review turns
    /// are not steerable.
    ///
    /// On rejection, the returned error includes a stable reason and carries
    /// the original `items` unchanged so the caller can decide whether to drop
    /// them, retry later, or log why no automatic turn was started.
    pub async fn try_start_turn_if_idle(
        &self,
        items: Vec<ResponseItem>,
    ) -> Result<(), TryStartTurnIfIdleError> {
        self.codex.session.try_start_turn_if_idle(items).await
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
        let updates = self.thread_settings_update(overrides).await;
        self.codex.session.preview_settings(&updates).await
    }

    async fn thread_settings_update(
        &self,
        overrides: CodexThreadSettingsOverrides,
    ) -> SessionSettingsUpdate {
        let CodexThreadSettingsOverrides {
            environments,
            workspace_roots,
            profile_workspace_roots,
            approval_policy,
            sandbox_policy,
            permission_profile,
            active_permission_profile,
            windows_sandbox_level,
            model,
            effort,
            summary,
            service_tier,
            collaboration_mode,
            personality,
        } = overrides;
        let collaboration_mode = if let Some(collaboration_mode) = collaboration_mode {
            collaboration_mode
        } else {
            self.codex
                .session
                .collaboration_mode()
                .await
                .with_updates(model, effort, /*developer_instructions*/ None)
        };

        SessionSettingsUpdate {
            environments,
            workspace_roots,
            profile_workspace_roots,
            approval_policy,
            sandbox_policy,
            permission_profile,
            active_permission_profile,
            windows_sandbox_level,
            collaboration_mode: Some(collaboration_mode),
            reasoning_summary: summary,
            service_tier,
            personality,
            ..Default::default()
        }
    }

    /// Use sparingly: this is intended to be removed soon.
    pub async fn submit_with_id(&self, sub: Submission) -> CodexResult<()> {
        let execution_guard = self.reserve_execution_guard(&sub.op).await?;
        self.submit_submission_with_execution_guard(
            sub, execution_guard, /*validation_origin*/ None, /*task_message*/ None,
        )
        .await
    }

    /// Request cancellation of only the identified turn, leaving any newer turn untouched.
    pub async fn interrupt_turn_if_active(&self, turn_id: &str) -> CodexResult<bool> {
        // Terminalization is owned by the session tracker, not by this RPC.
        // Accepting the RPC must not cancel admitted writes or admit a successor.
        self.codex
            .session
            .abort_turn_if_active(
                turn_id,
                codex_protocol::protocol::TurnAbortReason::Interrupted,
            )
            .await
    }

    /// Stops agents that a turn which ended on an error left running. With a
    /// turn id it applies only to that turn. Returns whether such a turn was
    /// remembered for this thread.
    pub async fn interrupt_agents_left_running_by_failed_turn(
        &self,
        turn_id: Option<&str>,
    ) -> bool {
        self.codex
            .session
            .interrupt_agents_left_running_by_failed_turn(turn_id)
            .await
    }

    pub(crate) async fn submit_with_preacquired_execution_guard(
        &self,
        op: Op,
        execution_guard: Option<AgentExecutionGuard>,
    ) -> CodexResult<String> {
        self.submit_op_with_execution_guard(
            op,
            /*trace*/ None,
            /*client_user_message_id*/ None,
            execution_guard,
            /*validation_origin*/ None,
            /*task_message*/ None,
        )
        .await
    }

    pub(crate) async fn submit_mailbox_communication(
        &self,
        communication: InterAgentCommunication,
        execution_guard: Option<AgentExecutionGuard>,
        validation_origin: Option<(String, String)>,
        task_message: Option<crate::agent::control::MailboxTaskMessage>,
    ) -> CodexResult<String> {
        self.submit_op_with_execution_guard(
            Op::InterAgentCommunication { communication },
            /*trace*/ None,
            /*client_user_message_id*/ None,
            execution_guard,
            validation_origin,
            task_message,
        )
        .await
    }

    async fn reserve_execution_guard(&self, op: &Op) -> CodexResult<Option<AgentExecutionGuard>> {
        if self.session_source.is_internal() {
            return Ok(None);
        }
        self.codex
            .session
            .services
            .agent_control
            .reserve_execution_capacity_for_op(self.session_configured.thread_id, op)
            .await
    }

    async fn submit_op_with_execution_guard(
        &self,
        op: Op,
        trace: Option<W3cTraceContext>,
        client_user_message_id: Option<String>,
        execution_guard: Option<AgentExecutionGuard>,
        validation_origin: Option<(String, String)>,
        task_message: Option<crate::agent::control::MailboxTaskMessage>,
    ) -> CodexResult<String> {
        let id = self.codex.reserve_turn_id();
        self.submit_submission_with_execution_guard(
            Submission {
                id: id.clone(),
                op,
                client_user_message_id,
                trace,
            },
            execution_guard,
            validation_origin,
            task_message,
        )
        .await?;
        Ok(id)
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "The residency pin must exclude idle eviction until the receiver owns the input"
    )]
    async fn submit_submission_with_execution_guard(
        &self,
        sub: Submission,
        execution_guard: Option<AgentExecutionGuard>,
        validation_origin: Option<(String, String)>,
        task_message: Option<crate::agent::control::MailboxTaskMessage>,
    ) -> CodexResult<()> {
        // Keep idle selection out until the receiver owns the pending input.
        // Capacity is reserved by the caller before taking this pin.
        let _residency_pin = self.residency_gate.read().await;
        let registration = self
            .codex
            .session
            .services
            .agent_control
            .register_execution_permit(
                self.session_configured.thread_id,
                &sub.id,
                execution_guard,
            )?;
        let admission = self
            .codex
            .enqueue_submission(sub, validation_origin, task_message)
            .await?;
        // Once queued, cancellation of the sender must not revoke capacity
        // reserved for the receiver's pending operation.
        registration.commit();
        Codex::await_mailbox_admission(admission).await
    }

    pub async fn next_event(&self) -> CodexResult<Event> {
        self.codex.next_event().await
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

    /// Records a runtime notification with its legacy user-role wire format.
    /// The role is not authority to steer or supersede pending user input.
    pub(crate) async fn inject_user_message_without_turn(&self, message: String) {
        let item = ResponseItem::Message {
            id: None,
            role: "user".to_string(),
            content: vec![ContentItem::InputText { text: message }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        };
        if let Err(error) = self
            .codex
            .session
            .inject_internal_no_new_turn(vec![item], /*current_turn_context*/ None)
            .await
        {
            tracing::warn!(%error, "failed to deliver session-prefix message");
            self.codex
                .session
                .send_event_raw(codex_protocol::protocol::Event {
                    id: String::new(),
                    msg: codex_protocol::protocol::EventMsg::Warning(
                        codex_protocol::protocol::WarningEvent {
                            message: format!("Session-prefix message was not delivered: {error}"),
                        },
                    ),
                })
                .await;
        }
    }

    /// Record raw Responses API items without starting a new turn.
    pub async fn inject_response_items(&self, mut items: Vec<ResponseItem>) -> CodexResult<()> {
        if items.is_empty() {
            return Err(CodexErr::InvalidRequest(
                "items must not be empty".to_string(),
            ));
        }

        // These are newly supplied user inputs, not restored optional history.
        // Prepare the complete batch before any context/history or queue mutation
        // so a required image cannot be silently omitted by history projection.
        for item in &mut items {
            if matches!(item, ResponseItem::Message { role, .. } if role == "user") {
                crate::image_preparation::prepare_required_user_images(item)
                    .map_err(|error| CodexErr::InvalidRequest(error.to_string()))?;
            }
        }
        self.codex.session.input_queue.check_response_item_batch(&items)
            .map_err(|limit| CodexErr::InvalidRequest(format!(
                "pending input limit exceeded ({max_items} items or {max_bytes} bytes); retry with smaller input",
                max_items = limit.max_items,
                max_bytes = limit.max_bytes,
            )))?;
        let turn_context = self.codex.session.new_default_turn().await;
        if self.codex.session.reference_context_item().await.is_none() {
            // This history-only API runs without run_turn, so it owns its initial step.
            let step_context = self
                .codex
                .session
                .capture_step_context(Arc::clone(&turn_context))
                .await?;
            self.codex
                .session
                .record_initial_context_unless_owned(step_context.as_ref())
                .await?;
        }
        self.codex
            .session
            .inject_no_new_turn(items, Some(turn_context.as_ref()))
            .await?;
        self.codex.session.flush_rollout().await?;
        Ok(())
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

    /// Identity of the currently installed worker, not a lagging event projection.
    pub async fn active_turn_id(&self) -> Option<String> {
        self.codex.session.active_turn.lock().await.as_ref()
            .and_then(|turn| turn.task.as_ref())
            .map(|task| task.turn_context.sub_id.clone())
    }

    /// Wait for and identify an already-finalizing turn without replacing it.
    /// A worker that is still running remains a start/steer precondition.
    /// Timing out or dropping this observer leaves the owner and its fences intact.
    pub async fn wait_for_turn_finalization(
        &self,
        wait_timeout: std::time::Duration,
    ) -> Result<Option<String>, TurnFinalizationTimeout> {
        let terminal = {
            let active = self.codex.session.active_turn.lock().await;
            active
                .as_ref()
                .filter(|turn| turn.task.is_none())
                .and_then(|turn| turn.terminal.clone())
        };
        if let Some(terminal) = terminal {
            if tokio::time::timeout(wait_timeout, terminal.wait_completed())
                .await
                .is_err()
            {
                return Err(TurnFinalizationTimeout {
                    turn_id: terminal.turn_id().to_owned(),
                });
            }
            return Ok(Some(terminal.turn_id().to_owned()));
        }
        Ok(None)
    }

    pub async fn load_history(
        &self,
        include_archived: bool,
    ) -> ThreadStoreResult<StoredThreadHistory> {
        let live_thread = self
            .codex
            .session
            .live_thread_for_persistence("load history")
            .map_err(|err| ThreadStoreError::Internal {
                message: err.to_string(),
            })?;
        live_thread.load_history(include_archived).await
    }

    pub async fn read_thread(
        &self,
        include_archived: bool,
        include_history: bool,
    ) -> ThreadStoreResult<StoredThread> {
        let live_thread = self
            .codex
            .session
            .live_thread_for_persistence("read thread")
            .map_err(|err| ThreadStoreError::Internal {
                message: err.to_string(),
            })?;
        live_thread
            .read_thread(include_archived, include_history)
            .await
    }

    pub async fn update_thread_metadata(
        &self,
        patch: ThreadMetadataPatch,
        include_archived: bool,
    ) -> ThreadStoreResult<StoredThread> {
        let live_thread = self
            .codex
            .session
            .live_thread_for_persistence("update thread metadata")
            .map_err(|err| ThreadStoreError::Internal {
                message: err.to_string(),
            })?;
        live_thread.update_metadata(patch, include_archived).await
    }

    /// Appends rollout items through the live thread so derived metadata stays in sync.
    pub async fn append_rollout_items(&self, items: &[RolloutItem]) -> ThreadStoreResult<()> {
        let live_thread = self
            .codex
            .session
            .live_thread_for_persistence("append rollout items")
            .map_err(|err| ThreadStoreError::Internal {
                message: err.to_string(),
            })?;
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

    pub fn multi_agent_version(&self) -> Option<MultiAgentVersion> {
        self.codex.session.multi_agent_version()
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

    pub async fn environment_selections(&self) -> Vec<TurnEnvironmentSelection> {
        self.codex.thread_environment_selections().await
    }

    /// Reports whether the selected primary environment exposes a shell.
    /// `None` means that the thread has no selected environment.
    pub async fn primary_environment_has_shell(&self) -> Option<bool> {
        self.codex.thread_primary_environment_has_shell().await
    }

    /// Passively inspects the selected capability roots whose environments are ready now.
    pub fn inspect_selected_capability_roots(&self) -> SelectedCapabilityRootsStatus {
        self.codex
            .session
            .services
            .turn_environments
            .environment_manager()
            .inspect_selected_capability_roots(
                &self.codex.session.services.selected_capability_roots,
            )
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
