use super::*;
use crate::environment_selection::TurnEnvironmentSnapshot;
use codex_code_mode::CancellationCause;
use codex_core_skills::HostSkillsSnapshot;
use codex_model_provider::SharedModelProvider;
use codex_protocol::ThreadId;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::protocol::ErrorEvent;
use codex_utils_path_uri::PathUri;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use tokio_util::sync::CancellationToken;

mod construction;
mod output_schema;
mod reasoning_effort;

pub(crate) use output_schema::PreparedOutputSchema;
pub(crate) use reasoning_effort::LateReasoningEffort;

#[derive(Clone, Debug)]
pub(crate) struct TurnSkillsContext {
    pub(crate) snapshot: HostSkillsSnapshot,
    pub(crate) implicit_invocation_seen_skills: Arc<Mutex<HashSet<String>>>,
}

impl TurnSkillsContext {
    pub(crate) fn new(snapshot: HostSkillsSnapshot) -> Self {
        Self {
            snapshot,
            implicit_invocation_seen_skills: Arc::new(Mutex::new(HashSet::new())),
        }
    }
}


pub(crate) struct TurnEnvironmentLifecycle {
    cancellation: CancellationToken,
}

impl TurnEnvironmentLifecycle {
    pub(crate) fn new() -> Self {
        Self {
            cancellation: CancellationToken::new(),
        }
    }

    pub(crate) fn cancellation_token(&self) -> CancellationToken {
        self.cancellation.clone()
    }

    pub(crate) fn cancel(&self) {
        self.cancellation.cancel();
    }
}

impl Drop for TurnEnvironmentLifecycle {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DeferredToolActivation {
    pub(crate) root_task_epoch: String,
    pub(crate) provenance: String,
    pub(crate) capability_revision: String,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct DeferredToolActivationState {
    pub(crate) model_visible_schemas: Option<Arc<crate::client_common::ToolSchemaArtifact>>,
    revision: u64,
    capability_revisions: Arc<HashMap<codex_tools::ToolName, String>>,
    activations: HashMap<codex_tools::ToolName, DeferredToolActivation>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct PendingToolContext {
    pub(crate) items: Vec<ResponseItem>,
}

#[derive(Clone)]
pub(crate) struct TurnEnvironment {
    /// Local owner label in operation and output receipts, not a routing selector.
    pub(crate) environment_id: String,
    pub(crate) environment: Arc<Environment>,
    cwd: AbsolutePathBuf,
    cwd_uri: PathUri,
    pub(crate) shell: shell::Shell,
    _lifecycle: Arc<TurnEnvironmentLifecycle>,
}

impl TurnEnvironment {
    pub(crate) fn owner_id(&self) -> String {
        format!("{}:local", self.environment.approval_scope_id())
    }

    pub(crate) fn provenance(&self) -> codex_protocol::items::EnvironmentProvenance {
        codex_protocol::items::EnvironmentProvenance {
            environment_id: self.environment_id.clone(),
            owner_id: self.owner_id(),
        }
    }

    pub(crate) fn new(
        environment: Arc<Environment>,
        cwd: AbsolutePathBuf,
        shell: shell::Shell,
        lifecycle: Arc<TurnEnvironmentLifecycle>,
    ) -> Self {
        let cwd_uri = PathUri::from_abs_path(&cwd);
        Self {
            environment_id: codex_exec_server::LOCAL_ENVIRONMENT_ID.to_owned(),
            environment,
            cwd,
            cwd_uri,
            shell,
            _lifecycle: lifecycle,
        }
    }

    pub(crate) fn native_cwd(&self) -> &AbsolutePathBuf {
        &self.cwd
    }

    pub(crate) fn cwd(&self) -> &PathUri {
        &self.cwd_uri
    }
}

impl std::fmt::Debug for TurnEnvironment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnEnvironment")
            .field("environment", &self.environment)
            .field("cwd", &self.cwd)
            .field("shell", &self.shell)
            .finish_non_exhaustive()
    }
}

/// The context needed for a single turn of the thread.
#[derive(Debug)]
struct CurrentTurnTokenUsage(std::sync::Mutex<codex_protocol::protocol::TokenUsage>);

#[derive(Default)]
struct FirstVisiblePublication(std::sync::atomic::AtomicBool);

impl Default for CurrentTurnTokenUsage {
    fn default() -> Self {
        Self(std::sync::Mutex::new(codex_protocol::protocol::TokenUsage::empty_ledger()))
    }
}

impl TurnContext {
    pub(crate) fn supports_interactive_user_input(&self) -> bool {
        !matches!(self.session_source, SessionSource::Exec | SessionSource::Mcp)
            && self.app_server_client_name.as_deref() != Some("codex_exec")
    }

