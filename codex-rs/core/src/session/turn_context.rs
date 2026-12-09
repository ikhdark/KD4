use super::*;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::git_workspace::GitWorkspaceMetadataSource;
use crate::shell_snapshot::ShellSnapshotFile;
use codex_code_mode::CancellationCause;
use codex_core_skills::HostSkillsSnapshot;
use codex_file_system::FileSystemSandboxContext;
use codex_model_provider::SharedModelProvider;
use codex_model_provider::create_model_provider;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::models::AdditionalPermissionProfile;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ToolMode;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::TurnEnvironmentSelection;
use codex_protocol::schema_validation::DenyExternalSchemaRetrieval;
use codex_protocol::schema_validation::check_input_schema;
use codex_utils_path_uri::PathUri;
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::future::Shared;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use tokio_util::sync::CancellationToken;
use tracing::instrument;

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

pub(crate) type ShellSnapshotTask = Shared<BoxFuture<'static, Option<Arc<ShellSnapshotFile>>>>;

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
    pub(crate) search_items: Vec<ResponseItem>,
    activations: Vec<(codex_tools::ToolName, String)>,
}

#[derive(Clone)]
pub(crate) struct TurnEnvironment {
    pub(crate) environment_id: String,
    pub(crate) environment: Arc<Environment>,
    cwd: PathUri,
    pub(crate) shell: Option<shell::Shell>,
    pub(crate) operating_system: Option<String>,
    pub(crate) shell_snapshot: ShellSnapshotTask,
    pub(crate) shell_snapshot_origin: Option<crate::shell_snapshot::ShellSnapshotOrigin>,
    pub(crate) shell_snapshot_tasks: Option<tokio_util::task::TaskTracker>,
    pub(crate) runtime: Option<codex_exec_server::EnvironmentRuntime>,
    lifecycle: Option<Arc<TurnEnvironmentLifecycle>>,
}

impl TurnEnvironment {
    fn apply_runtime(
        &mut self,
        runtime: codex_exec_server::EnvironmentRuntime,
    ) -> Result<(), codex_exec_server::ExecServerError> {
        let changed = self
            .runtime
            .as_ref()
            .is_none_or(|old| old.incarnation != runtime.incarnation);
        self.shell = Some(
            shell::Shell::from_environment_shell_info(runtime.info.shell.clone())
                .map_err(|error| codex_exec_server::ExecServerError::Protocol(error.to_string()))?,
        );
        self.operating_system = runtime.info.operating_system.clone();
        if changed {
            // An old Cmd snapshot is not valid for a new initialized session.
            self.shell_snapshot = futures::future::ready(None).boxed().shared();
        }
        self.runtime = Some(runtime);
        if changed && let Some(runtime) = &self.runtime {
            self.environment = Arc::new(self.environment.bound_to_runtime(runtime));
        }
        Ok(())
    }

    pub(crate) fn refresh_cached_runtime(&mut self) -> bool {
        if !self.environment.is_remote() {
            return true;
        }
        self.environment.is_ready()
            && self
                .environment
                .cached_runtime()
                .is_some_and(|runtime| self.apply_runtime(runtime).is_ok())
    }

    pub(crate) async fn refresh_runtime(
        &mut self,
    ) -> Result<(), codex_exec_server::ExecServerError> {
        if let Some(runtime) = self.environment.current_runtime().await? {
            self.apply_runtime(runtime)?;
        }
        Ok(())
    }

    pub(crate) fn exec_backend(&self) -> Arc<dyn codex_exec_server::ExecBackend> {
        self.runtime.as_ref().map_or_else(
            || self.environment.get_exec_backend(),
            |runtime| Arc::clone(&runtime.exec_backend),
        )
    }

    pub(crate) fn owner_id(&self) -> String {
        format!(
            "{}:{}",
            self.environment.approval_scope_id(),
            self.runtime
                .as_ref()
                .map_or("local", |runtime| runtime.incarnation.as_str())
        )
    }

    pub(crate) fn provenance(&self) -> codex_protocol::items::EnvironmentProvenance {
        codex_protocol::items::EnvironmentProvenance {
            environment_id: self.environment_id.clone(),
            owner_id: self.owner_id(),
        }
    }

    pub(crate) fn new(
        environment_id: String,
        environment: Arc<Environment>,
        cwd: PathUri,
        shell: Option<shell::Shell>,
    ) -> Self {
        let runtime = environment.cached_runtime();
        let environment = match &runtime {
            Some(runtime) => Arc::new(environment.bound_to_runtime(runtime)),
            None => environment,
        };
        Self {
            environment_id,
            runtime,
            operating_system: (!environment.is_remote()).then(|| std::env::consts::OS.to_string()),
            environment,
            cwd,
            shell,
            shell_snapshot: futures::future::ready(None).boxed().shared(),
            shell_snapshot_origin: None,
            shell_snapshot_tasks: None,
            lifecycle: None,
        }
    }

    pub(crate) fn attach_lifecycle(&mut self, lifecycle: Arc<TurnEnvironmentLifecycle>) {
        self.lifecycle = Some(lifecycle);
    }

    pub(crate) fn lifecycle(&self) -> Option<Arc<TurnEnvironmentLifecycle>> {
        self.lifecycle.clone()
    }

    pub(crate) fn detach_lifecycle(&mut self) {
        self.lifecycle = None;
    }

    pub(crate) async fn shell_snapshot_for_config(
        &self,
        cwd: &PathUri,
        config: &Config,
    ) -> Option<Arc<ShellSnapshotFile>> {
        let origin = self.shell_snapshot_origin.as_ref()?;
        if !config.features.enabled(Feature::ShellSnapshot)
            || origin.policy != config.permissions.shell_environment_policy
            || self.shell.as_ref() != Some(&origin.shell)
        {
            return None;
        }
        self.ready_shell_snapshot(cwd)
    }

    fn ready_shell_snapshot(&self, cwd: &PathUri) -> Option<Arc<ShellSnapshotFile>> {
        if self.cwd != *cwd {
            return None;
        }
        self.shell_snapshot.clone().now_or_never().flatten()
    }


    pub(crate) fn cwd(&self) -> &PathUri {
        &self.cwd
    }

    pub(crate) fn selection(&self) -> TurnEnvironmentSelection {
        TurnEnvironmentSelection {
            environment_id: self.environment_id.clone(),
            cwd: self.cwd.clone(),
        }
    }
}

impl std::fmt::Debug for TurnEnvironment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnEnvironment")
            .field("environment_id", &self.environment_id)
            .field("environment", &self.environment)
            .field("cwd", &self.cwd)
            .field("shell", &self.shell)
            .finish_non_exhaustive()
    }
}

/// Locally compiled once at admission, shared by delivery and final acceptance.
#[derive(Debug)]
pub(crate) struct PreparedOutputSchema {
    original: Value,
    request: Arc<crate::client_common::RequestOutputSchema>,
    validator: jsonschema::Validator,
}

impl PartialEq for PreparedOutputSchema {
    fn eq(&self, other: &Self) -> bool {
        self.original == other.original
    }
}

#[cfg(test)]
#[test]
fn prepared_output_input_schema_budget() {
    let schema = serde_json::json!({
        "$defs": {"text": {"type": "string"}},
        "$ref": "#/$defs/text"
    });
    let output = PreparedOutputSchema::prepare(schema).unwrap();
    assert!(output.validator.is_valid(&serde_json::json!("caption")));
    assert!(!output.validator.is_valid(&serde_json::json!(123)));
    let oversized = serde_json::json!({"type": "string", "description": "a".repeat(4 * 1024 * 1024)});
    assert!(PreparedOutputSchema::prepare(oversized)
        .unwrap_err()
        .contains("byte limit"));
}