    pub(crate) fn paired_lifecycle(&self) -> Arc<paired_lifecycle::PairedLifecycle> {
        // Model-specific views share the same turn extension data.
        self.extension_data
            .get_or_init(paired_lifecycle::PairedLifecycle::default)
    }

    pub(crate) fn record_current_turn_usage(&self, usage: &codex_protocol::protocol::TokenUsage) {
        let ledger = self.extension_data.get_or_init(CurrentTurnTokenUsage::default);
        ledger.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).add_assign(usage);
    }

    pub(crate) fn current_turn_usage(&self) -> codex_protocol::protocol::TokenUsage {
        let ledger = self.extension_data.get_or_init(CurrentTurnTokenUsage::default);
        ledger.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    pub(crate) fn record_first_visible_publication(&self) {
        self.turn_timing_state.record_visible_output_publication();
        let observed = self.extension_data.get_or_init(FirstVisiblePublication::default);
        if !observed.0.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::info!(event.name = "codex.visible_output.core_publication",
                turn_id = %self.sub_id,
                offset_ms = self.turn_timing_state.monotonic_offset_ms(),
                endpoint = "post_filter_core_event_queue",
                client_rendered = false,
                "first nonempty visible output accepted after session filtering");
        }
    }
}

/// The context needed for a single turn of the thread.
#[derive(Debug)]
pub struct TurnContext {
    pub(crate) hook_context_budget: Arc<Mutex<codex_context_fragments::ModelContextBudget>>,
    pub(crate) sub_id: String,
    pub(crate) trace_id: Option<String>,
    pub config: Arc<Config>,
    /// Deduplicated workspace roots are immutable for the lifetime of a turn.
    /// Keeping one shared projection avoids rebuilding and cloning the list for
    /// every tool attempt and context projection.
    pub(crate) effective_workspace_roots: Arc<[AbsolutePathBuf]>,
    pub(crate) model_filesystem_context: OnceLock<Arc<str>>,
    /// Fully resolved instructions for this turn. Keeping the rendered text on
    /// the turn avoids rebuilding it during token-estimate and retry paths.
    pub(crate) base_instructions: Arc<BaseInstructions>,
    pub(crate) auth_manager: Option<Arc<AuthManager>>,
    pub(crate) model_info: ModelInfo,
    pub(crate) session_telemetry: SessionTelemetry,
    pub(crate) provider: SharedModelProvider,
    /// The raw per-turn setting before model capability normalization. Policy
    /// telemetry reports this independently from the effective request effort.
    pub(crate) configured_reasoning_effort: Option<ReasoningEffortConfig>,
    pub(crate) reasoning_effort: Option<ReasoningEffortConfig>,
    /// Replaces both efforts above; read them through
    /// `current_reasoning_effort` and `request_reasoning_effort`.
    pub(crate) late_reasoning_effort: LateReasoningEffort,
    pub(crate) reasoning_summary: ReasoningSummaryConfig,
    pub(crate) session_source: SessionSource,
    pub(crate) parent_thread_id: Option<ThreadId>,
    pub(crate) originator: String,
    pub(crate) environments: TurnEnvironmentSnapshot,
    pub(crate) current_date: Option<String>,
    pub(crate) timezone: Option<String>,
    pub(crate) app_server_client_name: Option<String>,
    pub(crate) developer_instructions: Option<String>,
    pub(crate) validation_mode: codex_protocol::validation::ValidationMode,
    pub(crate) validation_root_turn: (String, String),
    pub(crate) personality: Option<Personality>,
    pub(crate) approval_policy: Constrained<AskForApproval>,
    pub(crate) permission_profile: PermissionProfile,
    pub(crate) windows_sandbox_level: WindowsSandboxLevel,
    pub(crate) available_models: Arc<Vec<ModelPreset>>,
    pub(crate) final_output_json_schema: Option<Arc<PreparedOutputSchema>>,
    pub(crate) dynamic_tools: Vec<DynamicToolSpec>,
    pub(crate) workspace_execution_coordinator:
        Arc<crate::tools::parallel::WorkspaceExecutionCoordinator>,
    /// Activations survive sampling requests within this turn. Capability refresh
    /// expires stale revisions; dropping the turn releases the remaining state.
    pub(crate) deferred_tool_activations: Arc<std::sync::RwLock<DeferredToolActivationState>>,
    pub(crate) turn_metadata_state: Arc<TurnMetadataState>,
    pub(crate) extension_data: Arc<codex_extension_api::ExtensionData>,
    /// Shared by model variants of this turn; tool dispatch and ordered delivery
    /// access it without entering the synchronous extension type map.
    pub(crate) pending_post_tool_contexts: Arc<Mutex<HashMap<String, PendingToolContext>>>,
    pub(crate) turn_skills: TurnSkillsContext,
    pub(crate) turn_timing_state: Arc<TurnTimingState>,
    pub(crate) tool_call_acceptance: Arc<crate::state::ToolCallAcceptanceGate>,
    /// Shared across tool calls and model switches; never reset by test failures or edits.
    pub(crate) full_suite_budget: Arc<codex_command_analysis::command_preflight::FullSuiteBudget>,
    /// Remembers completed ordered-history commit retry keys for this turn only.
    pub(crate) durable_history_completed_commits: Arc<Mutex<HashSet<String>>>,
    pub(crate) terminal_error: Arc<Mutex<Option<ErrorEvent>>>,
    /// A PostToolUse workflow stop is sticky across model switches, but does not
    /// cancel or undo tools already executing. The first stopping hook wins.
    pub(crate) post_tool_stop_reason: Arc<OnceLock<String>>,
    /// Identity captured at turn entry, before terminal callbacks can outlive this attempt.
    pub(crate) agent_task_binding: Arc<OnceLock<Option<codex_agent_task_store::AgentTaskBinding>>>,
    pub(crate) server_model_warning_emitted: AtomicBool,
    pub(crate) model_verification_emitted: AtomicBool,
    /// Last tier rejection for this turn; shared with temporary model variants
    /// so repeated sampling does not repeat the same warning.
    pub(crate) service_tier_warning: Arc<std::sync::Mutex<Option<String>>>,
    /// Flat tool names dispatched earlier in this turn, in dispatch order.
    /// PreToolUse hooks receive it so advice the turn already acted on is not
    /// injected again.
    pub(crate) dispatched_tool_names: Arc<std::sync::Mutex<Vec<String>>>,
    /// MCP targets with a transport attempt in this turn, including in-flight calls.
    pub(crate) dispatched_mcp_servers: Arc<std::sync::Mutex<HashSet<String>>>,
    /// Write-once record of why this turn cancelled its in-flight tool calls.
    ///
    /// Recorded before the turn's cancellation token fires, so a tool aborted
    /// by the turn reports the turn's reason. A call that recorded its own
    /// cause — a runtime deadline, say — keeps that more specific attribution.
    pub(crate) cancellation_cause: Arc<OnceLock<CancellationCause>>,
    /// The runtime identity is a pure function of this immutable context, so
    /// it is computed once instead of re-serializing the effective config and
    /// model metadata before every sampling request of the turn.
    pub(crate) runtime_identity_cache: tokio::sync::OnceCell<RuntimeIdentity>,
}

type RuntimeIdentity = (
    BTreeMap<String, String>,
    Option<codex_protocol::protocol::SessionBuildInfo>,
);

/// Exact association is attached to the installed turn and shared by its
/// model variants, not inferred from a reusable thread ID.
struct InstalledFollowup(Arc<crate::agent::control::FollowupWake>);

impl TurnContext {
    pub(crate) fn followup_owner(&self) -> Arc<crate::agent::control::FollowupTurn> {
        self.extension_data.get_or_init(crate::agent::control::FollowupTurn::default)
    }

    pub(crate) fn bind_incoming_followup(&self, wake: Arc<crate::agent::control::FollowupWake>) {
        let previous = self.extension_data.insert(InstalledFollowup(wake));
        debug_assert!(previous.is_none());
    }

    pub(crate) fn owns_incoming_followup(&self, wake: &Arc<crate::agent::control::FollowupWake>) -> bool {
        self.extension_data.get::<InstalledFollowup>()
            .is_some_and(|installed| Arc::ptr_eq(&installed.0, wake))
    }

    pub(crate) async fn queue_post_tool_contexts(
        &self,
        call_id: &str,
        contexts: Vec<ResponseItem>,
    ) {
        if contexts.is_empty() {
            return;
        }
        self.pending_post_tool_contexts
            .lock()
            .await
            .entry(call_id.to_string())
            .or_default()
            .items
            .extend(contexts);
    }

    pub(crate) fn record_dispatched_tool_name(&self, tool_name: &str) {
        self.dispatched_tool_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(tool_name.to_string());
    }