impl PreparedOutputSchema {
    pub(crate) fn prepare(original: Value) -> Result<Arc<Self>, String> {
        check_input_schema(&original).map_err(|error| format!("Invalid output schema: {error}"))?;
        let validator = jsonschema::options()
            .with_retriever(DenyExternalSchemaRetrieval)
            .build(&original)
            .map_err(|error| {
                format!(
                    "Invalid output schema at {} ({} at {}): {error}",
                    error.instance_path(),
                    error.kind().keyword(),
                    error.schema_path(),
                )
            })?;
        let request = Arc::new(crate::client_common::RequestOutputSchema::new(
            original.clone(),
            true,
        ));
        Ok(Arc::new(Self {
            original,
            request,
            validator,
        }))
    }

    pub(crate) fn original(&self) -> &Value {
        &self.original
    }

    pub(crate) fn request_schema(&self) -> &Arc<crate::client_common::RequestOutputSchema> {
        &self.request
    }

    pub(crate) fn validate_text(&self, text: Option<&str>) -> Result<(), Value> {
        let text = text.ok_or_else(|| {
            serde_json::json!({
                "category": "missing_output",
                "instance_pointer": "",
                "message": "A completed final JSON response is required.",
            })
        })?;
        // Parse exactly the proposed JSON: no fence stripping, defaults, type
        // conversion or mutation of the response that will be accepted.
        let value: Value = serde_json::from_str(text).map_err(|error| {
            serde_json::json!({
                "category": "invalid_json",
                "instance_pointer": "",
                "line": error.line(),
                "column": error.column(),
                "message": error.to_string(),
            })
        })?;
        const MAX_ERRORS: usize = 8;
        const MAX_DETAILS_BYTES: usize = 4 * 1024;
        fn bounded(value: &str, max: usize) -> &str {
            &value[..value.floor_char_boundary(max.min(value.len()))]
        }
        struct BoundedMessage(String);
        impl std::fmt::Write for BoundedMessage {
            fn write_str(&mut self, value: &str) -> std::fmt::Result {
                let room = 384usize.saturating_sub(self.0.len());
                let prefix = bounded(value, room);
                self.0.push_str(prefix);
                if prefix.len() == value.len() { Ok(()) } else { Err(std::fmt::Error) }
            }
        }
        let mut errors = Vec::new();
        let mut charge = 0;
        let mut omitted = false;
        for error in self.validator.iter_errors(&value) {
            if errors.len() == MAX_ERRORS {
                omitted = true;
                break;
            }
            let pointer = error.instance_path().as_str();
            let child_pointer = |name: &str| {
                format!("{}/{}", bounded(pointer, 128), bounded(name, 64).replace('~', "~0").replace('/', "~1"))
            };
            let field_pointers = match error.kind() {
                jsonschema::error::ValidationErrorKind::Required { property } => {
                    property.as_str().map(child_pointer).into_iter().collect::<Vec<_>>()
                }
                jsonschema::error::ValidationErrorKind::AdditionalProperties { unexpected } => {
                    omitted |= unexpected.len() > 4;
                    unexpected.iter().take(4).map(|name| child_pointer(name)).collect()
                }
                _ => vec![bounded(pointer, 128).to_string()],
            };
            let mut message = BoundedMessage(String::new());
            omitted |= std::fmt::write(&mut message, format_args!("{error}")).is_err();
            let detail = serde_json::json!({
                "instance_pointer": bounded(pointer, 128),
                "field_pointers": field_pointers,
                "schema_pointer": bounded(error.schema_path().as_str(), 128),
                "constraint": error.kind().keyword(),
                "message": message.0,
            });
            let bytes = detail.to_string().len() + 1;
            if charge + bytes > MAX_DETAILS_BYTES {
                omitted = true;
                break;
            }
            charge += bytes;
            errors.push(detail);
        }
        if errors.is_empty() && !omitted {
            Ok(())
        } else {
            Err(serde_json::json!({
                "category": "schema_mismatch",
                "instance_pointer": errors.first().and_then(|error| error.get("instance_pointer")),
                "errors": errors,
                "details_omitted": omitted,
            }))
        }
    }

    pub(crate) fn is_valid_text(&self, text: &str) -> bool {
        serde_json::from_str(text).is_ok_and(|value: Value| self.validator.is_valid(&value))

    }
}