    // History is append-only, so the length is a cheap snapshot for a hook
    // that might be gated out or might not reference the history at all.
    pub(crate) fn dispatched_tool_count(&self) -> usize {
        self.dispatched_tool_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    pub(crate) fn dispatched_tool_names(&self, limit: usize) -> Vec<String> {
        self.dispatched_tool_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .take(limit)
            .cloned()
            .collect()
    }

    pub(crate) fn record_dispatched_mcp_server(&self, server: &str) {
        self.dispatched_mcp_servers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(server.to_owned());
    }

    pub(crate) fn dispatched_mcp_servers(&self) -> HashSet<String> {
        self.dispatched_mcp_servers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Returns the Windows cwd resolved for this turn.
    pub(crate) fn cwd(&self) -> &AbsolutePathBuf {
        &self.config.cwd
    }

    pub(crate) fn effective_workspace_roots(&self) -> &[AbsolutePathBuf] {
        &self.effective_workspace_roots
    }

    pub(crate) fn cwd_uri(&self) -> PathUri {
        PathUri::from_abs_path(self.cwd())
    }

    pub(crate) fn activate_deferred_tools(
        &self,
        tools: impl IntoIterator<Item = codex_tools::ToolName>,
    ) {
        let mut state = self
            .deferred_tool_activations
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut changed = false;
        for tool_name in tools {
            let Some(capability_revision) = state.capability_revisions.get(&tool_name).cloned()
            else {
                continue;
            };
            let activation = DeferredToolActivation {
                root_task_epoch: self.sub_id.clone(),
                provenance: tool_name.to_string(),
                capability_revision,
            };
            changed |= state.activations.get(&tool_name) != Some(&activation);
            state.activations.insert(tool_name, activation);
        }
        if changed {
            state.revision = state.revision.saturating_add(1);
        }
    }

    pub(crate) fn deferred_tool_is_activated(&self, tool_name: &codex_tools::ToolName) -> bool {
        let state = self
            .deferred_tool_activations
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(activation) = state.activations.get(tool_name) else {
            return false;
        };
        activation.root_task_epoch == self.sub_id
            && activation.provenance == tool_name.to_string()
            && state.capability_revisions.get(tool_name) == Some(&activation.capability_revision)
    }

    pub(crate) fn deferred_tool_activation_revision(&self) -> u64 {
        self.deferred_tool_activations
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .revision
    }

    pub(crate) fn deferred_tool_activation_snapshot(
        &self,
    ) -> (u64, HashSet<codex_tools::ToolName>) {
        let state = self
            .deferred_tool_activations
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let activated = state
            .activations
            .iter()
            .filter(|(tool_name, activation)| {
                activation.root_task_epoch == self.sub_id
                    && activation.provenance == tool_name.to_string()
                    && state.capability_revisions.get(*tool_name)
                        == Some(&activation.capability_revision)
            })
            .map(|(tool_name, _)| tool_name)
            .cloned()
            .collect();
        (state.revision, activated)
    }

    pub(crate) fn refresh_deferred_tool_capabilities(
        &self,
        capability_revisions: Arc<HashMap<codex_tools::ToolName, String>>,
    ) {
        let mut state = self
            .deferred_tool_activations
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let capability_changed =
            state.capability_revisions.as_ref() != capability_revisions.as_ref();
        state.capability_revisions = capability_revisions;
        let current_epoch = self.sub_id.as_str();
        let current_revisions = Arc::clone(&state.capability_revisions);
        let before = state.activations.len();
        // Only a changed revision is stale. A capability absent from this
        // registry (for example a timed-out MCP capture) stays dormant: the
        // snapshot and activation checks above never advertise an absent tool,
        // and the same revision becomes visible again once it is re-registered.
        state.activations.retain(|tool_name, activation| {
            activation.root_task_epoch == current_epoch
                && activation.provenance == tool_name.to_string()
                && current_revisions
                    .get(tool_name)
                    .is_none_or(|revision| revision == &activation.capability_revision)
        });
        if capability_changed || state.activations.len() != before {
            state.revision = state.revision.saturating_add(1);
        }
    }

    pub(crate) fn permission_profile(&self) -> PermissionProfile {
        self.permission_profile.clone()
    }

    pub(crate) fn file_system_sandbox_policy(&self) -> FileSystemSandboxPolicy {
        self.permission_profile.file_system_sandbox_policy()
    }

    pub(crate) fn network_sandbox_policy(&self) -> NetworkSandboxPolicy {
        self.permission_profile.network_sandbox_policy()
    }

    pub(crate) fn sandbox_policy(&self) -> SandboxPolicy {
        SandboxPolicy::DangerFullAccess
    }

    pub(crate) fn model_context_window(&self) -> Option<i64> {
        self.model_info.effective_context_window()
    }


    #[expect(
        clippy::expect_used,
        reason = "A failed permission projection must not publish an invented turn context"
    )]
    pub(crate) async fn to_turn_context_item_async(self: &Arc<Self>) -> TurnContextItem {
        let turn = Arc::clone(self);
        tokio::task::spawn_blocking(move || turn.to_turn_context_item())
            .await
            .expect("turn context projection worker panicked")
    }

    /// Identity only: never persist config bodies, which can contain secrets.
    /// Work runs off the async executor once per turn context, not once per
    /// logical request or physical retry. Existing manifests identify tool schemas.
    pub(crate) async fn runtime_identity(self: &Arc<Self>) -> RuntimeIdentity {
        self.runtime_identity_cache
            .get_or_init(|| self.compute_runtime_identity())
            .await
            .clone()
    }

    async fn compute_runtime_identity(self: &Arc<Self>) -> RuntimeIdentity {
        let turn = Arc::clone(self);
        let result = tokio::task::spawn_blocking(move || -> Result<_, serde_json::Error> {
            let mut settings = turn.to_turn_context_item();
            settings.turn_id = None;
            settings.current_date = None;
            // turn_settings_v1 already hashes the tier separately.
            settings.service_tier = None;
            // Desktop's per-thread visualization root is not a runtime
            // setting; keeping it made every thread's settings identity unique.
            if let Some(roots) = settings.workspace_roots.as_mut() {
                roots.retain(|root| {
                    !crate::context::is_session_visualization_directory(
                        &turn.config.codex_home,
                        root.as_path(),
                    )
                });
            }
            let parts = [
                (
                    "config_layers_v1",
                    serde_json::to_value(turn.config.config_layer_stack.effective_config())?,
                ),
                (
                    "turn_settings_v1",
                    serde_json::to_value((
                        settings,
                        &turn.reasoning_summary,
                        &turn.config.service_tier,
                    ))?,
                ),
                ("selected_model_v1", serde_json::to_value(&turn.model_info)?),
            ];
            let mut identity = BTreeMap::new();
            for (name, value) in parts {
                let mut hasher = Sha256::new();
                Digest::update(&mut hasher, name.as_bytes());
                serde_json::to_writer(crate::digest_writer::DigestWriter(&mut hasher), &value)?;
                identity.insert(name.to_string(), hex::encode(hasher.finalize()));
            }
            Ok((identity, Some(codex_rollout::current_harness_build_info())))
        })
        .await;
        match result {
            Ok(Ok(identity)) => identity,
            _ => {
                warn!("runtime input identity capture unavailable");
                (BTreeMap::new(), None)
            }
        }
    }

    pub(crate) fn to_turn_context_item(&self) -> TurnContextItem {
        let workspace_roots = self.effective_workspace_roots();
        let cwd = self.cwd().clone();
        TurnContextItem {
            turn_id: Some(self.sub_id.clone()),
            cwd,
            workspace_roots: (!workspace_roots.is_empty()).then(|| workspace_roots.to_vec()),
            current_date: self.current_date.clone(),
            timezone: self.timezone.clone(),
            approval_policy: self.approval_policy.value(),
            permission_profile: Some(self.permission_profile()),
            network: self.turn_context_network_item(),
            model: self.model_info.slug.clone(),
            service_tier: self.config.service_tier.as_deref()
                .filter(|tier| codex_model_client::client::is_service_tier_label(tier))
                .map(str::to_owned),
            comp_hash: self.model_info.comp_hash.clone(),
            personality: Some(self.personality),

            validation_mode: Some(self.validation_mode),
            validation_root_turn: Some(self.validation_root_turn.clone()),
            validation_attempts: self.full_suite_budget.persisted_attempts(),
            effort: Some(self.current_reasoning_effort()),
            context_provenance: None,
        }
    }

    fn turn_context_network_item(&self) -> Option<TurnContextNetworkItem> {
        let network = self
            .config
            .config_layer_stack
            .requirements()
            .network
            .as_ref()?;
        Some(TurnContextNetworkItem {
            allowed_domains: network
                .domains
                .as_ref()
                .and_then(codex_config::NetworkDomainPermissionsToml::allowed_domains)
                .unwrap_or_default(),
            denied_domains: network
                .domains
                .as_ref()
                .and_then(codex_config::NetworkDomainPermissionsToml::denied_domains)
                .unwrap_or_default(),
        })
    }
}

fn local_time_context() -> (String, String) {
    match iana_time_zone::get_timezone() {
        Ok(timezone) => (Local::now().format("%Y-%m-%d").to_string(), timezone),
        Err(_) => (
            Utc::now().format("%Y-%m-%d").to_string(),
            "Etc/UTC".to_string(),
        ),
    }
}