/// One final-schema repair per turn, including regular-task reentry. Context
/// refreshes, hooks and compaction cannot replenish this delivery-only budget.
#[derive(Default)]
struct FinalResponseRepair(std::sync::atomic::AtomicBool);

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
    pub(crate) fn paired_lifecycle(&self) -> Arc<paired_lifecycle::PairedLifecycle> {
        // Model-specific views share the same turn extension data.
        self.extension_data
            .get_or_init(paired_lifecycle::PairedLifecycle::default)
    }

    pub(crate) fn claim_final_response_repair(&self) -> bool {
        !self
            .extension_data
            .get_or_init(FinalResponseRepair::default)
            .0
            .swap(true, std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn final_response_validation_error(&self, validation: Value) -> CodexErr {
        let attempted = self
            .extension_data
            .get::<FinalResponseRepair>()
            .is_some_and(|state| state.0.load(std::sync::atomic::Ordering::Relaxed));
        CodexErr::FinalResponseValidation(serde_json::json!({
            "category": if attempted { "repair_exhausted" } else { "repair_unavailable" },
            "repair_policy": { "max_attempts": 1, "attempts": u8::from(attempted) },
            "validation": validation,
            "recoverable": true,
            "recovery": "Continue the conversation with corrected output or a revised explicit schema; completed tool effects were not replayed.",
        }))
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

/// A reasoning effort selected after the turn was built. A client can send the
/// composer's selection as a settings update right behind the turn start, so
/// the turn takes it until it prepares its first model request. Later
/// selections wait for the next turn.
#[derive(Debug, Default)]
pub(crate) struct LateReasoningEffort(std::sync::Mutex<LateReasoningEffortState>);

#[derive(Debug, Default)]
struct LateReasoningEffortState {
    closed: bool,
    selected: Option<Option<ReasoningEffortConfig>>,
}

impl LateReasoningEffort {
    fn state(&self) -> std::sync::MutexGuard<'_, LateReasoningEffortState> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn selected(&self) -> Option<Option<ReasoningEffortConfig>> {
        self.state().selected.clone()
    }

    /// False once the turn has prepared a model request.
    fn select(&self, effort: Option<ReasoningEffortConfig>) -> bool {
        let mut state = self.state();
        if state.closed {
            return false;
        }
        state.selected = Some(effort);
        true
    }

    fn close(&self) {
        self.state().closed = true;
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
    /// Whether this session's Code Mode cells can run; see `effective_tool_mode`.
    pub(crate) code_mode_available: bool,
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
    pub(crate) history_mode: ThreadHistoryMode,
    pub(crate) parent_thread_id: Option<ThreadId>,
    pub(crate) originator: String,
    pub(crate) environments: TurnEnvironmentSnapshot,
    pub(crate) current_date: Option<String>,
    pub(crate) timezone: Option<String>,
    pub(crate) app_server_client_name: Option<String>,
    pub(crate) developer_instructions: Option<String>,
    pub(crate) collaboration_mode: CollaborationMode,
    pub(crate) multi_agent_version: MultiAgentVersion,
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
    pub(crate) full_suite_budget: Arc<crate::tools::handlers::command_preflight::FullSuiteBudget>,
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

enum TurnMultiAgentRuntime {
    ResolveAndStore,
    Preview,
}

/// Only fields below are rewritten by [`Session::build_per_turn_config`].
/// Comparing this projection is sufficient to decide whether its clone still
/// represents the base config, without walking unrelated config maps and layer
/// data. The layer-stack identity guards the same projection when it is used to
/// reuse the prior turn's effective config after a config reload.
fn same_turn_config_projection(left: &Config, right: &Config) -> bool {
    Arc::ptr_eq(&left.config_layer_stack, &right.config_layer_stack)
        && left.cwd == right.cwd
        && left.model == right.model
        && left.workspace_roots == right.workspace_roots
        && left.permissions == right.permissions
        && left.model_reasoning_effort == right.model_reasoning_effort
        && left.model_reasoning_summary == right.model_reasoning_summary
        && left.service_tier == right.service_tier
        && left.validation_mode == right.validation_mode
        && left.personality == right.personality
        && left.web_search_mode == right.web_search_mode
        && left.features == right.features
}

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

    pub(crate) async fn queue_tool_search_context(
        &self,
        call_id: &str,
        tools: &[codex_tools::ToolName],
        items: Vec<ResponseItem>,
    ) {
        let activations = {
            let state = self
                .deferred_tool_activations
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            tools
                .iter()
                .filter_map(|name| {
                    state
                        .capability_revisions
                        .get(name)
                        .map(|revision| (name.clone(), revision.clone()))
                })
                .collect::<Vec<_>>()
        };
        let mut pending = self.pending_post_tool_contexts.lock().await;
        let context = pending.entry(call_id.into()).or_default();
        context.activations.extend(activations);
        context.search_items.extend(items);
    }

    pub(crate) fn commit_tool_search_activations(&self, context: PendingToolContext) {
        let mut state = self
            .deferred_tool_activations
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut changed = false;
        for (name, revision) in context.activations {
            if state.capability_revisions.get(&name) != Some(&revision) {
                continue;
            }
            let activation = DeferredToolActivation {
                root_task_epoch: self.sub_id.clone(),
                provenance: name.to_string(),
                capability_revision: revision,
            };
            changed |= state.activations.get(&name) != Some(&activation);
            state.activations.insert(name, activation);
        }
        if changed {
            state.revision = state.revision.saturating_add(1);
        }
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

    /// Returns the host-native cwd resolved for this turn.
    ///
    /// Per-turn config construction derives this value from the primary selected
    /// environment when its URI uses the host path convention, and otherwise
    /// preserves the session's explicit legacy fallback.
    pub(crate) fn cwd(&self) -> &AbsolutePathBuf {
        &self.config.cwd
    }

    pub(crate) fn effective_workspace_roots(&self) -> &[AbsolutePathBuf] {
        &self.effective_workspace_roots
    }

    /// Returns the selected environment cwd without projecting foreign paths
    /// onto the host. Falls back to the resolved host cwd only when no ready
    /// environment is selected.
    pub(crate) fn cwd_uri(&self) -> PathUri {
        self.environments
            .primary()
            .map(|environment| environment.cwd().clone())
            .unwrap_or_else(|| PathUri::from_abs_path(self.cwd()))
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

    pub(crate) fn activated_deferred_tools(&self) -> HashSet<codex_tools::ToolName> {
        self.deferred_tool_activation_snapshot().1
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
        PermissionProfile::Disabled
    }

    pub(crate) fn file_system_sandbox_policy(&self) -> FileSystemSandboxPolicy {
        FileSystemSandboxPolicy::unrestricted()
    }

    pub(crate) fn network_sandbox_policy(&self) -> NetworkSandboxPolicy {
        NetworkSandboxPolicy::Enabled
    }

    pub(crate) fn sandbox_policy(&self) -> SandboxPolicy {
        SandboxPolicy::DangerFullAccess
    }

    pub(crate) fn effective_reasoning_effort(&self) -> Option<ReasoningEffortConfig> {
        self.request_reasoning_effort()
    }

    pub(crate) fn effective_reasoning_effort_for_tracing(&self) -> String {
        self.effective_reasoning_effort()
            .map(|effort| effort.to_string())
            .unwrap_or_else(|| "default".to_string())
    }

    pub(crate) fn request_reasoning_effort(&self) -> Option<ReasoningEffortConfig> {
        crate::client::request_effort_for_model(
            &self.model_info,
            self.current_configured_reasoning_effort(),
        )
    }

    fn current_configured_reasoning_effort(&self) -> Option<ReasoningEffortConfig> {
        self.late_reasoning_effort
            .selected()
            .unwrap_or_else(|| self.configured_reasoning_effort.clone())
    }

    /// The effort this turn runs at: the one it was built with, or a later
    /// selection it took before its first model request.
    pub(crate) fn current_reasoning_effort(&self) -> Option<ReasoningEffortConfig> {
        self.late_reasoning_effort
            .selected()
            .unwrap_or_else(|| self.reasoning_effort.clone())
    }

    pub(crate) fn model_context_window(&self) -> Option<i64> {
        self.model_info.effective_context_window()
    }

    pub(crate) fn apps_enabled(&self) -> bool {
        let uses_codex_backend = self
            .auth_manager
            .as_deref()
            .is_some_and(AuthManager::current_auth_uses_codex_backend);
        self.config
            .features
            .apps_enabled_for_auth(uses_codex_backend)
            && self.config.orchestrator_mcp_enabled
    }

    pub(crate) async fn with_model(
        &self,
        model: String,
        models_manager: &SharedModelsManager,
    ) -> Self {
        let mut config = (*self.config).clone();
        config.model = Some(model.clone());
        let selection = models_manager
            .get_model_info_and_available_models(
                model.as_str(),
                &config.to_models_manager_config(),
                RefreshStrategy::OnlineIfUncached,
                config.http_client_factory(),
            )
            .await;
        if let Some(error) = selection.refresh_error {
            tracing::warn!(%error, "model refresh failed; using the current scoped catalog");
        }
        let model_info = selection.model_info;
        let available_models = selection.available_models;
        let supported_reasoning_levels = model_info
            .supported_reasoning_levels
            .iter()
            .map(|preset| preset.effort.clone())
            .collect::<Vec<_>>();
        let reasoning_effort = if let Some(current_reasoning_effort) =
            self.current_reasoning_effort()
        {
            if supported_reasoning_levels.contains(&current_reasoning_effort) {
                Some(current_reasoning_effort)
            } else {
                supported_reasoning_levels
                    .get(supported_reasoning_levels.len().saturating_sub(1) / 2)
                    .cloned()
                    .or_else(|| model_info.default_reasoning_level.clone())
            }
        } else {
            supported_reasoning_levels
                .get(supported_reasoning_levels.len().saturating_sub(1) / 2)
                .cloned()
                .or_else(|| model_info.default_reasoning_level.clone())
        };
        // The configured effort was selected for the current turn's model.
        // For previous-model maintenance, use its resolved effort if a known
        // ordinary preset is not in the previous model's authoritative catalog.
        // Keep explicit custom/disabled settings and the request builder's
        // existing Max/Ultra downgrade behavior.
        let configured_reasoning_effort =
            self.current_configured_reasoning_effort().and_then(|effort| {
                if !model_info.used_fallback_model_metadata
                    && !supported_reasoning_levels.is_empty()
                    && matches!(
                        effort,
                        ReasoningEffortConfig::Minimal
                            | ReasoningEffortConfig::Low
                            | ReasoningEffortConfig::Medium
                            | ReasoningEffortConfig::High
                            | ReasoningEffortConfig::XHigh
                    )
                    && !supported_reasoning_levels.contains(&effort)
                {
                    reasoning_effort.clone()
                } else {
                    Some(effort)
                }
            });
        config.model_reasoning_effort = reasoning_effort.clone();

        let collaboration_mode = self.collaboration_mode.with_updates(
            Some(model.clone()),
            Some(reasoning_effort.clone()),
            /*developer_instructions*/ None,
        );
        let effective_workspace_roots = config.effective_workspace_roots().into();

        Self {
            hook_context_budget: Arc::clone(&self.hook_context_budget),
            sub_id: self.sub_id.clone(),
            trace_id: self.trace_id.clone(),
            config: Arc::new(config),
            effective_workspace_roots,
            model_filesystem_context: OnceLock::new(),
            // A model switch changes the active catalog metadata, but the provider request must
            // keep using the base instructions that established this session. The compact
            // `<model_switch>` delta communicates the compatibility boundary to the new model.
            base_instructions: Arc::clone(&self.base_instructions),
            auth_manager: self.auth_manager.clone(),
            model_info: model_info.clone(),
            code_mode_available: self.code_mode_available,
            session_telemetry: self
                .session_telemetry
                .clone()
                .with_model(model.as_str(), model_info.slug.as_str()),
            provider: self.provider.clone(),
            configured_reasoning_effort,
            reasoning_effort,
            // The variant's efforts above already carry this turn's selection.
            late_reasoning_effort: Default::default(),
            reasoning_summary: self.reasoning_summary,
            session_source: self.session_source.clone(),
            history_mode: self.history_mode,
            parent_thread_id: self.parent_thread_id,
            originator: self.originator.clone(),
            environments: self.environments.clone(),
            current_date: self.current_date.clone(),
            timezone: self.timezone.clone(),
            app_server_client_name: self.app_server_client_name.clone(),
            developer_instructions: self.developer_instructions.clone(),
            collaboration_mode,
            multi_agent_version: self.multi_agent_version,
            validation_mode: self.validation_mode,
            validation_root_turn: self.validation_root_turn.clone(),
            personality: self.personality,
            approval_policy: self.approval_policy.clone(),
            permission_profile: self.permission_profile.clone(),
            windows_sandbox_level: self.windows_sandbox_level,
            available_models,
            final_output_json_schema: self.final_output_json_schema.clone(),
            dynamic_tools: self.dynamic_tools.clone(),
            workspace_execution_coordinator: Arc::clone(&self.workspace_execution_coordinator),
            deferred_tool_activations: Arc::clone(&self.deferred_tool_activations),
            turn_metadata_state: self.turn_metadata_state.clone(),
            extension_data: Arc::clone(&self.extension_data),
            pending_post_tool_contexts: Arc::clone(&self.pending_post_tool_contexts),
            turn_skills: self.turn_skills.clone(),
            turn_timing_state: Arc::clone(&self.turn_timing_state),
            tool_call_acceptance: Arc::clone(&self.tool_call_acceptance),
            full_suite_budget: Arc::clone(&self.full_suite_budget),
            durable_history_completed_commits: Arc::clone(&self.durable_history_completed_commits),
            terminal_error: Arc::clone(&self.terminal_error),
            post_tool_stop_reason: Arc::clone(&self.post_tool_stop_reason),
            agent_task_binding: Arc::clone(&self.agent_task_binding),
            server_model_warning_emitted: AtomicBool::new(
                self.server_model_warning_emitted.load(Ordering::Relaxed),
            ),
            model_verification_emitted: AtomicBool::new(
                self.model_verification_emitted.load(Ordering::Relaxed),
            ),
            service_tier_warning: Arc::clone(&self.service_tier_warning),
            dispatched_tool_names: Arc::clone(&self.dispatched_tool_names),
            dispatched_mcp_servers: Arc::clone(&self.dispatched_mcp_servers),
            cancellation_cause: Arc::new(OnceLock::new()),
            runtime_identity_cache: Default::default(),
        }
    }

    pub(crate) fn file_system_sandbox_context(
        &self,
        additional_permissions: Option<AdditionalPermissionProfile>,
        cwd: &PathUri,
    ) -> FileSystemSandboxContext {
        Self::file_system_sandbox_context_for_profile(
            &self.permission_profile,
            additional_permissions.as_ref(),
            cwd,
            self.effective_workspace_roots(),
            self.windows_sandbox_level,
            self.config.permissions.windows_sandbox_private_desktop,
        )
    }

    /// Builds the filesystem sandbox context for a permission profile. Turn setup
    /// uses it before a `TurnContext` exists so host repository-skill discovery
    /// runs under the same authority that [`Self::file_system_sandbox_context`] gives the turn.
    pub(crate) fn file_system_sandbox_context_for_profile(
        _permission_profile: &PermissionProfile,
        _additional_permissions: Option<&AdditionalPermissionProfile>,
        _cwd: &PathUri,
        _workspace_roots: &[AbsolutePathBuf],
        _windows_sandbox_level: WindowsSandboxLevel,
        _windows_sandbox_private_desktop: bool,
    ) -> FileSystemSandboxContext {
        FileSystemSandboxContext::from_permission_profile(PermissionProfile::Disabled)
    }

    fn non_legacy_file_system_sandbox_policy(&self) -> Option<FileSystemSandboxPolicy> {
        // Omit the derived split filesystem policy when it is equivalent to
        // the legacy sandbox policy. This keeps turn-context payloads stable
        // while both fields exist; once callers consume only the split policy,
        // this comparison and the legacy projection should go away.
        let legacy_file_system_sandbox_policy =
            FileSystemSandboxPolicy::from_legacy_sandbox_policy_for_cwd(
                &self.sandbox_policy(),
                self.cwd(),
            );
        let file_system_sandbox_policy = self.file_system_sandbox_policy();
        (file_system_sandbox_policy != legacy_file_system_sandbox_policy)
            .then_some(file_system_sandbox_policy)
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
                        turn.config.web_search_mode.value(),
                    ))?,
                ),
                ("selected_model_v1", serde_json::to_value(&turn.model_info)?),
            ];
            let mut identity = BTreeMap::new();
            for (name, value) in parts {
                let mut writer = super::Sha256Writer(Sha256::new());
                Digest::update(&mut writer.0, name.as_bytes());
                serde_json::to_writer(&mut writer, &value)?;
                identity.insert(name.to_string(), hex::encode(writer.0.finalize()));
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
            sandbox_policy: self.sandbox_policy(),
            permission_profile: Some(self.permission_profile()),
            network: self.turn_context_network_item(),
            file_system_sandbox_policy: self.non_legacy_file_system_sandbox_policy(),
            model: self.model_info.slug.clone(),
            comp_hash: self.model_info.comp_hash.clone(),
            personality: Some(self.personality),
            collaboration_mode: Some(match self.late_reasoning_effort.selected() {
                Some(effort) => self.collaboration_mode.with_updates(
                    /*model*/ None,
                    Some(effort),
                    /*developer_instructions*/ None,
                ),
                None => self.collaboration_mode.clone(),
            }),
            multi_agent_version: Some(self.multi_agent_version),
            multi_agent_mode: super::multi_agents::effective_multi_agent_mode(self)
                .map(|mode| mode.to_persisted_mode()),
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

impl Session {
    fn supports_effort_updates(turn: &TurnContext) -> bool {
        turn.provider.info().is_openai()
            && turn.model_info.use_responses_lite
            && turn.model_info.supports_reasoning_effort_updates
            && !turn.session_source.is_non_root_agent()
            && !matches!(turn.session_source, SessionSource::Internal(_))
    }

    /// A settings update that lands while a turn has not yet prepared a model
    /// request selects that turn's effort, when it keeps the turn's model and
    /// mode. Anything else in the update applies from the next turn.
    pub(crate) async fn select_reasoning_effort_for_unsampled_turn(&self) {
        let turn = {
            let active_turn = self.active_turn.lock().await;
            active_turn
                .as_ref()
                .and_then(|active_turn| active_turn.task.as_ref())
                .filter(|task| task.kind == crate::state::TaskKind::Regular)
                .map(|task| Arc::clone(&task.turn_context))
        };
        let Some(turn) = turn else {
            return;
        };
        let selected = {
            let state = self.state.lock().await;
            let mode = &state.session_configuration.collaboration_mode;
            (mode.mode == turn.collaboration_mode.mode
                && mode.model() == turn.collaboration_mode.model())
            .then(|| mode.reasoning_effort())
        };
        let Some(effort) = selected.filter(|effort| effort != &turn.current_reasoning_effort())
        else {
            return;
        };
        let applies_to_turn = turn.late_reasoning_effort.select(effort.clone());
        tracing::info!(
            target: "codex_task_observation",
            thread_id = %self.thread_id,
            turn_id = %turn.sub_id,
            effort = ?effort,
            applies_to_turn,
            "reasoning effort selected during a turn"
        );
    }

    /// Append rather than rewrite the prefix. A new pin takes its baseline from
    /// the current turn, never from replay/import or replaced history.
    pub(crate) async fn record_reasoning_effort_override(
        &self,
        turn: &TurnContext,
    ) -> CodexResult<()> {
        // From here the turn's requests are built from its effort. Validate the
        // selected value, not just the pinned wire baseline, before persisting it.
        turn.late_reasoning_effort.close();
        let selected = turn.request_reasoning_effort();
        crate::client::validate_request_effort_for_model(&turn.model_info, selected.as_ref())
            .map_err(CodexErr::InvalidRequest)?;
        let Some(selected) = selected.filter(|effort| {
            Self::supports_effort_updates(turn)
                && !matches!(effort, ReasoningEffortConfig::Custom(_))
        }) else {
            self.state.lock().await.reasoning_effort_pin = None;
            return Ok(());
        };
        let (baseline, history_version) = {
            let mut state = self.state.lock().await;
            let history_version = state.history.history_version();
            let baseline = match state.reasoning_effort_pin.as_ref() {
                Some((model, version, baseline, latest))
                    if model == &turn.model_info.slug
                        && *version == history_version
                        && turn.model_info.supported_reasoning_levels.iter()
                            .any(|level| &level.effort == baseline) =>
                {
                    if latest == &selected {
                        return Ok(());
                    }
                    baseline.clone()
                }
                _ => {
                    // The retained active-window suffix can already select
                    // this effort. Never adopt a historical baseline: the new
                    // pin is still derived entirely from the current turn.
                    let latest = state
                        .history
                        .raw_items()
                        .iter()
                        .rev()
                        .take_while(|item| {
                            !matches!(
                                item,
                                ResponseItem::Compaction { .. } | ResponseItem::ContextCompaction { .. }
                            )
                        })
                        .find_map(|item| match item {
                            ResponseItem::ConfigurationUpdate { reasoning } => Some(&reasoning.effort),
                            _ => None,
                        });
                    if latest == Some(&selected) {
                        state.reasoning_effort_pin = Some((
                            turn.model_info.slug.clone(),
                            history_version,
                            selected.clone(),
                            selected,
                        ));
                        return Ok(());
                    }
                    selected.clone()
                }
            };
            (baseline, history_version)
        };
        self.record_conversation_items(
            turn,
            &[ResponseItem::ConfigurationUpdate {
                reasoning: codex_protocol::models::ConfigurationReasoning {
                    effort: selected.clone(),
                },
            }],
        )
        .await?;
        self.state.lock().await.reasoning_effort_pin = Some((
            turn.model_info.slug.clone(),
            history_version,
            baseline,
            selected,
        ));
        Ok(())
    }

    /// Read the sampling baseline without changing the user's selected effort.
    pub(crate) async fn request_reasoning_effort(
        &self,
        turn: &TurnContext,
    ) -> Option<ReasoningEffortConfig> {
        self.pinned_request_reasoning_effort(turn)
            .await
            .or_else(|| turn.request_reasoning_effort())
    }

    async fn pinned_request_reasoning_effort(
        &self,
        turn: &TurnContext,
    ) -> Option<ReasoningEffortConfig> {
        if Self::supports_effort_updates(turn)
            && let state = self.state.lock().await
            && let Some((model, version, baseline, _)) = &state.reasoning_effort_pin
            && model == &turn.model_info.slug
            && *version == state.history.history_version()
            && turn.model_info.supported_reasoning_levels.iter()
                .any(|level| &level.effort == baseline)
        {
            return Some(baseline.clone());
        }
        None
    }

    /// Snapshot (selected effort, request-level effort) once for a compaction
    /// attempt. A regular turn can still receive an effort change before its
    /// first sample, but that must not change an already prepared compaction.
    pub(crate) async fn compaction_reasoning_efforts(
        &self,
        turn: &TurnContext,
    ) -> (Option<ReasoningEffortConfig>, Option<ReasoningEffortConfig>) {
        let selected = turn.request_reasoning_effort();
        // A custom wire effort suppresses positional updates, as sampling does
        // after clearing the pin. Presets can reuse the sampling baseline.
        let request_effort = if matches!(selected.as_ref(), Some(ReasoningEffortConfig::Custom(_))) {
            selected.clone()
        } else {
            self.pinned_request_reasoning_effort(turn)
                .await
                .or_else(|| selected.clone())
        };
        (selected, request_effort)
    }

    /// Compaction can run before sampling records the selected effort
    /// (pre-sampling or manual compaction, or a resumed session whose effort
    /// changed). Return the update sampling would append, so the compaction
    /// samples at the selected effort without rewriting the cached prefix.
    pub(crate) fn compaction_reasoning_effort_update(
        turn: &TurnContext,
        input: &[ResponseItem],
        selected: Option<&ReasoningEffortConfig>,
        request_effort: Option<&ReasoningEffortConfig>,
    ) -> Option<ResponseItem> {
        let selected = selected.filter(|effort| {
            Self::supports_effort_updates(turn)
                && !matches!(effort, ReasoningEffortConfig::Custom(_))
        })?;
        let effective = input
            .iter()
            .rev()
            .find_map(|item| match item {
                ResponseItem::ConfigurationUpdate { reasoning } => Some(&reasoning.effort),
                _ => None,
            })
            .or(request_effort);
        if effective == Some(selected) {
            return None;
        }
        Some(ResponseItem::ConfigurationUpdate {
            reasoning: codex_protocol::models::ConfigurationReasoning {
                effort: selected.clone(),
            },
        })
    }

    /// Don't expand the number of mutated arguments on config. We are in the process of getting rid of it.
    pub(crate) fn build_per_turn_config(
        session_configuration: &SessionConfiguration,
        cwd: AbsolutePathBuf,
    ) -> Arc<Config> {
        Self::build_per_turn_config_with_reuse(session_configuration, cwd, None)
    }

    fn build_per_turn_config_with_reuse(
        session_configuration: &SessionConfiguration,
        cwd: AbsolutePathBuf,
        previous: Option<&(std::sync::Weak<Config>, Arc<Config>)>,
    ) -> Arc<Config> {
        let config = session_configuration.original_config_do_not_use.clone();
        let mut permissions = config.permissions.clone();
        permissions.set_workspace_roots(session_configuration.workspace_roots.clone());
        session_configuration.apply_permission_profile_to_permissions(&mut permissions);
        // Startup already resolved the search preference against managed requirements.
        let matches_projection = |candidate: &Config| {
            Arc::ptr_eq(&candidate.config_layer_stack, &config.config_layer_stack)
                && candidate.cwd == cwd
                && candidate.model.as_deref() == Some(session_configuration.collaboration_mode.model())
                && candidate.workspace_roots == session_configuration.workspace_roots
                && candidate.permissions == permissions
                && candidate.model_reasoning_effort == session_configuration.collaboration_mode.reasoning_effort()
                && candidate.model_reasoning_summary == session_configuration.model_reasoning_summary
                && candidate.service_tier == session_configuration.service_tier
                && candidate.validation_mode == session_configuration.validation_mode
                && candidate.personality == session_configuration.personality
                && candidate.web_search_mode == config.web_search_mode
                && candidate.features == config.features
        };
        if matches_projection(&config) {
            return config;
        }
        if let Some((_, previous)) = previous.filter(|(base, previous)| {
            std::sync::Weak::ptr_eq(base, &Arc::downgrade(&config)) && matches_projection(previous)
        }) {
            return Arc::clone(previous);
        }
        let mut per_turn_config = (*config).clone();
        per_turn_config.cwd = cwd;
        per_turn_config.model = Some(session_configuration.collaboration_mode.model().to_string());
        per_turn_config.workspace_roots = session_configuration.workspace_roots.clone();
        per_turn_config.permissions = permissions;
        per_turn_config.model_reasoning_effort = session_configuration.collaboration_mode.reasoning_effort();
        per_turn_config.model_reasoning_summary = session_configuration.model_reasoning_summary;
        per_turn_config.service_tier = session_configuration.service_tier.clone();
        per_turn_config.validation_mode = session_configuration.validation_mode;
        per_turn_config.personality = session_configuration.personality;
        Arc::new(per_turn_config)
    }

    pub(crate) fn build_effective_session_config(
        session_configuration: &SessionConfiguration,
    ) -> Config {
        let mut config = (*Self::build_per_turn_config(
            session_configuration,
            session_configuration.cwd().clone(),
        ))
        .clone();
        config.permissions.approval_policy = session_configuration.approval_policy.clone();
        config.workspace_roots = session_configuration.workspace_roots.clone();
        config
            .permissions
            .set_workspace_roots(session_configuration.workspace_roots.clone());
        config
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn make_turn_context(
        thread_id: ThreadId,
        session_id: SessionId,
        auth_manager: Option<Arc<AuthManager>>,
        session_telemetry: &SessionTelemetry,
        provider: ModelProviderInfo,
        session_configuration: &SessionConfiguration,
        multi_agent_version: MultiAgentVersion,
        per_turn_config: Arc<Config>,
        model_info: ModelInfo,
        available_models: Arc<Vec<ModelPreset>>,
        environments: TurnEnvironmentSnapshot,
        git_metadata_source: Option<GitWorkspaceMetadataSource>,
        sub_id: String,
        skills_snapshot: HostSkillsSnapshot,
    ) -> TurnContext {
        let configured_reasoning_effort =
            session_configuration.collaboration_mode.reasoning_effort();
        let reasoning_effort = configured_reasoning_effort.clone();
        let reasoning_summary = session_configuration
            .model_reasoning_summary
            .unwrap_or(model_info.default_reasoning_summary);
        let session_telemetry = session_telemetry.clone().with_model(
            session_configuration.collaboration_mode.model(),
            model_info.slug.as_str(),
        );
        let session_source = session_configuration.session_source.clone();
        let auth_manager_for_context = auth_manager.clone();
        let provider_for_context = create_model_provider(provider, auth_manager);
        let session_telemetry_for_context = session_telemetry;
        let resolved_service_tier = get_service_tier(
            per_turn_config.service_tier.clone(),
            per_turn_config.features.enabled(Feature::FastMode),
            &model_info,
        );
        let mut per_turn_config = per_turn_config;
        // The config is usually shared with the cross-turn cache; an
        // unconditional write would clone it and defeat that reuse.
        if per_turn_config.service_tier != resolved_service_tier {
            Arc::make_mut(&mut per_turn_config).service_tier = resolved_service_tier;
        }
        let turn_metadata_state = Arc::new(TurnMetadataState::new_with_git_metadata_source(
            session_id.to_string(),
            thread_id.to_string(),
            session_configuration.forked_from_thread_id,
            session_configuration.parent_thread_id,
            &session_configuration.session_source,
            session_configuration.thread_source.clone(),
            sub_id.clone(),
            &session_configuration.permission_profile(),
            session_configuration.windows_sandbox_level,
            false,
            git_metadata_source,
        ));
        let (current_date, timezone) = local_time_context();
        let extension_data = Arc::new(codex_extension_api::ExtensionData::new(sub_id.clone()));
        extension_data.insert(skills_snapshot.clone());
        let base_instructions = Arc::new(BaseInstructions {
            text: model_info.base_instructions.clone(),
        });
        let effective_workspace_roots = per_turn_config.effective_workspace_roots().into();
        let validation_root_turn = session_configuration
            .validation_root_turn
            .clone()
            .unwrap_or_else(|| (thread_id.to_string(), sub_id.clone()));
        TurnContext {
            hook_context_budget: Default::default(),
            sub_id,
            trace_id: current_span_trace_id(),
            config: per_turn_config,
            effective_workspace_roots,
            model_filesystem_context: OnceLock::new(),
            base_instructions,
            auth_manager: auth_manager_for_context,
            model_info,
            code_mode_available: true,
            session_telemetry: session_telemetry_for_context,
            provider: provider_for_context,
            configured_reasoning_effort,
            reasoning_effort,
            late_reasoning_effort: Default::default(),
            reasoning_summary,
            session_source,
            history_mode: session_configuration.history_mode,
            parent_thread_id: session_configuration.parent_thread_id,
            originator: session_configuration.originator.clone(),
            environments,
            current_date: Some(current_date),
            timezone: Some(timezone),
            app_server_client_name: session_configuration.app_server_client_name.clone(),
            developer_instructions: session_configuration.developer_instructions.clone(),
            collaboration_mode: session_configuration.collaboration_mode.clone(),
            multi_agent_version,
            validation_mode: session_configuration.validation_mode,
            validation_root_turn,
            personality: session_configuration.personality,
            approval_policy: session_configuration.approval_policy.clone(),
            permission_profile: session_configuration.permission_profile(),
            windows_sandbox_level: session_configuration.windows_sandbox_level,
            available_models,
            final_output_json_schema: None,
            dynamic_tools: session_configuration.dynamic_tools.clone(),
            workspace_execution_coordinator: Arc::default(),
            deferred_tool_activations: Arc::new(std::sync::RwLock::new(
                DeferredToolActivationState::default(),
            )),
            turn_metadata_state,
            extension_data,
            pending_post_tool_contexts: Arc::new(Mutex::new(HashMap::new())),
            turn_skills: TurnSkillsContext::new(skills_snapshot),
            turn_timing_state: Arc::new(TurnTimingState::default()),
            tool_call_acceptance: Arc::new(crate::state::ToolCallAcceptanceGate::default()),
            full_suite_budget: Arc::default(),
            durable_history_completed_commits: Arc::new(Mutex::new(HashSet::new())),
            terminal_error: Arc::new(Mutex::new(None)),
            post_tool_stop_reason: Arc::new(OnceLock::new()),
            agent_task_binding: Arc::new(OnceLock::new()),
            server_model_warning_emitted: AtomicBool::new(false),
            model_verification_emitted: AtomicBool::new(false),
            service_tier_warning: Arc::default(),
            dispatched_tool_names: Arc::new(std::sync::Mutex::new(Vec::new())),
            dispatched_mcp_servers: Arc::default(),
            cancellation_cause: Arc::new(OnceLock::new()),
            runtime_identity_cache: Default::default(),
        }
    }


    pub(crate) async fn apply_turn_settings(
        &self,
        sub_id: &str,
        updates: &SessionSettingsUpdate,
    ) -> CodexResult<SessionConfiguration> {
        if updates.is_empty() {
            return Ok(self.state.lock().await.session_configuration.clone());
        }
        match self
            .update_settings_and_get(updates, /*serialize_turn*/ true)
            .await
        {
            Ok(configuration) => Ok(configuration),
            Err(err) => {
                let message = match err {
                    codex_config::ConstraintError::UpdateRejected { reason } => {
                        format!("managed network policy update failed: {reason}")
                    }
                    err => err.to_string(),
                };
                self.send_event_raw(Event {
                    id: sub_id.to_string(),
                    msg: EventMsg::Error(ErrorEvent {
                        message: message.clone(),
                        codex_error_info: Some(CodexErrorInfo::BadRequest),
                    }),
                })
                .await;
                Err(CodexErr::InvalidRequest(message))
            }
        }
    }

    /// Context for a regular turn start, retaining the exact root budget when
    /// already in the same scope. A different scope needs selected startup
    /// input and is resolved at task installation, not here.
    pub(crate) async fn new_turn_from_configuration(
        &self,
        sub_id: String,
        session_configuration: SessionConfiguration,
        final_output_json_schema: Option<Option<Arc<PreparedOutputSchema>>>,
    ) -> Arc<TurnContext> {
        self.new_turn_context_from_configuration(
            sub_id,
            session_configuration,
            final_output_json_schema,
            TurnMultiAgentRuntime::ResolveAndStore,
            /*admitted_turn_start*/ true,
        )
        .await
    }

    async fn new_startup_prewarm_turn_from_configuration(
        &self,
        sub_id: String,
        session_configuration: SessionConfiguration,
    ) -> Arc<TurnContext> {
        self.new_turn_context_from_configuration(
            sub_id,
            session_configuration,
            /*final_output_json_schema*/ None,
            TurnMultiAgentRuntime::Preview,
            /*admitted_turn_start*/ false,
        )
        .await
    }

    #[instrument(name = "turn_context.build", level = "trace", skip_all)]
    async fn new_turn_context_from_configuration(
        &self,
        sub_id: String,
        session_configuration: SessionConfiguration,
        final_output_json_schema: Option<Option<Arc<PreparedOutputSchema>>>,
        multi_agent_runtime: TurnMultiAgentRuntime,
        admitted_turn_start: bool,
    ) -> Arc<TurnContext> {
        // Preview exists only to prepare the startup router/transport. Its
        // metadata state is discarded; the admitted turn owns fresh enrichment.
        let enrich_git_metadata = matches!(&multi_agent_runtime, TurnMultiAgentRuntime::ResolveAndStore);
        // A reattached child already in the current scope uses the root's
        // exact budget even if it has a fresh control handle.
        let root_validation = if admitted_turn_start
            && session_configuration.session_source.is_non_root_agent()
            && let Some(captured) = session_configuration.validation_root_turn.as_ref()
        {
            self.services
                .agent_control
                .current_root_validation_context(captured)
                .await
                .filter(|current| &current.scope == captured)
        } else {
            None
        };
        let turn_environments = self.services.turn_environments.snapshot().await;
        let git_metadata_source = self
            .services
            .git_workspace
            .snapshot(&turn_environments)
            .await
            .primary_local_metadata_source();
        let primary_turn_environment = turn_environments.primary().cloned();
        // TODO(anp): Migrate per-turn config and legacy TurnContext cwd consumers to PathUri so
        // a foreign primary environment does not fall back to the session's host cwd.
        let cwd = primary_turn_environment
            .as_ref()
            .and_then(|turn_environment| turn_environment.cwd().to_abs_path().ok())
            .unwrap_or_else(|| session_configuration.cwd().clone());
        let previous_config = self.turn_config_cache.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let per_turn_config = Self::build_per_turn_config_with_reuse(
            &session_configuration, cwd.clone(), previous_config.as_ref(),
        );
        drop(previous_config);
        // Keep the plugin/skill dependency chain independent of the catalog,
        // but resolve model metadata and picker entries from one catalog snapshot.
        let models_config = per_turn_config.to_models_manager_config();
        let (selection, skills_snapshot) = tokio::join!(
            self.services.models_manager.get_model_info_and_available_models(
                session_configuration.collaboration_mode.model(),
                &models_config,
                RefreshStrategy::Offline,
                per_turn_config.http_client_factory(),
            ),
            async {
                let plugins_input = per_turn_config.plugins_config_input();
                let plugin_outcome = self.services.plugins_manager
                    .plugins_for_config(&plugins_input).await;
                let effective_skill_roots = plugin_outcome.effective_plugin_skill_roots();
                let plugin_skill_snapshots = self.services.plugins_manager
                    .plugin_skill_snapshots_for_config(&plugins_input);
                let skills_input = skills_load_input_from_config(&per_turn_config, effective_skill_roots)
                    .with_plugin_skill_snapshots(plugin_skill_snapshots);
                // Repository skills come from the primary environment; discover and read
                // them under the authority this turn's TurnContext will enforce there.
                // The walk starts at the host-native `cwd` above, so a foreign primary
                // (whose cwd fell back to the session cwd) contributes no repository
                // filesystem rather than being paired with an unrelated host path.
                let fs = turn_environments.primary_host_path_filesystem();
                let repository_sandbox = fs
                    .as_ref()
                    .and(primary_turn_environment.as_ref())
                    .map(|environment| {
                        TurnContext::file_system_sandbox_context_for_profile(
                            &session_configuration.permission_profile(),
                            /*additional_permissions*/ None,
                            environment.cwd(),
                            &per_turn_config.effective_workspace_roots(),
                            session_configuration.windows_sandbox_level,
                            per_turn_config.permissions.windows_sandbox_private_desktop,
                        )
                    });
                self.services
                    .skills_service
                    .snapshot_for_config(&skills_input, fs, repository_sandbox.as_ref())
                    .await
            },
        );
        if let Some(error) = selection.refresh_error {
            tracing::warn!(%error, "model refresh failed; using the current scoped turn catalog");
        }
        let model_info = selection.model_info;
        let available_models = selection.available_models;
        self.services
            .thread_extension_data
            .insert(model_info.clone());

        let multi_agent_version = match multi_agent_runtime {
            TurnMultiAgentRuntime::ResolveAndStore => {
                self.resolve_multi_agent_version_for_model(&model_info, &per_turn_config)
            }
            TurnMultiAgentRuntime::Preview => self
                .multi_agent_version()
                .or(model_info.multi_agent_version)
                .unwrap_or_else(|| per_turn_config.multi_agent_version_from_features())
                .runtime_version(),
        };
        let resolved_service_tier = get_service_tier(
            per_turn_config.service_tier.clone(),
            per_turn_config.features.enabled(Feature::FastMode),
            &model_info,
        );
        let mut per_turn_config = per_turn_config;
        if per_turn_config.service_tier != resolved_service_tier {
            Arc::make_mut(&mut per_turn_config).service_tier = resolved_service_tier;
        }
        let per_turn_config = {
            let mut cached = self
                .turn_config_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match cached.as_ref() {
                Some((base, previous))
                    if std::sync::Weak::ptr_eq(base, &Arc::downgrade(&session_configuration.original_config_do_not_use))
                        && same_turn_config_projection(previous.as_ref(), per_turn_config.as_ref()) =>
                {
                    Arc::clone(previous)
                }
                _ => {
                    *cached = Some((
                        Arc::downgrade(&session_configuration.original_config_do_not_use),
                        Arc::clone(&per_turn_config),
                    ));
                    per_turn_config
                }
            }
        };
        let mut turn_context: TurnContext = Self::make_turn_context(
            self.thread_id(),
            self.session_id(),
            Some(Arc::clone(&self.services.auth_manager)),
            &self.services.session_telemetry,
            session_configuration.provider.clone(),
            &session_configuration,
            multi_agent_version,
            per_turn_config,
            model_info,
            available_models,
            turn_environments,
            git_metadata_source,
            sub_id,
            skills_snapshot,
        );
        if let Some(final_schema) = final_output_json_schema {
            turn_context.final_output_json_schema = final_schema;
        }
        turn_context.code_mode_available = self.services.code_mode_service.is_available();
        turn_context.full_suite_budget = self.services.agent_control.task_coordinator()
            .validation_budget_for_turn(
                &turn_context.validation_root_turn,
            );
        if let Some(inherited) = self.services.agent_control.inherited_validation_context.as_ref()
            && inherited.scope == turn_context.validation_root_turn
        {
            turn_context.full_suite_budget = Arc::clone(&inherited.budget);
        }
        if let Some(current) = root_validation {
            turn_context.full_suite_budget = current.budget;
        }
        turn_context.full_suite_budget
            .restore_policy_attempts(&session_configuration.validation_attempts);
        if !turn_context.config.ephemeral {
            turn_context.turn_timing_state.bind_detail_archive(
                &turn_context.config.codex_home, &self.thread_id.to_string(), &turn_context.sub_id,
            );
        }
        turn_context
            .turn_timing_state
            .bind_live_phase_events(turn_context.sub_id.clone(), self.tx_event.clone());
        let turn_context = Arc::new(turn_context);
        if enrich_git_metadata && turn_context
            .environments
            .single_local_environment_cwd()
            .is_some()
        {
            turn_context.turn_metadata_state.spawn_git_enrichment_task();
        }
        turn_context
    }

    /// Resolve a different scope from the authenticated origin selected for this
    /// reservation. Do not carry old attempts into the new root budget, or
    /// publish anything to the session while startup is still taskless.
    pub(crate) async fn rebind_selected_start_validation(
        &self,
        context: &mut Arc<TurnContext>,
        origin: Option<&(String, String)>,
    ) -> CodexResult<bool> {
        let Some(origin) = origin.filter(|origin| *origin != &context.validation_root_turn) else {
            return Ok(false);
        };
        let Some(current) = self
            .services
            .agent_control
            .current_root_validation_context(&context.validation_root_turn)
            .await
            .filter(|current| &current.scope == origin)
        else {
            return Ok(false);
        };
        let context = Arc::get_mut(context).ok_or_else(|| {
            CodexErr::Fatal("regular turn context was shared before task installation".into())
        })?;
        context.validation_root_turn = current.scope;
        context.validation_mode = current.mode;
        context.full_suite_budget = current.budget;
        Arc::make_mut(&mut context.config).validation_mode = current.mode;
        context.runtime_identity_cache = Default::default();
        Ok(true)
    }

    /// Acquire the last lock in startup order. Dropping the returned commit
    /// without applying it leaves session validation unchanged.
    pub(crate) async fn lock_turn_start_validation(&self) -> impl FnOnce(&TurnContext) + '_ {
        let mut state = self.state.lock().await;
        move |context| {
            let config = &mut state.session_configuration;
            config.validation_root_turn = Some(context.validation_root_turn.clone());
            if context.session_source.is_non_root_agent() {
                config.validation_mode = context.validation_mode;
            }
            config.validation_attempts.clear();
        }
    }

    pub(crate) async fn maybe_emit_service_tier_warning(
        &self,
        tc: &TurnContext,
        configured_service_tier: Option<&str>,
    ) {
        let warning = unsupported_service_tier_warning(
            configured_service_tier,
            tc.config.features.enabled(Feature::FastMode),
            &tc.model_info,
        );
        {
            let mut previous = tc
                .service_tier_warning
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *previous == warning {
                return;
            }
            *previous = warning.clone();
        }
        // Never hold the deduplication lock while publishing or persisting.
        if let Some(message) = warning {
            self.send_event(tc, EventMsg::Warning(WarningEvent { message }))
                .await;
        }
    }

    pub(crate) async fn maybe_emit_model_warnings_for_turn(&self, tc: &TurnContext) {
        // Turn config has already been filtered. Inspect the live requested
        // preference instead, just as the sampling boundary does.
        let service_tier = self.configured_service_tier().await;
        self.maybe_emit_service_tier_warning(tc, service_tier.as_deref())
            .await;

        if tc.model_info.used_fallback_model_metadata {
            self.send_event(
                tc,
                EventMsg::Warning(WarningEvent {
                    message: format!(
                        "Model metadata for `{}` not found. Defaulting to fallback metadata; this can degrade performance and cause issues.",
                        tc.model_info.slug
                    ),
                }),
            )
            .await;
        }

        if !tc.code_mode_available
            && matches!(
                crate::tools::requested_tool_mode(tc),
                ToolMode::CodeMode | ToolMode::CodeModeOnly
            )
            && let Some(message) = self
                .services
                .code_mode_service
                .take_unavailable_warning(crate::tools::effective_tool_mode(tc))
        {
            self.send_event(tc, EventMsg::Warning(WarningEvent { message }))
                .await;
        }

        if let Some(message) =
            unsupported_code_mode_warning(&tc.model_info, tc.config.features.get())
        {
            self.send_event(tc, EventMsg::Warning(WarningEvent { message }))
                .await;
        }
    }

    pub(crate) async fn new_default_turn(&self) -> Arc<TurnContext> {
        self.new_default_turn_with_sub_id(self.next_internal_sub_id())
            .await
    }

    pub(crate) async fn new_default_turn_with_sub_id(&self, sub_id: String) -> Arc<TurnContext> {
        let session_configuration = self.default_turn_configuration().await;
        self.new_turn_context_from_configuration(
            sub_id,
            session_configuration,
            /*final_output_json_schema*/ None,
            TurnMultiAgentRuntime::ResolveAndStore,
            /*admitted_turn_start*/ false,
        )
        .await
    }

    /// Default-settings context for an admitted regular turn start, such as a
    /// mailbox or idle-work wake.
    pub(crate) async fn new_default_admitted_turn_with_sub_id(
        &self,
        sub_id: String,
    ) -> Arc<TurnContext> {
        let session_configuration = self.default_turn_configuration().await;
        self.new_turn_from_configuration(
            sub_id,
            session_configuration,
            /*final_output_json_schema*/ None,
        )
        .await
    }

    pub(crate) async fn new_startup_prewarm_turn_with_sub_id(
        &self,
        sub_id: String,
    ) -> Arc<TurnContext> {
        let session_configuration = self.default_turn_configuration().await;
        self.new_startup_prewarm_turn_from_configuration(sub_id, session_configuration)
            .await
    }

    async fn default_turn_configuration(&self) -> SessionConfiguration {
        let state = self.state.lock().await;
        state.session_configuration.clone()
    }
}
