use crate::SkillsService;
mod fork_history;
mod removal;
use crate::agent::AgentControl;
use crate::agent::AgentRegistry;
use crate::agent::control::AgentExecutionGuard;
use crate::attestation::AttestationProvider;
use crate::codex_thread::CodexThread;
use crate::codex_thread::StoppedThreadRetirement;
use crate::config::Config;
use crate::config::PermissionProfileSnapshot;
use crate::config::ThreadStoreConfig;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::environment_selection::default_thread_environment_selections;
use crate::mcp::McpManager;
use crate::session::Codex;
use crate::session::CodexSpawnArgs;
use crate::session::CodexSpawnOk;
use crate::session::INITIAL_SUBMIT_ID;
use crate::session::resolve_multi_agent_version;
use crate::session::session::SessionSettingsUpdate;
use crate::tasks::InterruptedTurnHistoryMarker;
use crate::windows_sandbox::WindowsSandboxLevelExt;
use codex_agent_graph_store::AgentGraphStore;
use codex_agent_graph_store::LocalAgentGraphStore;
use codex_analytics::AnalyticsEventsClient;
use codex_code_mode::CodeModeSessionProvider;
use codex_code_mode::DisabledCodeModeSessionProvider;
use codex_code_mode::ProcessOwnedCodeModeSessionProvider;
use codex_config::types::WindowsSandboxModeToml;
use codex_core_plugins::PluginsManager;
use codex_exec_server::EnvironmentManager;
use codex_extension_api::ExtensionDataInit;
use codex_extension_api::ExtensionRegistry;
use codex_extension_api::LoadedUserInstructions;
use codex_extension_api::UserInstructionsProvider;
use codex_features::Feature;
use codex_login::AuthManager;
use codex_login::default_client::CODEX_INTERNAL_ORIGINATOR_OVERRIDE_ENV_VAR;
use codex_login::default_client::originator;
use codex_model_provider::create_model_provider;
use codex_model_provider_info::ModelProviderInfo;
use codex_models_manager::manager::SharedModelsManager;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::config_types::WindowsSandboxLevel;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::openai_models::ModelsResponse;
use codex_protocol::persisted_thread_settings::PersistedThreadSettings;
use codex_protocol::persisted_thread_settings::PersistedThreadSettingsOverrideMask;
use codex_protocol::persisted_thread_settings::reduce_persisted_thread_settings;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::DiagnosticOrigins;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::InitialHistory;
use codex_protocol::protocol::McpServerRefreshConfig;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ResumedHistory;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::SessionConfiguredEvent;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::protocol::TurnEnvironmentSelection;
use codex_protocol::protocol::W3cTraceContext;
use codex_rollout::state_integration::StateDbHandle;
use codex_thread_store::DeleteThreadParams;
use codex_thread_store::InMemoryThreadStore;
use codex_thread_store::LocalThreadStore;
use codex_thread_store::LocalThreadStoreConfig;
use codex_thread_store::ReadThreadByRolloutPathParams;
use codex_thread_store::ReadThreadParams;
use codex_thread_store::StoredThread;
use codex_thread_store::ThreadMetadataPatch;
use codex_thread_store::ThreadStore;
use codex_thread_store::ThreadStoreError;
use codex_thread_store::UpdateThreadMetadataParams;
use codex_utils_absolute_path::AbsolutePathBuf;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::TryLockError;
use std::sync::Weak;
use std::sync::mpsc;
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::OwnedMutexGuard;
use tokio::sync::RwLock;
use tokio::sync::broadcast;
use tracing::instrument;
use tracing::warn;

use fork_history::fork_history_from_snapshot;
pub use fork_history::ForkSnapshot;
pub use fork_history::interrupted_fork_history_for_display;
pub(crate) use fork_history::resumed_rollout_unfinished_turn;

const THREAD_CREATED_CHANNEL_CAPACITY: usize = 1024;
const THREAD_REGISTRY_RECLAIM_BATCH: usize = 16;
const RESUMED_THREAD_ROLLBACK_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(serde::Serialize, serde::Deserialize)]
struct InheritedInstructionSnapshot {
    version: u8,
    source_parent_thread_id: ThreadId,
    instructions: Option<InheritedInstructionBody>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct InheritedInstructionBody {
    source: AbsolutePathBuf,
    text: String,
    sha256: String,
}

pub(crate) fn capture_inherited_user_instructions(
    parent: ThreadId,
    instructions: Option<codex_extension_api::UserInstructions>,
) -> CodexResult<String> {
    let snapshot = InheritedInstructionSnapshot {
        version: 1,
        source_parent_thread_id: parent,
        instructions: instructions.map(|instructions| {
            let digest = <sha2::Sha256 as sha2::Digest>::digest(instructions.text.as_bytes());
            InheritedInstructionBody {
                source: instructions.source,
                text: instructions.text,
                sha256: hex::encode(digest),
            }
        }),
    };
    serde_json::to_string(&snapshot).map_err(|error| CodexErr::Fatal(format!(
        "failed to retain inherited instruction snapshot: {error}"
    )))
}

fn restore_inherited_user_instructions(
    snapshot: &str,
) -> CodexResult<Option<codex_extension_api::UserInstructions>> {
    let snapshot: InheritedInstructionSnapshot = serde_json::from_str(snapshot)
        .map_err(|error| CodexErr::InvalidRequest(format!(
            "child instruction recovery is blocked: invalid inherited snapshot ({error})"
        )))?;
    if snapshot.version != 1 {
        return Err(CodexErr::InvalidRequest(
            "child instruction recovery is blocked: unsupported inherited snapshot version".to_string(),
        ));
    }
    snapshot.instructions.map(|body| {
        let digest = <sha2::Sha256 as sha2::Digest>::digest(body.text.as_bytes());
        if body.sha256 != hex::encode(digest) {
            return Err(CodexErr::InvalidRequest(
                "child instruction recovery is blocked: inherited snapshot digest mismatch".to_string(),
            ));
        }
        Ok(codex_extension_api::UserInstructions { text: body.text, source: body.source })
    }).transpose()
}

/// Represents a newly created Codex thread (formerly called a conversation), including the first event
/// (which is [`EventMsg::SessionConfigured`]).
pub struct NewThread {
    pub thread_id: ThreadId,
    pub thread: Arc<CodexThread>,
    pub session_configured: SessionConfiguredEvent,
    /// True when a resume found this exact thread already loaded and running.
    /// Callers must not roll back an instance they did not create.
    pub was_already_running: bool,
}

/// Inputs outside rollout history used while reconstructing persistent settings.
///
/// `fallback` may contain SQLite/store metadata and only fills fields for which
/// the exact rollout prefix has no evidence. `explicit_overrides` removes
/// reconstructed fields already supplied by the caller's loaded `Config`.
#[derive(Clone, Debug, Default)]
pub struct ThreadSettingsReconstruction {
    pub fallback: PersistedThreadSettings,
    pub explicit_overrides: PersistedThreadSettingsOverrideMask,
    /// Exact reduction already computed by a caller that needed the same settings to load config.
    pub precomputed: Option<PersistedThreadSettings>,
}

fn resolve_persisted_thread_settings(
    history: &InitialHistory,
    reconstruction: &mut ThreadSettingsReconstruction,
) -> PersistedThreadSettings {
    reconstruction.precomputed.take().unwrap_or_else(|| {
        reduce_persisted_thread_settings(
            history.get_rollout_items(),
            std::mem::take(&mut reconstruction.fallback),
        )
    })
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ThreadShutdownReport {
    pub completed: Vec<ThreadId>,
    pub submit_failed: Vec<ThreadId>,
    pub timed_out: Vec<ThreadId>,
    pub failures: Vec<(ThreadId, String)>,
}

enum ShutdownOutcome {
    Complete,
    SubmitFailed(String),
    TimedOut,
}

/// [`ThreadManager`] is responsible for creating threads and maintaining
/// them in memory.
pub struct ThreadManager {
    state: Arc<ThreadManagerState>,
}

pub(crate) struct ThreadRegistryLease {
    // Unlock before releasing the entry reference.
    _guard: OwnedMutexGuard<()>,
    entry: Arc<ThreadRegistryLeaseEntry>,
}

pub(crate) trait V2ResidencyOwner: Send + Sync {
    fn retire_resident_generation(&self, thread_id: ThreadId, expected: &Arc<CodexThread>);
}

/// Keeps this ID's publication fence alive for a charged residency generation.
#[derive(Clone)]
pub(crate) struct V2ResidencyRegistration {
    _entry: Arc<ThreadRegistryLeaseEntry>,
}

impl ThreadRegistryLease {
    pub(crate) fn register_v2_residency_owner(
        &self,
        owner: Weak<dyn V2ResidencyOwner>,
    ) -> V2ResidencyRegistration {
        let mut owners = self
            .entry
            .v2_residency_owners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        owners.retain(|owner| owner.strong_count() != 0);
        if !owners.iter().any(|current| current.ptr_eq(&owner)) {
            owners.push(owner);
        }
        V2ResidencyRegistration {
            _entry: Arc::clone(&self.entry),
        }
    }

    fn retire_v2_residency(&self, expected: &Arc<CodexThread>) {
        let mut owners = self
            .entry
            .v2_residency_owners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        owners.retain(|owner| {
            let Some(owner) = owner.upgrade() else {
                return false;
            };
            owner.retire_resident_generation(self.entry.thread_id, expected);
            true
        });
    }
}

struct ThreadRegistryLeaseEntry {
    thread_id: ThreadId,
    lock: Arc<AsyncMutex<()>>,
    registry: Weak<ThreadRegistryLeases>,
    v2_residency_owners: std::sync::Mutex<Vec<Weak<dyn V2ResidencyOwner>>>,
}

impl Drop for ThreadRegistryLeaseEntry {
    fn drop(&mut self) {
        let Some(registry) = self.registry.upgrade() else {
            return;
        };
        match registry.map.try_lock() {
            Ok(mut map) => map.remove_if_idle(self.thread_id),
            Err(TryLockError::Poisoned(error)) => {
                error.into_inner().remove_if_idle(self.thread_id);
            }
            Err(TryLockError::WouldBlock) => {
                // A lease may be dropped on a native worker or during cancellation.
                // Hand off reclamation rather than waiting for the registry lock.
                let _ = registry.deferred_removals.send(self.thread_id);
            }
        }
    }
}

struct ThreadRegistryLeaseMap {
    entries: HashMap<ThreadId, Weak<ThreadRegistryLeaseEntry>>,
    deferred_removals: mpsc::Receiver<ThreadId>,
}

impl ThreadRegistryLeaseMap {
    fn remove_if_idle(&mut self, thread_id: ThreadId) {
        // An acquisition may have installed a replacement since the old entry
        // expired. Never remove an entry that still has a holder or waiter.
        if self
            .entries
            .get(&thread_id)
            .is_some_and(|entry| entry.strong_count() == 0)
        {
            self.entries.remove(&thread_id);
        }
    }
}

struct ThreadRegistryLeases {
    map: Mutex<ThreadRegistryLeaseMap>,
    deferred_removals: mpsc::Sender<ThreadId>,
}

impl Default for ThreadRegistryLeases {
    fn default() -> Self {
        let (sender, receiver) = mpsc::channel();
        Self {
            map: Mutex::new(ThreadRegistryLeaseMap {
                entries: HashMap::new(),
                deferred_removals: receiver,
            }),
            deferred_removals: sender,
        }
    }
}

impl ThreadRegistryLeases {
    fn entry(self: &Arc<Self>, thread_id: ThreadId) -> Arc<ThreadRegistryLeaseEntry> {
        let mut map = self.map.lock().unwrap_or_else(PoisonError::into_inner);
        for _ in 0..THREAD_REGISTRY_RECLAIM_BATCH {
            let Ok(expired_id) = map.deferred_removals.try_recv() else {
                break;
            };
            map.remove_if_idle(expired_id);
        }
        let slot = map.entries.entry(thread_id).or_default();
        if let Some(entry) = slot.upgrade() {
            return entry;
        }
        let entry = Arc::new(ThreadRegistryLeaseEntry {
            thread_id,
            lock: Arc::new(AsyncMutex::new(())),
            registry: Arc::downgrade(self),
            v2_residency_owners: Default::default(),
        });
        *slot = Arc::downgrade(&entry);
        entry
    }
}

/// Keeps the exact notified thread instance loaded while a consumer registers it.
pub struct ThreadCreatedThreadGuard {
    thread_id: ThreadId,
    thread: Arc<CodexThread>,
    _thread_registry_lease: ThreadRegistryLease,
}

impl ThreadCreatedThreadGuard {
    pub fn thread_id(&self) -> ThreadId {
        self.thread_id
    }

    pub fn thread(&self) -> &Arc<CodexThread> {
        &self.thread
    }
}

pub struct StartThreadOptions {
    pub config: Config,
    pub allow_provider_model_fallback: bool,
    pub initial_history: InitialHistory,
    pub history_mode: Option<ThreadHistoryMode>,
    pub session_source: Option<SessionSource>,
    pub thread_source: Option<ThreadSource>,
    pub dynamic_tools: Vec<codex_protocol::dynamic_tools::DynamicToolSpec>,
    pub metrics_service_name: Option<String>,
    pub parent_trace: Option<W3cTraceContext>,
    pub environments: Vec<TurnEnvironmentSelection>,
    pub thread_extension_init: ExtensionDataInit,
    pub supports_openai_form_elicitation: bool,
}

impl StartThreadOptions {
    pub fn with_dynamic_tools(
        mut self,
        dynamic_tools: Vec<codex_protocol::dynamic_tools::DynamicToolSpec>,
    ) -> Self {
        self.dynamic_tools = dynamic_tools;
        self
    }
}

fn originator_from_service_name(service_name: Option<&str>) -> Option<String> {
    let service_name = service_name?.trim();
    for originator in ["codex_work_desktop", "codex_work_web", "codex_work_mobile"] {
        if service_name.eq_ignore_ascii_case(originator) {
            return Some(originator.to_string());
        }
    }
    None
}

fn effective_originator_value(
    metrics_service_name: Option<&str>,
    env_originator: Option<String>,
    persisted_originator: Option<String>,
    inherited_originator: Option<String>,
    default_originator: String,
) -> String {
    originator_from_service_name(metrics_service_name)
        .or(persisted_originator)
        .or(inherited_originator)
        .or(env_originator)
        .unwrap_or(default_originator)
}

struct ResumedRuntimeSetup {
    settings: PersistedThreadSettings,
    explicit_overrides: PersistedThreadSettingsOverrideMask,
    recover_descendants: bool,
}

pub(crate) struct ResumeThreadWithHistoryOptions {
    pub(crate) config: Config,
    pub(crate) initial_history: InitialHistory,
    pub(crate) agent_control: AgentControl,
    pub(crate) session_source: SessionSource,
    pub(crate) parent_thread_id: Option<ThreadId>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ThreadRemovalPhase {
    Preparing,
    Committed,
}

struct LoadedSpawnGraph {
    revision: u64,
    registries: HashMap<usize, Weak<AgentRegistry>>,
    parents: HashMap<ThreadId, ThreadId>,
    children: HashMap<ThreadId, Vec<ThreadId>>,
}

/// Shared, `Arc`-owned state for [`ThreadManager`]. This `Arc` is required to have a single
/// `Arc` reference that can be downgraded to by `AgentControl` while preventing every single
/// function to require an `Arc<&Self>`.
pub(crate) struct ThreadManagerState {
    threads: Arc<RwLock<HashMap<ThreadId, Arc<CodexThread>>>>,
    pub(crate) spawn_graph_revision: Arc<std::sync::atomic::AtomicU64>,
    loaded_spawn_graph: std::sync::Mutex<Option<Arc<LoadedSpawnGraph>>>,
    pub(crate) model_http_clients: Arc<crate::client::SharedModelHttpClients>,
    root_service_tiers: std::sync::Mutex<
        HashMap<codex_protocol::SessionId, std::sync::Weak<arc_swap::ArcSwapOption<String>>>,
    >,
    thread_registry_leases: Arc<ThreadRegistryLeases>,
    resume_leases: Arc<ThreadRegistryLeases>,
    removing_threads: Arc<std::sync::Mutex<HashMap<ThreadId, ThreadRemovalPhase>>>,
    thread_created_tx: broadcast::Sender<ThreadId>,
    thread_created_instances: std::sync::Mutex<HashMap<ThreadId, std::sync::Weak<CodexThread>>>,
    auth_manager: Arc<AuthManager>,
    models_manager: SharedModelsManager,
    models_manager_provider_id: String,
    models_manager_provider: ModelProviderInfo,
    startup_model_catalog: Option<ModelsResponse>,
    startup_model_catalog_path: Option<String>,
    environment_manager: Arc<EnvironmentManager>,
    skills_service: Arc<SkillsService>,
    plugins_manager: Arc<PluginsManager>,
    mcp_manager: Arc<McpManager>,
    code_mode_session_provider: Arc<dyn CodeModeSessionProvider>,
    extensions: Arc<ExtensionRegistry<Config>>,
    user_instructions_provider: Arc<dyn UserInstructionsProvider>,
    thread_store: Arc<dyn ThreadStore>,
    agent_graph_store: Option<Arc<dyn AgentGraphStore>>,
    attestation_provider: Option<Arc<dyn AttestationProvider>>,
    session_source: SessionSource,
    installation_id: String,
    analytics_events_client: Option<AnalyticsEventsClient>,
}

pub fn build_models_manager(
    config: &Config,
    auth_manager: Arc<AuthManager>,
) -> SharedModelsManager {
    let provider = create_model_provider(config.model_provider.clone(), Some(auth_manager));
    provider.models_manager(
        &config.model_provider_id,
        config.codex_home.to_path_buf(),
        config.model_catalog.clone(),
    )
}

fn models_manager_for_config(
    shared_models_manager: &SharedModelsManager,
    shared_provider_id: &str,
    shared_provider: &ModelProviderInfo,
    config: &Config,
    auth_manager: Arc<AuthManager>,
) -> SharedModelsManager {
    if config.model_provider_id == shared_provider_id && config.model_provider == *shared_provider {
        Arc::clone(shared_models_manager)
    } else {
        build_models_manager(config, auth_manager)
    }
}

pub fn thread_store_from_config(
    config: &Config,
    state_db: Option<StateDbHandle>,
) -> Arc<dyn ThreadStore> {
    match &config.experimental_thread_store {
        ThreadStoreConfig::Local => {
            let store =
                LocalThreadStore::new(LocalThreadStoreConfig::from_config(config), state_db)
                    .with_archive_retention()
                    .with_git_compatibility_recovery();
            Arc::new(
                if config
                    .features
                    .enabled(Feature::LocalThreadStoreCompression)
                {
                    store.with_compression_worker()
                } else {
                    store
                },
            )
        }
        ThreadStoreConfig::InMemory { id } => InMemoryThreadStore::for_id(id),
    }
}

pub(crate) async fn rollback_created_thread_persistence(
    thread_store: &Arc<dyn ThreadStore>,
    thread_id: ThreadId,
) -> bool {
    if let Some(local_store) = thread_store.as_any().downcast_ref::<LocalThreadStore>() {
        return match local_store.rollback_created_thread(thread_id).await {
            Ok(()) => true,
            Err(err) => {
                warn!(
                    "failed to remove local persistence for rolled-back thread {thread_id}: {err}"
                );
                false
            }
        };
    }

    match thread_store
        .delete_thread(DeleteThreadParams { thread_id })
        .await
    {
        Ok(()) | Err(ThreadStoreError::ThreadNotFound { .. }) => true,
        Err(err) => {
            warn!("failed to remove persistence for rolled-back thread {thread_id}: {err}");
            false
        }
    }
}

fn invalid_reconstructed_setting(error: impl std::fmt::Display) -> CodexErr {
    CodexErr::InvalidRequest(format!(
        "persisted thread settings are no longer allowed by the active configuration: {error}"
    ))
}

async fn apply_reconstructed_settings_to_config_async(
    mut config: Config,
    settings: &PersistedThreadSettings,
) -> CodexResult<Config> {
    let settings = settings.clone();
    // Legacy permissions resolve worktree metadata from disk. Keep that complete
    // read-only reconstruction off the runtime before publishing a resumed thread.
    tokio::task::spawn_blocking(move || {
        apply_reconstructed_settings_to_config(&mut config, &settings)?;
        Ok(config)
    })
    .await
    .map_err(|error| {
        CodexErr::Fatal(format!("thread settings projection worker failed: {error}"))
    })?
}

fn apply_reconstructed_settings_to_config(
    config: &mut Config,
    settings: &PersistedThreadSettings,
) -> CodexResult<()> {
    if let Some(model_provider_id) = settings.model_provider_id.as_ref() {
        let model_provider = config
            .model_providers
            .get(model_provider_id)
            .cloned()
            .ok_or_else(|| {
                CodexErr::InvalidRequest(format!(
                    "persisted model provider `{model_provider_id}` is not configured"
                ))
            })?;
        config.model_provider_id = model_provider_id.clone();
        config.model_provider = model_provider;
    }
    if let Some(model) = settings.model.as_ref() {
        config.model = Some(model.clone());
    }
    if let Some(service_tier) = settings.service_tier.as_ref() {
        config.service_tier = service_tier.clone();
    }
    if let Some(developer_instructions) = settings.developer_instructions.as_ref() {
        config.developer_instructions = developer_instructions.clone();
    }
    if let Some(reasoning_effort) = settings.reasoning_effort.as_ref() {
        config.model_reasoning_effort = reasoning_effort.clone();
    }
    if let Some(reasoning_summary) = settings.reasoning_summary {
        config.model_reasoning_summary = reasoning_summary;
    }
    if let Some(personality) = settings.personality {
        config.personality = personality;
    }

    let previous_cwd = config.cwd.clone();
    if let Some(environments) = settings.environments.as_ref() {
        config.cwd = environments.legacy_fallback_cwd.clone();
    }

    let workspace_roots = if let Some(workspace_roots) = settings.workspace_roots.as_ref() {
        Some(workspace_roots.clone())
    } else if config.cwd != previous_cwd && config.workspace_roots.contains(&previous_cwd) {
        let mut retargeted = Vec::with_capacity(config.workspace_roots.len());
        for root in &config.workspace_roots {
            let root = if root == &previous_cwd {
                config.cwd.clone()
            } else {
                root.clone()
            };
            if !retargeted.contains(&root) {
                retargeted.push(root);
            }
        }
        Some(retargeted)
    } else {
        None
    };
    if let Some(workspace_roots) = workspace_roots {
        config.workspace_roots = workspace_roots.clone();
        config.permissions.set_workspace_roots(workspace_roots);
    }

    if let Some(approval_policy) = settings.approval_policy {
        config
            .permissions
            .approval_policy
            .set(approval_policy)
            .map_err(invalid_reconstructed_setting)?;
    }

    if let Some(permission_profile) = settings.permission_profile.as_ref() {
        // Missing provenance in an older snapshot is not evidence that the
        // current process's active profile or profile roots belonged to the
        // historical thread. Apply such records as legacy permission state.
        let active_permission_profile = settings.active_permission_profile.clone().flatten();
        let profile_workspace_roots = settings.profile_workspace_roots.clone().unwrap_or_default();
        let snapshot = match active_permission_profile.as_ref() {
            Some(active_permission_profile) => {
                PermissionProfileSnapshot::active_with_profile_workspace_roots(
                    permission_profile.clone(),
                    active_permission_profile.clone(),
                    profile_workspace_roots,
                )
            }
            None => PermissionProfileSnapshot::legacy(permission_profile.clone()),
        };
        config
            .permissions
            .set_permission_profile_from_session_snapshot(snapshot)
            .map_err(invalid_reconstructed_setting)?;
        config.explicit_permission_profile_mode = true;
    } else if let Some(sandbox_policy) = settings.sandbox_policy.as_ref() {
        config
            .set_legacy_sandbox_policy(sandbox_policy.clone())
            .map_err(invalid_reconstructed_setting)?;
    }

    if let Some(windows_sandbox_level) = settings.windows_sandbox_level {
        let windows_sandbox_mode = match windows_sandbox_level {
            WindowsSandboxLevel::Disabled => None,
            WindowsSandboxLevel::RestrictedToken => Some(WindowsSandboxModeToml::Unelevated),
            WindowsSandboxLevel::Elevated => Some(WindowsSandboxModeToml::Elevated),
        };
        config
            .config_layer_stack
            .requirements()
            .windows_sandbox_mode
            .can_set(&windows_sandbox_mode)
            .map_err(invalid_reconstructed_setting)?;
        config.permissions.windows_sandbox_mode = windows_sandbox_mode;
    }

    // Reconstruction can change both the backend and the permission profile
    // after Config's startup validation. Reject unusable restored combinations
    // before spawning a model turn, rather than failing every native tool later.
    if let Some(error) = crate::config::legacy_windows_sandbox_unusable_warning(
        config,
        WindowsSandboxLevel::from_config(config),
    ) {
        return Err(invalid_reconstructed_setting(error));
    }

    Ok(())
}

fn remove_explicit_overrides_and_retarget_roots(
    config: &mut Config,
    settings: &mut PersistedThreadSettings,
    mask: &PersistedThreadSettingsOverrideMask,
) -> CodexResult<()> {
    let explicit_cwd = config.cwd.clone();
    let persisted_cwd = settings
        .environments
        .as_ref()
        .map(|environments| environments.legacy_fallback_cwd.clone());
    if mask.model_provider_id
        && !mask.model
        && settings.model.is_some()
        && settings.model_provider_id.as_deref() != Some(config.model_provider_id.as_str())
    {
        return Err(CodexErr::InvalidRequest(
            "model must be supplied when changing model_provider on resume or fork".to_string(),
        ));
    }
    settings.remove_explicit_overrides(mask);
    if mask.environments
        && !mask.workspace_roots
        && let Some(persisted_cwd) = persisted_cwd
        && let Some(workspace_roots) = settings.workspace_roots.as_mut()
    {
        for root in workspace_roots.iter_mut() {
            if root == &persisted_cwd {
                *root = explicit_cwd.clone();
            }
        }
        let mut seen = HashSet::new();
        workspace_roots.retain(|root| seen.insert(root.clone()));
    }
    Ok(())
}

/// Construct the default SQLite-backed agent graph store when local state is available.
pub fn local_agent_graph_store_from_state_db(
    state_db: Option<&StateDbHandle>,
) -> Option<Arc<dyn AgentGraphStore>> {
    state_db.map(|state_db| {
        Arc::new(LocalAgentGraphStore::new(Arc::clone(state_db))) as Arc<dyn AgentGraphStore>
    })
}

impl ThreadManager {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: &Config,
        auth_manager: Arc<AuthManager>,
        session_source: SessionSource,
        environment_manager: Arc<EnvironmentManager>,
        extensions: Arc<ExtensionRegistry<Config>>,
        user_instructions_provider: Arc<dyn UserInstructionsProvider>,
        analytics_events_client: Option<AnalyticsEventsClient>,
        thread_store: Arc<dyn ThreadStore>,
        agent_graph_store: Option<Arc<dyn AgentGraphStore>>,
        installation_id: String,
        attestation_provider: Option<Arc<dyn AttestationProvider>>,
    ) -> Self {
        // Stop can address a thread before its turn has bound observations.
        // Prepare the opt-in writer here, so the request neither initializes
        // nor waits for an observation sink.
        let _ = codex_protocol::timing::observations::prepare_runtime_async_lane();
        let codex_home = config.codex_home.clone();
        let restriction_product = session_source.restriction_product();
        let (thread_created_tx, _) = broadcast::channel(THREAD_CREATED_CHANNEL_CAPACITY);
        let plugins_manager = Arc::new(PluginsManager::new_with_options(
            codex_home.to_path_buf(),
            restriction_product,
            auth_manager.get_api_auth_mode(),
        ));
        let mcp_manager = Arc::new(McpManager::new_with_extensions(
            Arc::clone(&plugins_manager),
            Arc::clone(&extensions),
        ));
        let skills_service = Arc::new(SkillsService::new_with_restriction_product(
            codex_home,
            config.bundled_skills_enabled(),
            restriction_product,
        ));
        Self {
            state: Arc::new(ThreadManagerState {
                threads: Arc::new(RwLock::new(HashMap::new())),
                spawn_graph_revision: Default::default(),
                loaded_spawn_graph: Default::default(),
                model_http_clients: Default::default(),
                root_service_tiers: Default::default(),
                thread_registry_leases: Default::default(),
                resume_leases: Default::default(),
                thread_created_tx,
                thread_created_instances: std::sync::Mutex::new(HashMap::new()),
                removing_threads: Default::default(),
                models_manager: build_models_manager(config, auth_manager.clone()),
                models_manager_provider_id: config.model_provider_id.clone(),
                models_manager_provider: config.model_provider.clone(),
                startup_model_catalog: config.model_catalog.clone(),
                startup_model_catalog_path: config.model_catalog.as_ref().and_then(|_| {
                    config.config_layer_stack.effective_config()
                        .get("model_catalog_json")
                        .and_then(toml::Value::as_str)
                        .map(str::to_owned)
                }),
                environment_manager,
                skills_service,
                plugins_manager,
                mcp_manager,
                code_mode_session_provider: if config.features.enabled(Feature::CodeModeHost) {
                    Arc::new(ProcessOwnedCodeModeSessionProvider::default())
                } else {
                    Arc::new(DisabledCodeModeSessionProvider)
                },
                extensions,
                user_instructions_provider,
                thread_store,
                agent_graph_store,
                attestation_provider,
                auth_manager,
                session_source,
                installation_id,
                analytics_events_client,
            }),
        }
    }

    pub fn session_source(&self) -> SessionSource {
        self.state.session_source.clone()
    }

    pub fn auth_manager(&self) -> Arc<AuthManager> {
        self.state.auth_manager.clone()
    }

    pub fn skills_service(&self) -> Arc<SkillsService> {
        self.state.skills_service.clone()
    }

    pub fn plugins_manager(&self) -> Arc<PluginsManager> {
        self.state.plugins_manager.clone()
    }

    pub fn mcp_manager(&self) -> Arc<McpManager> {
        self.state.mcp_manager.clone()
    }

    pub fn environment_manager(&self) -> Arc<EnvironmentManager> {
        self.state.environment_manager.clone()
    }

    pub fn default_environment_selections(
        &self,
        cwd: &AbsolutePathBuf,
    ) -> Vec<TurnEnvironmentSelection> {
        default_thread_environment_selections(self.state.environment_manager.as_ref(), cwd)
    }

    pub fn validate_environment_selections(
        &self,
        environments: &[TurnEnvironmentSelection],
    ) -> CodexResult<()> {
        let mut environment_ids = HashSet::with_capacity(environments.len());
        for environment in environments {
            if !environment_ids.insert(environment.environment_id.as_str()) {
                return Err(CodexErr::InvalidRequest(format!(
                    "duplicate turn environment id `{}`",
                    environment.environment_id
                )));
            }
            self.state
                .environment_manager
                .get_environment(&environment.environment_id)
                .ok_or_else(|| {
                    CodexErr::InvalidRequest(format!(
                        "unknown turn environment id `{}`",
                        environment.environment_id
                    ))
                })?;
        }
        Ok(())
    }

    pub fn get_models_manager(&self) -> SharedModelsManager {
        self.state.models_manager.clone()
    }

    pub async fn list_thread_ids(&self) -> Vec<ThreadId> {
        self.state.list_thread_ids().await
    }

    pub fn subscribe_thread_created(&self) -> broadcast::Receiver<ThreadId> {
        self.state.thread_created_tx.subscribe()
    }

    /// Returns IDs whose current loaded instance emitted a `thread_created` notification.
    pub async fn list_thread_created_ids(&self) -> Vec<ThreadId> {
        self.state.list_thread_created_ids().await
    }

    /// Acquires the current notified instance and prevents replacement until the guard is dropped.
    pub async fn acquire_thread_created_thread(
        &self,
        thread_id: ThreadId,
    ) -> Option<ThreadCreatedThreadGuard> {
        self.state.acquire_thread_created_thread(thread_id).await
    }

    pub async fn get_thread(&self, thread_id: ThreadId) -> CodexResult<Arc<CodexThread>> {
        self.state.get_thread(thread_id).await
    }

    /// Physical owner retained after durable deletion until exact runtime cleanup.
    pub async fn committed_thread_cleanup_owner(&self, thread_id: ThreadId) -> Option<Arc<CodexThread>> {
        let threads = self.state.threads.read().await;
        if !self.state.removal_is_committed(thread_id) {
            return None;
        }
        threads.get(&thread_id).cloned()
    }

    /// Resolve a materialized rollout path through the configured thread store.
    pub async fn resolve_existing_rollout_path(
        &self,
        thread_id: ThreadId,
        include_archived: bool,
    ) -> CodexResult<Option<PathBuf>> {
        if let Some(local_store) = self
            .state
            .thread_store
            .as_any()
            .downcast_ref::<LocalThreadStore>()
        {
            return local_store
                .resolve_existing_rollout_path(thread_id, include_archived)
                .await
                .map_err(|err| stored_thread_read_error(thread_id, err));
        }

        match self
            .state
            .thread_store
            .read_thread(ReadThreadParams {
                thread_id,
                include_archived,
                include_history: false,
            })
            .await
        {
            Ok(thread) => Ok(thread.rollout_path),
            Err(ThreadStoreError::ThreadNotFound { .. }) => Ok(None),
            Err(err) => Err(stored_thread_read_error(thread_id, err)),
        }
    }

    /// Atomically replaces the pending MCP refresh config for a set of threads.
    ///
    /// Every thread is validated and every pending-config lock is acquired before the
    /// first config is written. The locks remain held until every config is written, so
    /// validation failure or cancellation leaves every thread unchanged.
    #[doc(hidden)]
    pub async fn queue_mcp_server_refreshes_atomically(
        &self,
        refreshes: Vec<(ThreadId, Arc<CodexThread>, McpServerRefreshConfig)>,
    ) -> CodexResult<()> {
        let mut seen = HashSet::with_capacity(refreshes.len());
        let mut validated = Vec::with_capacity(refreshes.len());
        for (thread_id, thread, config) in refreshes {
            if !seen.insert(thread_id) {
                return Err(CodexErr::InvalidRequest(format!(
                    "duplicate thread {thread_id} in MCP refresh batch"
                )));
            }
            let actual_thread_id = thread.session_configured().thread_id;
            if thread.session_source.is_internal() || actual_thread_id != thread_id {
                return Err(CodexErr::InvalidRequest(format!(
                    "thread {thread_id} does not match MCP refresh target {actual_thread_id}"
                )));
            }
            validated.push((thread_id, thread, config));
        }
        validated.sort_by_cached_key(|(thread_id, _, _)| thread_id.to_string());
        let (threads, configs): (Vec<_>, Vec<_>) = validated
            .into_iter()
            .map(|(_, thread, config)| (thread, config))
            .unzip();

        let mut pending_configs = Vec::with_capacity(threads.len());
        for thread in &threads {
            pending_configs.push(
                thread
                    .codex
                    .session
                    .lock_pending_mcp_server_refresh_config()
                    .await,
            );
        }
        for ((pending_config, config), thread) in pending_configs.iter_mut().zip(configs).zip(&threads) {
            let pending = Arc::new(config);
            if crate::session::plugin_refresh_trace_enabled() {
                tracing::info!(target: "codex_plugin_refresh", phase = "pending", thread_id = %thread.session_configured().thread_id, pending_id = Arc::as_ptr(&pending) as usize as u64, server_count = pending.mcp_servers.as_object().map_or(0, serde_json::Map::len));
            }
            **pending_config = Some(pending);
        }
        Ok(())
    }

    /// Updates metadata for loaded and cold threads through one entrypoint.
    ///
    /// Loaded threads route through `CodexThread`/`LiveThread`, so metadata changes stay ordered
    /// with live rollout writes. Cold threads go directly to the store, which owns unloaded JSONL
    /// compatibility and SQLite metadata updates.
    pub async fn update_thread_metadata(
        &self,
        thread_id: ThreadId,
        patch: ThreadMetadataPatch,
        include_archived: bool,
    ) -> CodexResult<StoredThread> {
        if let Ok(thread) = self.get_thread(thread_id).await {
            if thread.config_snapshot().await.ephemeral {
                return Err(CodexErr::InvalidRequest(format!(
                    "ephemeral thread does not support metadata updates: {thread_id}"
                )));
            }
            return thread
                .update_thread_metadata(patch, include_archived)
                .await
                .map_err(|err| thread_store_metadata_update_error(thread_id, err));
        }
        self.state
            .thread_store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch,
                include_archived,
            })
            .await
            .map_err(|err| match err {
                ThreadStoreError::ThreadNotFound { thread_id } => {
                    CodexErr::ThreadNotFound(thread_id)
                }
                err => thread_store_metadata_update_error(thread_id, err),
            })
    }

    /// List `thread_id` plus all known descendants in its spawn subtree.
    pub async fn list_agent_subtree_thread_ids(
        &self,
        thread_id: ThreadId,
    ) -> CodexResult<Vec<ThreadId>> {
        // Read-only callers can traverse known edges while global certification
        // is withdrawn. Destructive callers enforce coverage at removal admission.
        self.state
            .reconciled_agent_subtree(thread_id, None)
            .await
    }

    /// Select the newest known descendants without collecting or sorting the
    /// whole subtree. The returned count includes the root and omitted members.
    pub async fn newest_agent_subtree_thread_ids(
        &self,
        root: ThreadId,
        max_descendants: usize,
    ) -> CodexResult<(Vec<ThreadId>, usize)> {
        let children = self
            .state
            .agent_subtree_children(root, None, true)
            .await?;
        let mut newest = std::collections::BTreeMap::new();
        let mut count = 1;
        for id in ThreadManagerState::agent_subtree_levels(root, children)
            .skip(1)
            .flatten()
        {
            count += 1;
            // Canonical UUID string order tracks creation time for UUIDv7.
            newest.insert(id.to_string(), id);
            if newest.len() > max_descendants {
                newest.pop_first();
            }
        }
        let selected = std::iter::once(root).chain(newest.into_values()).collect();
        Ok((selected, count))
    }

    /// Builds the default option set used by [`Self::start_thread`].
    ///
    /// Callers that need specialized startup behavior can modify the returned
    /// options before passing them to [`Self::start_thread_with_options`].
    pub fn start_thread_options(&self, config: Config) -> StartThreadOptions {
        let environments = default_thread_environment_selections(
            self.state.environment_manager.as_ref(),
            &config.cwd,
        );
        StartThreadOptions {
            config,
            allow_provider_model_fallback: false,
            initial_history: InitialHistory::New,
            history_mode: None,
            session_source: None,
            thread_source: None,
            dynamic_tools: Vec::new(),
            metrics_service_name: None,
            parent_trace: None,
            environments,
            thread_extension_init: ExtensionDataInit::default(),
            supports_openai_form_elicitation: false,
        }
    }

    pub async fn start_thread(&self, config: Config) -> CodexResult<NewThread> {
        // Box the delegated thread-spawn future so this convenience wrapper does
        // not inline the full spawn path into every caller's async state.
        Box::pin(self.start_thread_with_options(self.start_thread_options(config))).await
    }

    pub async fn start_thread_with_options(
        &self,
        options: StartThreadOptions,
    ) -> CodexResult<NewThread> {
        self.start_thread_with_options_and_fork_source(
            options,
            /*forked_from_thread_id*/ None,
            DiagnosticOrigins::new(),
        )
        .await
    }

    async fn start_thread_with_options_and_fork_source(
        &self,
        options: StartThreadOptions,
        forked_from_thread_id: Option<ThreadId>,
        diagnostic_origins: DiagnosticOrigins,
    ) -> CodexResult<NewThread> {
        let agent_control = self.agent_control();
        let (resumed_session_source, resumed_thread_source) = options
            .initial_history
            .get_resumed_session_sources()
            .unwrap_or_else(|| (self.state.session_source.clone(), None));
        let session_source = options.session_source.unwrap_or(resumed_session_source);
        let thread_source = options.thread_source.or(resumed_thread_source);
        Box::pin(self.state.spawn_thread_with_source(
            options.config,
            options.initial_history,
            diagnostic_origins,
            options.history_mode,
            options.allow_provider_model_fallback,
            Arc::clone(&self.state.auth_manager),
            agent_control,
            session_source,
            /*parent_thread_id*/ None,
            forked_from_thread_id,
            thread_source,
            options.dynamic_tools,
            options.metrics_service_name,
            /*inherited_environments*/ None,
            /*inherited_exec_policy*/ None,
            options.parent_trace,
            options.environments,
            options.thread_extension_init,
            options.supports_openai_form_elicitation,
            /*user_shell_override*/ None,
            /*resume_setup*/ None,
        ))
        .await
    }

    // TODO(jif) merge with fork_agent
    /// Spawn a subagent by forking persisted history from `forked_from_thread_id`.
    pub async fn spawn_subagent(
        &self,
        forked_from_thread_id: ThreadId,
        mut options: StartThreadOptions,
    ) -> CodexResult<NewThread> {
        let fork_source = self.get_thread(forked_from_thread_id).await?;
        // Persist queued rollout updates before reading the fork snapshot.
        fork_source.ensure_rollout_materialized().await;
        fork_source.flush_rollout().await?;
        let stored_thread = fork_source
            .read_thread(
                /*include_archived*/ true, /*include_history*/ true,
            )
            .await
            .map_err(|err| {
                CodexErr::Fatal(format!(
                    "failed to read subagent fork source {forked_from_thread_id}: {err}"
                ))
            })?;
        let mut history = stored_thread_to_initial_history(stored_thread, fork_source.rollout_path())?;
        let mut fork_origins = match &mut history {
            InitialHistory::Resumed(resumed) => std::mem::take(&mut resumed.diagnostic_origins),
            _ => DiagnosticOrigins::new(),
        };
        let inherited_multi_agent_version = fork_source
            .multi_agent_version()
            .unwrap_or(MultiAgentVersion::V2)
            .runtime_version();
        options.initial_history = fork_history_from_snapshot(
            ForkSnapshot::TruncateToLastSamplingBoundary,
            history,
            InterruptedTurnHistoryMarker::from_config_and_version(
                &options.config,
                inherited_multi_agent_version,
            ),
            &mut fork_origins,
        );
        self.start_thread_with_options_and_fork_source(
            options,
            Some(forked_from_thread_id),
            fork_origins,
        )
        .await
    }

    pub async fn resume_thread_from_rollout(
        &self,
        config: Config,
        rollout_path: PathBuf,
        auth_manager: Arc<AuthManager>,
        parent_trace: Option<W3cTraceContext>,
        supports_openai_form_elicitation: bool,
    ) -> CodexResult<NewThread> {
        let initial_history = self.initial_history_from_rollout_path(rollout_path).await?;
        Box::pin(self.resume_thread_with_history(
            config,
            initial_history,
            auth_manager,
            parent_trace,
            supports_openai_form_elicitation,
        ))
        .await
    }

    async fn restore_reconstructed_runtime_settings(
        &self,
        new_thread: &NewThread,
        settings: &PersistedThreadSettings,
        explicit_overrides: PersistedThreadSettingsOverrideMask,
        persist_snapshot: bool,
    ) -> CodexResult<()> {
        self.state
            .restore_reconstructed_runtime_settings(
                new_thread,
                settings,
                explicit_overrides,
                persist_snapshot,
            )
            .await
    }

    #[instrument(level = "trace", skip_all)]
    pub async fn resume_thread_with_history(
        &self,
        config: Config,
        initial_history: InitialHistory,
        auth_manager: Arc<AuthManager>,
        parent_trace: Option<W3cTraceContext>,
        supports_openai_form_elicitation: bool,
    ) -> CodexResult<NewThread> {
        self.resume_thread_with_history_and_settings(
            config,
            initial_history,
            auth_manager,
            parent_trace,
            supports_openai_form_elicitation,
            ThreadSettingsReconstruction::default(),
        )
        .await
    }

    #[instrument(level = "trace", skip_all)]
    pub async fn resume_thread_with_history_and_settings(
        &self,
        config: Config,
        initial_history: InitialHistory,
        auth_manager: Arc<AuthManager>,
        parent_trace: Option<W3cTraceContext>,
        supports_openai_form_elicitation: bool,
        reconstruction: ThreadSettingsReconstruction,
    ) -> CodexResult<NewThread> {
        let manager = Self { state: Arc::clone(&self.state) };
        // Resume owns storage/publication across RPC cancellation. Move the
        // request's startup route across this task boundary, not its lifetime.
        let resume = codex_mcp::StartupElicitationHandler::inherit(async move {
            manager.resume_thread_owned(
                config, initial_history, auth_manager, parent_trace,
                supports_openai_form_elicitation, reconstruction,
            ).await
        });
        tokio::spawn(resume)
            .await
            .map_err(|error| CodexErr::Fatal(format!("thread resume owner failed: {error}")))?
    }

    async fn resume_thread_owned(
        &self,
        mut config: Config,
        initial_history: InitialHistory,
        auth_manager: Arc<AuthManager>,
        parent_trace: Option<W3cTraceContext>,
        supports_openai_form_elicitation: bool,
        mut reconstruction: ThreadSettingsReconstruction,
    ) -> CodexResult<NewThread> {
        let resume_entry = match &initial_history {
            InitialHistory::Resumed(resumed) => Some(self.state.resume_leases.entry(resumed.conversation_id)),
            _ => None,
        };
        let _resume_guard = match resume_entry.as_ref() {
            Some(entry) => Some(entry.lock.lock().await),
            None => None,
        };
        let mut persisted_settings =
            resolve_persisted_thread_settings(&initial_history, &mut reconstruction);
        remove_explicit_overrides_and_retarget_roots(
            &mut config,
            &mut persisted_settings,
            &reconstruction.explicit_overrides,
        )?;
        config = apply_reconstructed_settings_to_config_async(config, &persisted_settings).await?;
        let environments = persisted_settings
            .environments
            .as_ref()
            .map(|environments| environments.environments.clone())
            .unwrap_or_else(|| {
                default_thread_environment_selections(
                    self.state.environment_manager.as_ref(),
                    &config.cwd,
                )
            });
        self.validate_environment_selections(&environments)?;
        let agent_control = self.agent_control();
        let (session_source, thread_source) = initial_history
            .get_resumed_session_sources()
            .unwrap_or_else(|| (self.state.session_source.clone(), None));
        Box::pin(self.state.spawn_thread_with_source(
            config,
            initial_history,
            DiagnosticOrigins::new(),
            /*history_mode*/ None,
            /*allow_provider_model_fallback*/ false,
            auth_manager,
            agent_control,
            session_source,
            /*parent_thread_id*/ None,
            /*forked_from_thread_id*/ None,
            thread_source,
            Vec::new(),
            /*metrics_service_name*/ None,
            /*inherited_environments*/ None,
            /*inherited_exec_policy*/ None,
            parent_trace,
            environments,
            /*thread_extension_init*/ ExtensionDataInit::default(),
            supports_openai_form_elicitation,
            /*user_shell_override*/ None,
            Some(ResumedRuntimeSetup {
                settings: persisted_settings,
                explicit_overrides: reconstruction.explicit_overrides,
                recover_descendants: true,
            }),
        ))
        .await
    }

    /// Removes the thread from the manager's internal map, though the thread is stored
    /// as `Arc<CodexThread>`, it is possible that other references to it exist elsewhere.
    /// Returns the thread if the thread was found and removed.
    pub async fn remove_thread(&self, thread_id: &ThreadId) -> Option<Arc<CodexThread>> {
        self.state.remove_thread(thread_id).await
    }

    /// Remove a thread only when the currently loaded instance is the expected one.
    #[doc(hidden)]
    pub async fn remove_thread_if_same(
        &self,
        thread_id: &ThreadId,
        expected_thread: &Arc<CodexThread>,
    ) -> bool {
        self.state
            .remove_thread_if_same(thread_id, expected_thread)
            .await
    }

    /// Observe positive shutdown proof, then retire this exact generation and
    /// ID-keyed consumers under the replacement publication lease (not the map
    /// lock). A replacement is not cleaned up and its creation is reannounced.
    /// An unconfirmed exact generation returns an error without running cleanup.
    #[doc(hidden)]
    pub async fn retire_thread_with_cleanup<F, Fut>(
        &self,
        thread_id: ThreadId,
        expected_thread: &Arc<CodexThread>,
        shutdown_timeout: Duration,
        allow_confirmed_loop_failure: bool,
        cleanup: F,
    ) -> CodexResult<bool>
    where
        F: FnOnce(bool, bool) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        self.state
            .retire_thread_with_cleanup(
                thread_id,
                expected_thread,
                shutdown_timeout,
                allow_confirmed_loop_failure,
                cleanup,
            )
            .await
    }

    /// Clean ID-keyed consumers only while replacement publication is fenced
    /// and the ID is still absent. No global registry lock spans the callback.
    pub async fn cleanup_absent_thread_with<F, Fut>(&self, thread_id: ThreadId, cleanup: F) -> bool
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let _lease = self.state.acquire_thread_registry_lease(thread_id).await;
        if self.state.threads.read().await.contains_key(&thread_id) {
            return false;
        }
        cleanup().await;
        true
    }

    /// Roll back a newly spawned thread that failed before its creator could
    /// publish a successful response.
    /// Returns true only after shutdown and persistence cleanup both succeed.
    #[doc(hidden)]
    pub async fn rollback_thread_spawn(
        &self,
        thread_id: ThreadId,
        expected_thread: &Arc<CodexThread>,
    ) -> bool {
        let state = Arc::clone(&self.state);
        let expected_thread = Arc::clone(expected_thread);
        // A caller that disconnects cannot cancel exact-generation retirement
        // or permit a replacement to publish before persistence cleanup.
        tokio::spawn(async move {
            let lease = state.acquire_thread_registry_lease(thread_id).await;
            if !state.threads.read().await.get(&thread_id)
                .is_some_and(|thread| Arc::ptr_eq(thread, &expected_thread))
            {
                return false;
            }
            let retirement = async {
                expected_thread.request_shutdown().await?;
                expected_thread.confirm_orderly_retirement().await
            }.await;
            if let Err(err) = &retirement {
                warn!("failed to shut down rolled-back thread {thread_id}: {err}");
                return false;
            }
            if !rollback_created_thread_persistence(&state.thread_store, thread_id).await {
                return false;
            }
            state.write_thread_map().await.remove(&thread_id);
            state.forget_thread_created_instance_if_same(&thread_id, &expected_thread);
            if AgentControl::is_v2_resident_thread(&expected_thread) {
                lease.retire_v2_residency(&expected_thread);
            }
            true
        })
        .await
        .unwrap_or(false)
    }

    /// Roll back a resumed thread that failed before its creator could publish
    /// a successful response, preserving the pre-existing persisted thread.
    /// Returns true only after removing the exact runtime and confirming shutdown.
    /// A resident V2 generation must confirm retirement before it can be removed.
    #[doc(hidden)]
    pub async fn rollback_resumed_thread_spawn(
        &self,
        thread_id: ThreadId,
        expected_thread: &Arc<CodexThread>,
    ) -> bool {
        match self
            .state
            .rollback_resumed_runtime(thread_id, expected_thread, /*shutdown_if_detached*/ false)
            .await
        {
            Ok(removed_expected) => removed_expected,
            Err(err) => {
                warn!("failed to shut down rolled-back resumed thread {thread_id}: {err}");
                false
            }
        }
    }

    /// Tries to shut down all tracked threads concurrently within the provided timeout.
    /// Threads that complete shutdown are removed from the manager; incomplete shutdowns
    /// remain tracked so callers can retry or inspect them later.
    pub async fn shutdown_all_threads_bounded(&self, timeout: Duration) -> ThreadShutdownReport {
        let threads = {
            let threads = self.state.threads.read().await;
            threads
                .iter()
                .map(|(thread_id, thread)| (*thread_id, Arc::clone(thread)))
                .collect::<Vec<_>>()
        };

        let observation = codex_protocol::timing::observations::enabled().then(|| {
            codex_protocol::timing::observations::Span::start(
                "shutdown_inventory",
                "",
                "",
                "tracked_threads",
                serde_json::json!({
                    "scope":"tracked_core_threads_not_all_process_resources",
                    "actual_count":threads.len(), "retention_complete":threads.len() <= 8192,
                    "thread_ids":threads.iter().take(8192).map(|(id, _)| id.to_string()).collect::<Vec<_>>(),
                    "budget_ns":u64::try_from(timeout.as_nanos()).ok(),
                    "policy":"observe_concurrent_shutdown_and_drain; timeout_does_not_abort_owner"
                }),
            )
        });
        let mut shutdowns = threads
            .into_iter()
            .map(|(thread_id, thread)| {
                let state = Arc::clone(&self.state);
                // One retained owner spans shutdown, accepted work, and exact-
                // instance registry retirement. The same budget observes all of it.
                let owner = tokio::spawn(async move {
                    let observation = codex_protocol::timing::observations::Span::start_queued(
                        "shutdown_thread", &thread_id.to_string(), "", "drain_and_retire",
                        serde_json::json!({"scope":"exact_tracked_thread_instance"}));
                    let retirement = thread.confirm_orderly_retirement().await?;
                    state
                        .remove_stopped_thread_if_same(thread_id, &thread, &retirement, || {})
                        .await?;
                    observation.finish("drained_and_retired", serde_json::Value::Null);
                    CodexResult::Ok(())
                });
                async move {
                    let outcome = match tokio::time::timeout(timeout, owner).await {
                        Ok(Ok(Ok(()))) => ShutdownOutcome::Complete,
                        Ok(Ok(Err(error))) => ShutdownOutcome::SubmitFailed(error.to_string()),
                        Ok(Err(error)) => ShutdownOutcome::SubmitFailed(error.to_string()),
                        Err(_) => ShutdownOutcome::TimedOut,
                    };
                    (thread_id, outcome)
                }
            })
            .collect::<FuturesUnordered<_>>();
        let mut report = ThreadShutdownReport::default();
        while let Some((thread_id, outcome)) = shutdowns.next().await {
            match outcome {
                ShutdownOutcome::Complete => {
                    report.completed.push(thread_id);
                }
                ShutdownOutcome::SubmitFailed(error) => {
                    report.submit_failed.push(thread_id);
                    report.failures.push((thread_id, error));
                }
                ShutdownOutcome::TimedOut => report.timed_out.push(thread_id),
            }
        }

        report
            .completed
            .sort_by_key(std::string::ToString::to_string);
        report
            .submit_failed
            .sort_by_key(std::string::ToString::to_string);
        report
            .timed_out
            .sort_by_key(std::string::ToString::to_string);
        if let Some(observation) = observation {
            observation.finish(
                "observation_complete",
                serde_json::json!({
                    "completed":report.completed.iter().take(8192).map(ToString::to_string).collect::<Vec<_>>(),
                    "submit_failed":report.submit_failed.iter().take(8192).map(ToString::to_string).collect::<Vec<_>>(),
                    "timed_out_owners_still_retained":report.timed_out.iter().take(8192).map(ToString::to_string).collect::<Vec<_>>(),
                    "actual_completed":report.completed.len(), "actual_submit_failed":report.submit_failed.len(),
                    "actual_timed_out":report.timed_out.len()
                }),
            );
        }
        report
    }

    /// Fork an existing thread by snapshotting rollout history according to
    /// `snapshot` and starting a new thread with identical configuration
    /// (unless overridden by the caller's `config`). The new thread will have
    /// a fresh id.
    pub async fn fork_thread<S>(
        &self,
        snapshot: S,
        config: Config,
        path: PathBuf,
        thread_source: Option<ThreadSource>,
        parent_trace: Option<W3cTraceContext>,
    ) -> CodexResult<NewThread>
    where
        S: Into<ForkSnapshot>,
    {
        let snapshot = snapshot.into();
        let history = self.initial_history_from_rollout_path(path).await?;
        self.fork_thread_from_history(
            snapshot,
            config,
            history,
            thread_source,
            parent_trace,
            /*supports_openai_form_elicitation*/ false,
        )
        .await
    }

    async fn initial_history_from_rollout_path(
        &self,
        rollout_path: PathBuf,
    ) -> CodexResult<InitialHistory> {
        let requested_rollout_path = if self.state.thread_store.as_any().is::<LocalThreadStore>() {
            codex_rollout::plain_rollout_path(&rollout_path)
        } else {
            rollout_path.clone()
        };
        let stored_thread = self
            .state
            .thread_store
            .read_thread_by_rollout_path(ReadThreadByRolloutPathParams {
                rollout_path,
                include_archived: true,
                include_history: true,
            })
            .await
            .map_err(thread_store_rollout_read_error)?;
        stored_thread_to_initial_history(stored_thread, Some(requested_rollout_path))
    }

    /// Fork an existing thread from already-loaded store history.
    pub async fn fork_thread_from_history<S>(
        &self,
        snapshot: S,
        config: Config,
        history: InitialHistory,
        thread_source: Option<ThreadSource>,
        parent_trace: Option<W3cTraceContext>,
        supports_openai_form_elicitation: bool,
    ) -> CodexResult<NewThread>
    where
        S: Into<ForkSnapshot>,
    {
        self.fork_thread_from_history_with_settings(
            snapshot,
            config,
            history,
            thread_source,
            parent_trace,
            supports_openai_form_elicitation,
            ThreadSettingsReconstruction::default(),
        )
        .await
    }

    /// Fork an already-loaded rollout after reconstructing settings from the
    /// exact truncated history prefix.
    #[allow(clippy::too_many_arguments)]
    pub async fn fork_thread_from_history_with_settings<S>(
        &self,
        snapshot: S,
        config: Config,
        history: InitialHistory,
        thread_source: Option<ThreadSource>,
        parent_trace: Option<W3cTraceContext>,
        supports_openai_form_elicitation: bool,
        reconstruction: ThreadSettingsReconstruction,
    ) -> CodexResult<NewThread>
    where
        S: Into<ForkSnapshot>,
    {
        self.fork_thread_with_initial_history(
            snapshot.into(),
            config,
            history,
            thread_source,
            parent_trace,
            supports_openai_form_elicitation,
            reconstruction,
        )
        .await
    }

    // Keeping the lineage, transport, and reconstruction inputs explicit makes
    // this private fork boundary auditable at its two construction sites.
    #[allow(clippy::too_many_arguments)]
    async fn fork_thread_with_initial_history(
        &self,
        snapshot: ForkSnapshot,
        config: Config,
        mut history: InitialHistory,
        thread_source: Option<ThreadSource>,
        parent_trace: Option<W3cTraceContext>,
        supports_openai_form_elicitation: bool,
        mut reconstruction: ThreadSettingsReconstruction,
    ) -> CodexResult<NewThread> {
        // `forked_from_id()` describes this history's existing lineage. When
        // forking a resumed thread, the child copies the resumed thread itself.
        let source_thread_id = match &history {
            InitialHistory::Resumed(resumed) => Some(resumed.conversation_id),
            InitialHistory::Forked(_) => history.forked_from_id(),
            InitialHistory::New | InitialHistory::Cleared => None,
        };
        let multi_agent_version = self
            .state
            .effective_multi_agent_version_for_spawn(
                &history,
                /*session_source*/ None,
                /*parent_thread_id*/ None,
                source_thread_id,
                &config,
            )
            .await;
        let interrupted_marker =
            InterruptedTurnHistoryMarker::from_config_and_version(&config, multi_agent_version);
        let mut fork_origins = match &mut history {
            InitialHistory::Resumed(resumed) => std::mem::take(&mut resumed.diagnostic_origins),
            _ => DiagnosticOrigins::new(),
        };
        let history =
            fork_history_from_snapshot(snapshot, history, interrupted_marker, &mut fork_origins);
        let mut config = config;
        let mut persisted_settings =
            resolve_persisted_thread_settings(&history, &mut reconstruction);
        remove_explicit_overrides_and_retarget_roots(
            &mut config,
            &mut persisted_settings,
            &reconstruction.explicit_overrides,
        )?;
        config = apply_reconstructed_settings_to_config_async(config, &persisted_settings).await?;
        let environments = persisted_settings
            .environments
            .as_ref()
            .map(|environments| environments.environments.clone())
            .unwrap_or_else(|| {
                default_thread_environment_selections(
                    self.state.environment_manager.as_ref(),
                    &config.cwd,
                )
            });
        self.validate_environment_selections(&environments)?;
        let agent_control = self.agent_control();
        let new_thread = Box::pin(self.state.spawn_thread(
            config,
            history,
            fork_origins,
            Arc::clone(&self.state.auth_manager),
            agent_control,
            /*parent_thread_id*/ None,
            source_thread_id,
            thread_source,
            Vec::new(),
            /*metrics_service_name*/ None,
            parent_trace,
            environments,
            /*thread_extension_init*/ ExtensionDataInit::default(),
            supports_openai_form_elicitation,
            /*user_shell_override*/ None,
        ))
        .await?;
        if let Err(err) = self
            .restore_reconstructed_runtime_settings(
                &new_thread,
                &persisted_settings,
                reconstruction.explicit_overrides,
                /*persist_snapshot*/ true,
            )
            .await
        {
            self.rollback_thread_spawn(new_thread.thread_id, &new_thread.thread)
                .await;
            return Err(err);
        }
        Ok(new_thread)
    }

    pub(crate) fn agent_control(&self) -> AgentControl {
        AgentControl::new(Arc::downgrade(&self.state))
    }

}

impl ThreadManagerState {
    /// Reattached workers can have a fresh control handle, but must retain the
    /// same root preference. Weak entries do not keep closed trees alive.
    pub(crate) fn root_service_tier_for_session(
        &self,
        session_id: codex_protocol::SessionId,
    ) -> Arc<arc_swap::ArcSwapOption<String>> {
        let mut tiers = self
            .root_service_tiers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(tier) = tiers.get(&session_id).and_then(std::sync::Weak::upgrade) {
            return tier;
        }
        // Reclaim before map growth, not on the hot lookup path. Allocation
        // capacity amortizes the sweep across misses even if every root is live.
        if tiers.len() == tiers.capacity() {
            tiers.retain(|_, tier| tier.strong_count() > 0);
        }
        let tier = Arc::new(arc_swap::ArcSwapOption::default());
        tiers.insert(session_id, Arc::downgrade(&tier));
        tier
    }

    pub(crate) async fn enqueue_queue_only_communication(
        &self,
        _thread_id: ThreadId,
        queue: &Arc<crate::session::InputQueue>,
        communication: codex_protocol::protocol::InterAgentCommunication,
        task_message: Option<crate::agent::control::MailboxTaskMessage>,
    ) -> CodexResult<String> {
        debug_assert!(!communication.trigger_turn);
        let id = uuid::Uuid::now_v7().to_string();
        if queue.enqueue_mailbox_communication(communication, task_message).await? {
            crate::agent_communication::emit_agent_communication_receive(&id);
        }
        Ok(id)
    }

    pub(crate) async fn fork_context_token_limit(
        &self,
        config: &Config,
    ) -> CodexResult<Option<i64>> {
        let manager = models_manager_for_config(
            &self.models_manager,
            &self.models_manager_provider_id,
            &self.models_manager_provider,
            config,
            Arc::clone(&self.auth_manager),
        );
        let model = manager
            .get_default_model(
                &config.model,
                false,
                codex_models_manager::manager::RefreshStrategy::Offline,
                config.http_client_factory(),
            )
            .await?;
        let info = manager
            .get_model_info(&model, &config.to_models_manager_config())
            .await;
        Ok(info
            .auto_compact_token_limit()
            .or(info.resolved_context_window()))
    }

    pub(crate) fn agent_graph_store(&self) -> Option<Arc<dyn AgentGraphStore>> {
        self.agent_graph_store.clone()
    }

    pub(crate) async fn list_thread_ids(&self) -> Vec<ThreadId> {
        let threads = self.threads.read().await;
        let removing = self.removing_threads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        threads
            .iter()
            .filter_map(|(thread_id, thread)| {
                (!thread.session_source.is_internal()
                    && removing.get(thread_id) != Some(&ThreadRemovalPhase::Committed))
                .then_some(*thread_id)
            })
            .collect()
    }

    fn removal_is_committed(&self, thread_id: ThreadId) -> bool {
        self.removing_threads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&thread_id)
            == Some(&ThreadRemovalPhase::Committed)
    }

    /// List parent-child edges for currently loaded thread-spawn agents.
    pub(crate) async fn reconciled_agent_subtree(
        &self,
        root: ThreadId,
        extra_registry: Option<&Arc<AgentRegistry>>,
    ) -> CodexResult<Vec<ThreadId>> {
        self.agent_subtree(root, extra_registry, true).await
    }

    /// Best-effort membership for shutdown when durable reads fail. Callers must
    /// retain/report that failure rather than certify a complete subtree.
    pub(crate) async fn retained_agent_subtree(
        &self,
        root: ThreadId,
        extra_registry: Option<&Arc<AgentRegistry>>,
    ) -> CodexResult<Vec<ThreadId>> {
        self.agent_subtree(root, extra_registry, false).await
    }

    /// Retain loaded usage owners before publishing a completion that can
    /// trigger subtree teardown. This uses local membership only; durable graph
    /// reconciliation remains in the accounting branch.
    pub(crate) async fn loaded_agent_subtree_snapshot(
        &self,
        root: ThreadId,
        extra_registry: Option<&Arc<AgentRegistry>>,
    ) -> CodexResult<HashMap<ThreadId, Arc<CodexThread>>> {
        let ids = self.retained_agent_subtree(root, extra_registry).await?;
        let threads = self.threads.read().await;
        Ok(ids
            .into_iter()
            .filter_map(|id| threads.get(&id).map(|thread| (id, Arc::clone(thread))))
            .collect())
    }

    async fn agent_subtree(
        &self,
        root: ThreadId,
        extra_registry: Option<&Arc<AgentRegistry>>,
        use_durable_graph: bool,
    ) -> CodexResult<Vec<ThreadId>> {
        Ok(self
            .ordered_agent_subtree_levels(root, extra_registry, use_durable_graph)
            .await?
            .into_iter()
            .flatten()
            .collect())
    }

    async fn ordered_agent_subtree_levels(
        &self,
        root: ThreadId,
        extra_registry: Option<&Arc<AgentRegistry>>,
        use_durable_graph: bool,
    ) -> CodexResult<Vec<Vec<ThreadId>>> {
        let children = self.agent_subtree_children(root, extra_registry, use_durable_graph).await?;
        Ok(Self::agent_subtree_levels(root, children)
            .map(|mut level| {
                level.sort_by_key(ToString::to_string);
                level
            })
            .collect())
    }

    async fn write_thread_map(
        &self,
    ) -> tokio::sync::RwLockWriteGuard<'_, HashMap<ThreadId, Arc<CodexThread>>> {
        let threads = self.threads.write().await;
        // Invalidate under the exclusive guard, before changing membership.
        self.spawn_graph_revision.fetch_add(1, std::sync::atomic::Ordering::Release);
        threads
    }

    async fn loaded_spawn_graph(&self) -> Arc<LoadedSpawnGraph> {
        use std::sync::atomic::Ordering;
        let revision = self.spawn_graph_revision.load(Ordering::Acquire);
        if let Some(snapshot) = self.loaded_spawn_graph.lock().unwrap_or_else(PoisonError::into_inner)
            .as_ref().filter(|snapshot| snapshot.revision == revision).cloned()
        {
            return snapshot;
        }
        let threads = self.threads.read().await;
        let revision = self.spawn_graph_revision.load(Ordering::Acquire);
        let mut cache = self.loaded_spawn_graph.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(snapshot) = cache.as_ref().filter(|snapshot| snapshot.revision == revision) {
            return Arc::clone(snapshot);
        }
        let mut registries = HashMap::new();
        let mut parents = HashMap::new();
        for thread in threads.values() {
            let registry = thread.codex.session.services.agent_control.registry();
            registries.entry(Arc::as_ptr(registry) as usize).or_insert_with(|| {
                parents.extend(registry.known_spawn_edges().into_iter().map(|(parent, child)| (child, parent)));
                Arc::downgrade(registry)
            });
        }
        for (child, thread) in threads.iter() {
            if !thread.session_source.is_internal()
                && let SessionSource::SubAgent(SubAgentSource::ThreadSpawn { parent_thread_id, .. }) =
                    &thread.session_source
            {
                // Loaded source takes precedence over retained registry entries.
                parents.insert(*child, *parent_thread_id);
            }
        }
        let mut children = HashMap::<ThreadId, Vec<ThreadId>>::new();
        for (&child, &parent) in &parents {
            children.entry(parent).or_default().push(child);
        }
        let snapshot = Arc::new(LoadedSpawnGraph { revision, registries, parents, children });
        // A registry can mutate independently of the loaded thread map.
        if self.spawn_graph_revision.load(Ordering::Acquire) == revision {
            *cache = Some(Arc::clone(&snapshot));
        }
        snapshot
    }

    async fn agent_subtree_children(
        &self,
        root: ThreadId,
        extra_registry: Option<&Arc<AgentRegistry>>,
        use_durable_graph: bool,
    ) -> CodexResult<HashMap<ThreadId, Vec<ThreadId>>> {
        let graph = self.loaded_spawn_graph().await;
        // Known children shadow extra edges even if their current parent has
        // moved outside this subtree.
        let extra = extra_registry
            .filter(|registry| {
                // Most callers are themselves loaded. Their registry already
                // contributed to the snapshot; do not copy its whole edge map.
                !graph.registries.get(&(Arc::as_ptr(registry) as usize))
                    .is_some_and(|known| known.as_ptr() == Arc::as_ptr(registry))
            })
            .map(|registry| registry.known_spawn_edges())
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, child)| !graph.parents.contains_key(child))
            .map(|(parent, child)| (child, parent))
            .collect::<HashMap<_, _>>();
        let mut extra_children = HashMap::<_, Vec<_>>::new();
        for (child, parent) in extra {
            extra_children.entry(parent).or_default().push(child);
        }
        let mut children = HashMap::<ThreadId, Vec<ThreadId>>::new();
        if use_durable_graph && let Some(store) = self.agent_graph_store() {
            let edges = store.list_indexed_reconciled_thread_spawn_edges(
                root, &graph.children, &extra_children,
            )
                .await
                .map_err(|err| CodexErr::Fatal(format!(
                    "failed to reconcile thread-spawn descendants: {err}"
                )))?;
            for (parent, child) in edges {
                children.entry(parent).or_default().push(child);
            }
            return Ok(children);
        }
        let mut visited = HashSet::from([root]);
        let mut pending = vec![root];
        while let Some(parent) = pending.pop() {
            for &child in graph.children.get(&parent).into_iter().flatten()
                .chain(extra_children.get(&parent).into_iter().flatten())
            {
                if visited.insert(child) {
                    children.entry(parent).or_default().push(child);
                    pending.push(child);
                }
            }
        }
        Ok(children)
    }

    fn agent_subtree_levels(
        root: ThreadId,
        mut children: HashMap<ThreadId, Vec<ThreadId>>,
    ) -> impl Iterator<Item = Vec<ThreadId>> {
        let mut seen = HashSet::from([root]);
        let mut level = vec![root];
        std::iter::from_fn(move || {
            if level.is_empty() {
                return None;
            }
            let current = std::mem::take(&mut level);
            for parent in &current {
                for child in children.remove(parent).unwrap_or_default() {
                    if seen.insert(child) {
                        level.push(child);
                    }
                }
            }
            Some(current)
        })
    }

    /// List parent-child edges for currently loaded thread-spawn agents.
    pub(crate) async fn list_live_thread_spawn_edges(&self) -> Vec<(ThreadId, ThreadId)> {
        self.threads
            .read()
            .await
            .iter()
            .filter_map(|(thread_id, thread)| {
                if thread.session_source.is_internal() {
                    return None;
                }
                match &thread.session_source {
                    SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                        parent_thread_id,
                        ..
                    }) => Some((*parent_thread_id, *thread_id)),
                    _ => None,
                }
            })
            .collect()
    }

    /// Fetch a thread by ID or return ThreadNotFound.
    pub(crate) async fn get_thread(&self, thread_id: ThreadId) -> CodexResult<Arc<CodexThread>> {
        let threads = self.threads.read().await;
        match threads.get(&thread_id) {
            Some(thread) if !thread.session_source.is_internal()
                && !self.removal_is_committed(thread_id) => Ok(thread.clone()),
            Some(_) | None => Err(CodexErr::ThreadNotFound(thread_id)),
        }
    }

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
    async fn legacy_worker_session_id(&self, mut thread: StoredThread) -> Option<SessionId> {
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

    pub(crate) async fn send_op_with_instance(
        &self,
        thread_id: ThreadId,
        op: Op,
    ) -> CodexResult<(Arc<CodexThread>, CodexResult<String>)> {
        let thread = self.get_thread(thread_id).await?;
        let result = self.send_op_to_instance(thread_id, &thread, op).await;
        Ok((thread, result))
    }

    pub(crate) async fn send_op_to_instance(
        &self,
        _thread_id: ThreadId,
        thread: &Arc<CodexThread>,
        op: Op,
    ) -> CodexResult<String> {
        thread.submit(op).await
    }

    pub(crate) async fn send_op_with_execution_guard(
        &self,
        thread_id: ThreadId,
        op: Op,
        execution_guard: Option<AgentExecutionGuard>,
    ) -> CodexResult<(Arc<CodexThread>, CodexResult<String>)> {
        let thread = self.get_thread(thread_id).await?;
        let result = thread
            .submit_with_preacquired_execution_guard(op, execution_guard)
            .await;
        Ok((thread, result))
    }

    /// Remove a thread from the manager by ID, returning it when present.
    pub(crate) async fn remove_thread(&self, thread_id: &ThreadId) -> Option<Arc<CodexThread>> {
        let _thread_registry_lease = self.acquire_thread_registry_lease(*thread_id).await;
        let removed = self.write_thread_map().await.remove(thread_id);
        if let Some(thread) = removed.as_ref() {
            self.forget_thread_created_instance_if_same(thread_id, thread);
        }
        removed
    }

    /// Remove a thread only when the currently loaded instance is the expected one.
    pub(crate) async fn remove_thread_if_same(
        &self,
        thread_id: &ThreadId,
        expected_thread: &Arc<CodexThread>,
    ) -> bool {
        self.remove_thread_if_same_with_cleanup(thread_id, expected_thread, || {})
            .await
    }

    /// Keep replacement publication fenced until the old instance's dependent state is retired.
    pub(crate) async fn cleanup_thread_if_absent(
        &self,
        thread_id: ThreadId,
        cleanup: impl FnOnce(),
    ) -> bool {
        let _lease = self.acquire_thread_registry_lease(thread_id).await;
        let threads = self.threads.read().await;
        if threads.contains_key(&thread_id) {
            return false;
        }
        cleanup();
        true
    }

    /// Keep replacement publication fenced until the old instance's dependent state is retired.
    pub(crate) async fn remove_thread_if_same_with_cleanup(
        &self,
        thread_id: &ThreadId,
        expected_thread: &Arc<CodexThread>,
        cleanup: impl FnOnce(),
    ) -> bool {
        let _thread_registry_lease = self.acquire_thread_registry_lease(*thread_id).await;
        let mut threads = self.write_thread_map().await;
        if !threads
            .get(thread_id)
            .is_some_and(|thread| Arc::ptr_eq(thread, expected_thread))
        {
            return false;
        }
        threads.remove(thread_id);
        self.forget_thread_created_instance_if_same(thread_id, expected_thread);
        drop(threads);
        cleanup();
        true
    }

    /// Commit dependent state only while the exact generation is still published.
    pub(crate) async fn with_current_thread_generation<T>(
        &self,
        thread_id: ThreadId,
        expected_thread: &Arc<CodexThread>,
        commit: impl FnOnce(&ThreadRegistryLease) -> T,
    ) -> Option<T> {
        let lease = self.acquire_thread_registry_lease(thread_id).await;
        let threads = self.threads.read().await;
        threads
            .get(&thread_id)
            .filter(|thread| Arc::ptr_eq(thread, expected_thread))
            .map(|_| commit(&lease))
    }

    async fn rollback_resumed_runtime(
        &self,
        thread_id: ThreadId,
        expected_thread: &Arc<CodexThread>,
        shutdown_if_detached: bool,
    ) -> CodexResult<bool> {
        if AgentControl::is_v2_resident_thread(expected_thread) {
            // Resuming publishes before setup completes. Other arbiters may
            // already have charged this exact generation. Neither detach nor
            // release those charges until teardown and persistence are proven.
            let retirement = tokio::time::timeout(
                RESUMED_THREAD_ROLLBACK_TIMEOUT,
                expected_thread.retire_stopped_generation(),
            )
            .await
            .map_err(|_| {
                CodexErr::Fatal(format!("resumed thread {thread_id} rollback is still retiring"))
            })??;
            return self
                .remove_stopped_thread_if_same(thread_id, expected_thread, &retirement, || {})
                .await;
        }

        let removed = self.remove_thread_if_same(&thread_id, expected_thread).await;
        if removed || shutdown_if_detached {
            expected_thread.codex.shutdown_and_wait_for_terminals().await?;
        }
        Ok(removed)
    }

    /// Remove a positively retired generation and reconcile its residency
    /// before a replacement can publish for the same ID.
    pub(crate) async fn remove_stopped_thread_if_same(
        &self,
        thread_id: ThreadId,
        expected_thread: &Arc<CodexThread>,
        retirement: &StoppedThreadRetirement,
        cleanup: impl FnOnce(),
    ) -> CodexResult<bool> {
        let lease = self.acquire_thread_registry_lease(thread_id).await;
        self.detach_stopped_thread_if_same(&lease, expected_thread, retirement, cleanup)
            .await
    }

    async fn detach_stopped_thread_if_same(
        &self,
        lease: &ThreadRegistryLease,
        expected_thread: &Arc<CodexThread>,
        retirement: &StoppedThreadRetirement,
        cleanup: impl FnOnce(),
    ) -> CodexResult<bool> {
        AgentControl::confirm_stopped_v2_residency(expected_thread)?;
        let thread_id = lease.entry.thread_id;
        let mut threads = self.write_thread_map().await;
        let removed = threads
            .get(&thread_id)
            .is_some_and(|current| Arc::ptr_eq(current, expected_thread));
        if removed {
            threads.remove(&thread_id);
            self.forget_thread_created_instance_if_same(&thread_id, expected_thread);
        }
        drop(threads);
        if removed {
            // A successful eviction transfers its own exact charge to a pending
            // slot before retiring any other arbiter's charge for this generation.
            cleanup();
        }
        // A genuine receipt authorizes clearing this generation's charges
        // even if another owner detached it first, never a replacement's.
        lease.retire_v2_residency(expected_thread);
        if removed
            && let StoppedThreadRetirement::ConfirmedAfterLoopFailure(failure) = retirement
        {
            warn!(%thread_id, failure = *failure, "retired stopped generation after independent shutdown confirmation");
        }
        Ok(removed)
    }

    async fn retire_thread_with_cleanup<F, Fut>(
        &self,
        thread_id: ThreadId,
        expected_thread: &Arc<CodexThread>,
        shutdown_timeout: Duration,
        allow_confirmed_loop_failure: bool,
        cleanup: F,
    ) -> CodexResult<bool>
    where
        F: FnOnce(bool, bool) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let is_current = self
            .threads
            .read()
            .await
            .get(&thread_id)
            .is_some_and(|current| Arc::ptr_eq(current, expected_thread));
        // Do not fence registry publication while waiting for accepted owners
        // or the writer. The final exact-instance check is under the lease.
        let retirement = if is_current {
            let proof = tokio::time::timeout(shutdown_timeout, async {
                if allow_confirmed_loop_failure {
                    let retirement = expected_thread.retire_stopped_generation().await?;
                    AgentControl::confirm_stopped_v2_residency(expected_thread)?;
                    Ok::<_, CodexErr>(retirement)
                } else {
                    expected_thread.confirm_orderly_retirement().await
                }
            })
            .await
            .map_err(|_| CodexErr::Fatal(format!("thread {thread_id} retirement is still pending")))??;
            Some(proof)
        } else {
            None
        };

        let lease = self.acquire_thread_registry_lease(thread_id).await;
        let (removed_expected, replacement) = {
            let mut threads = self.write_thread_map().await;
            match threads.get(&thread_id) {
                Some(current) if Arc::ptr_eq(current, expected_thread) => {
                    if retirement.is_none() {
                        return Err(CodexErr::Fatal(format!(
                            "thread {thread_id} is current but retirement is unconfirmed"
                        )));
                    }
                    threads.remove(&thread_id);
                    self.forget_thread_created_instance_if_same(&thread_id, expected_thread);
                    (true, None)
                }
                Some(current) => (false, Some(Arc::clone(current))),
                None => (false, None),
            }
        };
        if retirement.is_some() && AgentControl::is_v2_resident_thread(expected_thread) {
            lease.retire_v2_residency(expected_thread);
        }
        if removed_expected
            && let Some(StoppedThreadRetirement::ConfirmedAfterLoopFailure(failure)) = retirement
        {
            warn!(%thread_id, failure, "retired stopped generation after independent shutdown confirmation");
        }
        cleanup(removed_expected, replacement.is_some()).await;
        drop(lease);
        if let Some(replacement) = replacement {
            self.notify_thread_created(thread_id, &replacement).await;
            Ok(false)
        } else {
            Ok(true)
        }
    }

    async fn list_thread_created_ids(&self) -> Vec<ThreadId> {
        let threads = self.threads.read().await;
        let mut created_instances = self
            .thread_created_instances
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        created_instances.retain(|thread_id, notified_thread| {
            let Some(notified_thread) = notified_thread.upgrade() else {
                return false;
            };
            threads
                .get(thread_id)
                .is_some_and(|loaded_thread| Arc::ptr_eq(loaded_thread, &notified_thread))
        });
        created_instances.keys().copied()
            .filter(|thread_id| !self.removal_is_committed(*thread_id))
            .collect()
    }

    async fn acquire_thread_created_thread(
        &self,
        thread_id: ThreadId,
    ) -> Option<ThreadCreatedThreadGuard> {
        let thread_registry_lease = self.acquire_thread_registry_lease(thread_id).await;
        let loaded_thread = self.get_thread(thread_id).await.ok()?;
        let created_instances = self
            .thread_created_instances
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let notified_thread = created_instances
            .get(&thread_id)
            .and_then(std::sync::Weak::upgrade)
            .filter(|notified_thread| Arc::ptr_eq(notified_thread, &loaded_thread))?;
        drop(created_instances);
        Some(ThreadCreatedThreadGuard {
            thread_id,
            thread: notified_thread,
            _thread_registry_lease: thread_registry_lease,
        })
    }

    pub(crate) async fn acquire_thread_registry_lease(
        &self,
        thread_id: ThreadId,
    ) -> ThreadRegistryLease {
        // The entry stays alive while waiting as well as while holding the lock.
        let entry = self.thread_registry_leases.entry(thread_id);
        let guard = Arc::clone(&entry.lock).lock_owned().await;
        ThreadRegistryLease {
            _guard: guard,
            entry,
        }
    }

    fn forget_thread_created_instance_if_same(
        &self,
        thread_id: &ThreadId,
        expected_thread: &Arc<CodexThread>,
    ) {
        let mut created_instances = self
            .thread_created_instances
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if created_instances
            .get(thread_id)
            .and_then(std::sync::Weak::upgrade)
            .is_some_and(|notified_thread| Arc::ptr_eq(&notified_thread, expected_thread))
        {
            created_instances.remove(thread_id);
        }
    }

    pub(crate) async fn effective_multi_agent_version_for_spawn(
        &self,
        initial_history: &InitialHistory,
        session_source: Option<&SessionSource>,
        parent_thread_id: Option<ThreadId>,
        forked_from_thread_id: Option<ThreadId>,
        config: &Config,
    ) -> MultiAgentVersion {
        self.initial_multi_agent_version_for_spawn(
            initial_history,
            session_source,
            parent_thread_id,
            forked_from_thread_id,
        )
        .await
        .unwrap_or_else(|| config.multi_agent_version_from_features())
    }

    async fn initial_multi_agent_version_for_spawn(
        &self,
        initial_history: &InitialHistory,
        session_source: Option<&SessionSource>,
        parent_thread_id: Option<ThreadId>,
        forked_from_thread_id: Option<ThreadId>,
    ) -> Option<MultiAgentVersion> {
        let inherited_thread_id = match session_source {
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id, ..
            })) => Some(*parent_thread_id),
            _ => match initial_history {
                InitialHistory::Resumed(resumed) => Some(resumed.conversation_id),
                InitialHistory::Forked(_) => forked_from_thread_id.or(parent_thread_id),
                InitialHistory::New | InitialHistory::Cleared => parent_thread_id,
            },
        };
        let inherited_multi_agent_version = match inherited_thread_id {
            Some(thread_id) => self
                .get_thread(thread_id)
                .await
                .ok()
                .and_then(|thread| thread.multi_agent_version()),
            None => None,
        };
        resolve_multi_agent_version(initial_history, inherited_multi_agent_version)
    }

    /// Resolves the provider snapshot for a newly spawned runtime.
    ///
    /// Loads a fresh provider snapshot for:
    /// - fresh root threads;
    /// - cold resumes;
    /// - root forks.
    ///
    /// Uses an existing snapshot for:
    /// - subagents, which inherit from their parent without invoking the
    ///   provider;
    /// - running resumes and compaction paths, which retain the live session.
    ///
    /// Provider warnings only apply to fresh loads. A child cannot silently
    /// replace an unavailable inherited snapshot with an empty instruction set.
    async fn user_instructions_for_spawn(
        &self,
        initial_history: &InitialHistory,
        session_source: &SessionSource,
        parent_thread_id: Option<ThreadId>,
        forked_from_thread_id: Option<ThreadId>,
    ) -> CodexResult<LoadedUserInstructions> {
        let is_root_agent = !session_source.is_non_root_agent();
        if is_root_agent {
            return Ok(self
                .user_instructions_provider
                .load_user_instructions()
                .await);
        }

        if let InitialHistory::Resumed(resumed) = initial_history
            && let Some(graph) = self.agent_graph_store()
            && let Some(snapshot) = graph.thread_spawn_instruction_snapshot(resumed.conversation_id)
                .await.map_err(|error| CodexErr::InvalidRequest(format!(
                    "child instruction recovery is blocked: failed to read inherited snapshot ({error})"
                )))?
        {
            return Ok(LoadedUserInstructions {
                instructions: restore_inherited_user_instructions(&snapshot)?,
                warnings: Vec::new(),
            });
        }

        // On legacy resumes without a durable snapshot, prefer the creation
        // owner from rollout history. The current routing parent may have
        // changed since the child first inherited its instructions.
        let inherited_thread_id = initial_history
            .get_resumed_session_sources()
            .and_then(|(source, _)| source.parent_thread_id())
            .or_else(|| initial_history.get_resumed_parent_thread_id())
            .or_else(|| {
                session_source
                    .parent_thread_id()
                    .or(parent_thread_id)
                    .or(forked_from_thread_id)
            });
        let instructions = match inherited_thread_id {
            // The spawn path retains only thread IDs, so look up the live
            // runtime again here to inherit its user instructions.
            Some(thread_id) => self.get_thread(thread_id).await.map_err(|error| {
                if matches!(initial_history, InitialHistory::Resumed(_))
                    && matches!(error, CodexErr::ThreadNotFound(_))
                {
                    return CodexErr::ResumeParentNotLoaded(thread_id);
                }
                CodexErr::InvalidRequest(format!(
                    "child instruction recovery is blocked: parent {thread_id} must be loaded before resuming its child ({error})"
                ))
            })?.codex.session.user_instructions().await,
            None => return Err(CodexErr::InvalidRequest(
                "child instruction recovery is blocked: inherited instruction owner is unknown".to_string(),
            )),
        };
        Ok(LoadedUserInstructions {
            instructions,
            warnings: Vec::new(),
        })
    }

    async fn inherited_originator_for_parent_thread(
        &self,
        session_source: &SessionSource,
        parent_thread_id: Option<ThreadId>,
        forked_from_thread_id: Option<ThreadId>,
    ) -> Option<String> {
        let inherited_thread_id = match session_source {
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id, ..
            }) => Some(*parent_thread_id),
            _ => parent_thread_id.or(forked_from_thread_id),
        };
        let thread = self.get_thread(inherited_thread_id?).await.ok()?;
        let originator = thread.config_snapshot().await.originator;
        (!originator.is_empty()).then_some(originator)
    }

    async fn effective_originator(
        &self,
        initial_history: &InitialHistory,
        metrics_service_name: Option<&str>,
        session_source: &SessionSource,
        parent_thread_id: Option<ThreadId>,
        forked_from_thread_id: Option<ThreadId>,
    ) -> String {
        let persisted_originator = initial_history.get_session_originator();
        let inherited_originator = match initial_history {
            InitialHistory::New | InitialHistory::Cleared => {
                self.inherited_originator_for_parent_thread(
                    session_source,
                    parent_thread_id,
                    forked_from_thread_id,
                )
                .await
            }
            InitialHistory::Forked(_) if persisted_originator.is_none() => {
                self.inherited_originator_for_parent_thread(
                    session_source,
                    parent_thread_id,
                    forked_from_thread_id,
                )
                .await
            }
            InitialHistory::Resumed(_) | InitialHistory::Forked(_) => None,
        };

        let env_originator = std::env::var(CODEX_INTERNAL_ORIGINATOR_OVERRIDE_ENV_VAR)
            .is_ok()
            .then(|| originator().value);
        effective_originator_value(
            metrics_service_name,
            env_originator,
            persisted_originator,
            inherited_originator,
            originator().value,
        )
    }

    /// Spawn a new thread with no history using a provided config.
    pub(crate) async fn spawn_new_thread(
        &self,
        config: Config,
        agent_control: AgentControl,
    ) -> CodexResult<NewThread> {
        Box::pin(self.spawn_new_thread_with_source(
            config,
            agent_control,
            self.session_source.clone(),
            /*parent_thread_id*/ None,
            /*forked_from_thread_id*/ None,
            /*thread_source*/ None,
            /*metrics_service_name*/ None,
            /*inherited_environments*/ None,
            /*inherited_exec_policy*/ None,
            /*environments*/ None,
        ))
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn spawn_new_thread_with_source(
        &self,
        config: Config,
        agent_control: AgentControl,
        session_source: SessionSource,
        parent_thread_id: Option<ThreadId>,
        forked_from_thread_id: Option<ThreadId>,
        thread_source: Option<ThreadSource>,
        metrics_service_name: Option<String>,
        inherited_environments: Option<TurnEnvironmentSnapshot>,
        inherited_exec_policy: Option<Arc<crate::exec_policy::ExecPolicyManager>>,
        environments: Option<Vec<TurnEnvironmentSelection>>,
    ) -> CodexResult<NewThread> {
        let environments = environments.unwrap_or_else(|| {
            default_thread_environment_selections(self.environment_manager.as_ref(), &config.cwd)
        });
        Box::pin(self.spawn_thread_with_source(
            config,
            InitialHistory::New,
            DiagnosticOrigins::new(),
            /*history_mode*/ None,
            /*allow_provider_model_fallback*/ false,
            Arc::clone(&self.auth_manager),
            agent_control,
            session_source,
            parent_thread_id,
            forked_from_thread_id,
            thread_source,
            Vec::new(),
            metrics_service_name,
            inherited_environments,
            inherited_exec_policy,
            /*parent_trace*/ None,
            environments,
            /*thread_extension_init*/ ExtensionDataInit::default(),
            /*supports_openai_form_elicitation*/ false,
            /*user_shell_override*/ None,
            /*resume_setup*/ None,
        ))
        .await
    }

    async fn restore_reconstructed_runtime_settings(
        &self,
        new_thread: &NewThread,
        settings: &PersistedThreadSettings,
        explicit_overrides: PersistedThreadSettingsOverrideMask,
        persist_snapshot: bool,
    ) -> CodexResult<()> {
        let current = new_thread.thread.config_snapshot().await;
        let collaboration_mode = settings.collaboration_mode.as_ref().map(|mode| {
            mode.with_updates(
                explicit_overrides.model.then(|| current.model.clone()),
                explicit_overrides
                    .reasoning_effort
                    .then(|| current.reasoning_effort.clone()),
                /*developer_instructions*/ None,
            )
        });
        if collaboration_mode.is_some() || settings.windows_sandbox_level.is_some() {
            new_thread
                .thread
                .codex
                .session
                .update_settings(SessionSettingsUpdate {
                    collaboration_mode,
                    windows_sandbox_level: settings.windows_sandbox_level,
                    ..Default::default()
                })
                .await
                .map_err(invalid_reconstructed_setting)?;
        }
        if persist_snapshot {
            new_thread
                .thread
                .codex
                .session
                .persist_thread_settings_snapshot()
                .await?;
        }
        if tracing::enabled!(target: "codex_app_server::desktop_benchmark", tracing::Level::DEBUG) {
            let effective = new_thread.thread.config_snapshot().await;
            tracing::debug!(target: "codex_app_server::desktop_benchmark",
                kdr_desktop_event = "reconstructed_runtime_settings",
                "KDR_RUNTIME_SETTINGS_V1 {}", serde_json::json!({
                    "schema": 1,
                    "thread_id": new_thread.thread_id.to_string(),
                    "windows_sandbox_level": effective.windows_sandbox_level,
                    "reasoning_effort": effective.reasoning_effort,
                }));
        }
        Ok(())
    }

    pub(crate) async fn resume_thread_with_history_with_source(
        self: &Arc<Self>,
        options: ResumeThreadWithHistoryOptions,
    ) -> CodexResult<NewThread> {
        let owner = Arc::clone(self);
        tokio::spawn(async move { owner.resume_child_owned(options).await })
            .await
            .map_err(|error| CodexErr::Fatal(format!("child resume owner failed: {error}")))?
    }

    async fn resume_child_owned(
        &self,
        options: ResumeThreadWithHistoryOptions,
    ) -> CodexResult<NewThread> {
        let ResumeThreadWithHistoryOptions {
            config,
            initial_history,
            agent_control,
            session_source,
            parent_thread_id,
        } = options;
        let resume_entry = match &initial_history {
            InitialHistory::Resumed(resumed) => Some(self.resume_leases.entry(resumed.conversation_id)),
            _ => None,
        };
        let _resume_guard = match resume_entry.as_ref() {
            Some(entry) => Some(entry.lock.lock().await),
            None => None,
        };
        // Restore the child's persisted identity and settings, not the sender's.
        let persisted = resolve_persisted_thread_settings(
            &initial_history,
            &mut ThreadSettingsReconstruction::default(),
        );
        let config = apply_reconstructed_settings_to_config_async(config, &persisted).await?;
        if !tokio::fs::metadata(config.cwd.as_path())
            .await
            .map(|m| m.is_dir())
            .unwrap_or(false)
        {
            return Err(CodexErr::InvalidRequest(format!(
                "child workspace is unavailable: {}",
                config.cwd.display(),
            )));
        }
        let environments = persisted
            .environments
            .as_ref()
            .map(|settings| settings.environments.clone())
            // Legacy histories have no saved selection; only those use defaults.
            .unwrap_or_else(|| {
                default_thread_environment_selections(
                    self.environment_manager.as_ref(),
                    &config.cwd,
                )
            });
        let mut seen = HashSet::new();
        for selection in &environments {
            if !seen.insert(&selection.environment_id)
                || self
                    .environment_manager
                    .get_environment(&selection.environment_id)
                    .is_none()
            {
                return Err(CodexErr::InvalidRequest(format!(
                    "invalid persisted child environment `{}`",
                    selection.environment_id,
                )));
            }
        }
        let thread_source = initial_history.get_resumed_thread_source();
        Box::pin(self.spawn_thread_with_source(
            config,
            initial_history,
            DiagnosticOrigins::new(),
            /*history_mode*/ None,
            /*allow_provider_model_fallback*/ false,
            Arc::clone(&self.auth_manager),
            agent_control,
            session_source,
            parent_thread_id,
            /*forked_from_thread_id*/ None,
            thread_source,
            Vec::new(),
            /*metrics_service_name*/ None,
            /*inherited_environments*/ None,
            /*inherited_exec_policy*/ None,
            /*parent_trace*/ None,
            environments,
            /*thread_extension_init*/ ExtensionDataInit::default(),
            /*supports_openai_form_elicitation*/ false,
            /*user_shell_override*/ None,
            Some(ResumedRuntimeSetup {
                settings: persisted,
                explicit_overrides: PersistedThreadSettingsOverrideMask::default(),
                recover_descendants: false,
            }),
        ))
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn fork_thread_with_source(
        &self,
        config: Config,
        initial_history: InitialHistory,
        fork_origins: DiagnosticOrigins,
        agent_control: AgentControl,
        session_source: SessionSource,
        thread_source: Option<ThreadSource>,
        parent_thread_id: Option<ThreadId>,
        forked_from_thread_id: Option<ThreadId>,
        inherited_environments: Option<TurnEnvironmentSnapshot>,
        inherited_exec_policy: Option<Arc<crate::exec_policy::ExecPolicyManager>>,
        environments: Option<Vec<TurnEnvironmentSelection>>,
        thread_extension_init: ExtensionDataInit,
    ) -> CodexResult<NewThread> {
        let environments = environments.unwrap_or_else(|| {
            default_thread_environment_selections(self.environment_manager.as_ref(), &config.cwd)
        });
        Box::pin(self.spawn_thread_with_source(
            config,
            initial_history,
            fork_origins,
            /*history_mode*/ None,
            /*allow_provider_model_fallback*/ false,
            Arc::clone(&self.auth_manager),
            agent_control,
            session_source,
            parent_thread_id,
            forked_from_thread_id,
            thread_source,
            Vec::new(),
            /*metrics_service_name*/ None,
            inherited_environments,
            inherited_exec_policy,
            /*parent_trace*/ None,
            environments,
            thread_extension_init,
            /*supports_openai_form_elicitation*/ false,
            /*user_shell_override*/ None,
            /*resume_setup*/ None,
        ))
        .await
    }

    /// Spawn a new thread with optional history and register it with the manager.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn spawn_thread(
        &self,
        config: Config,
        initial_history: InitialHistory,
        fork_origins: DiagnosticOrigins,
        auth_manager: Arc<AuthManager>,
        agent_control: AgentControl,
        parent_thread_id: Option<ThreadId>,
        forked_from_thread_id: Option<ThreadId>,
        thread_source: Option<ThreadSource>,
        dynamic_tools: Vec<codex_protocol::dynamic_tools::DynamicToolSpec>,
        metrics_service_name: Option<String>,
        parent_trace: Option<W3cTraceContext>,
        environments: Vec<TurnEnvironmentSelection>,
        thread_extension_init: ExtensionDataInit,
        supports_openai_form_elicitation: bool,
        user_shell_override: Option<crate::shell::Shell>,
    ) -> CodexResult<NewThread> {
        Box::pin(self.spawn_thread_with_source(
            config,
            initial_history,
            fork_origins,
            /*history_mode*/ None,
            /*allow_provider_model_fallback*/ false,
            auth_manager,
            agent_control,
            self.session_source.clone(),
            parent_thread_id,
            forked_from_thread_id,
            thread_source,
            dynamic_tools,
            metrics_service_name,
            /*inherited_environments*/ None,
            /*inherited_exec_policy*/ None,
            parent_trace,
            environments,
            thread_extension_init,
            supports_openai_form_elicitation,
            user_shell_override,
            /*resume_setup*/ None,
        ))
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn spawn_thread_with_source(
        &self,
        mut config: Config,
        initial_history: InitialHistory,
        fork_origins: DiagnosticOrigins,
        history_mode: Option<ThreadHistoryMode>,
        allow_provider_model_fallback: bool,
        auth_manager: Arc<AuthManager>,
        mut agent_control: AgentControl,
        mut session_source: SessionSource,
        mut parent_thread_id: Option<ThreadId>,
        forked_from_thread_id: Option<ThreadId>,
        thread_source: Option<ThreadSource>,
        dynamic_tools: Vec<codex_protocol::dynamic_tools::DynamicToolSpec>,
        metrics_service_name: Option<String>,
        inherited_environments: Option<TurnEnvironmentSnapshot>,
        inherited_exec_policy: Option<Arc<crate::exec_policy::ExecPolicyManager>>,
        parent_trace: Option<W3cTraceContext>,
        environments: Vec<TurnEnvironmentSelection>,
        thread_extension_init: ExtensionDataInit,
        supports_openai_form_elicitation: bool,
        user_shell_override: Option<crate::shell::Shell>,
        resume_setup: Option<ResumedRuntimeSetup>,
    ) -> CodexResult<NewThread> {
        let is_resumed_thread = matches!(&initial_history, InitialHistory::Resumed(_));
        let rollback_persistence_on_finalize_error = !is_resumed_thread && !config.ephemeral;
        if let InitialHistory::Resumed(resumed) = &initial_history {
            let thread_registry_lease = self
                .acquire_thread_registry_lease(resumed.conversation_id)
                .await;
            let stopped_thread = {
                let threads = self.write_thread_map().await;
                let thread = threads.get(&resumed.conversation_id).cloned();
                match thread {
                    Some(thread) if thread.is_running() => {
                        if let Some(requested_rollout_path) = resumed.rollout_path.as_deref()
                            && thread.rollout_path().as_deref() != Some(requested_rollout_path)
                        {
                            return Err(CodexErr::InvalidRequest(format!(
                                "thread {} is already running with a different rollout path",
                                resumed.conversation_id
                            )));
                        }
                        return Ok(NewThread {
                            thread_id: resumed.conversation_id,
                            session_configured: thread.session_configured(),
                            thread,
                            was_already_running: true,
                        });
                    }
                    thread => thread,
                }
            };
            if let Some(thread) = stopped_thread {
                // A closed event stream is not proof that accepted effects or
                // durable writers have stopped. Retain registration while the
                // exact instance drains; never wait with the global map locked.
                let retirement = thread.retire_stopped_generation().await?;
                self.detach_stopped_thread_if_same(
                    &thread_registry_lease,
                    &thread,
                    &retirement,
                    || {},
                )
                .await?;
                let late_reason = match retirement {
                    StoppedThreadRetirement::Orderly => None,
                    StoppedThreadRetirement::ConfirmedAfterDeadline => Some("a shutdown deadline"),
                    StoppedThreadRetirement::ConfirmedAfterLoopFailure(_) => Some("a session loop failure"),
                };
                if let Some(reason) = late_reason {
                    // This caller reconstructed history and settings before the
                    // drain. Retry with a fresh read instead of replaying it.
                    return Err(CodexErr::InvalidRequest(format!(
                        "stopped thread {} retired after {reason}; retry resume to reload persisted history",
                        resumed.conversation_id,
                    )));
                }
            }
        }
        if parent_thread_id.is_none()
            && let InitialHistory::Resumed(resumed) = &initial_history
            && let Ok(stored) = self
                .read_stored_thread(codex_thread_store::ReadThreadParams {
                    thread_id: resumed.conversation_id,
                    include_archived: true,
                    include_history: false,
                })
                .await
        {
            if let Some(current_parent) = stored.parent_thread_id {
                parent_thread_id = Some(current_parent);
                if let SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                    parent_thread_id, ..
                }) = &mut session_source
                {
                    *parent_thread_id = current_parent;
                }
            }
            // A legacy child header decodes a missing session ID as its own
            // thread ID. A directly resumed child has no root-bound controller
            // to supply the fallback that the root-mediated loader uses.
            if matches!(
                session_source,
                SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. })
            ) && !resumed.history.iter().find_map(|item| match item {
                RolloutItem::SessionMeta(line) => Some(line.meta.session_id),
                _ => None,
            }).is_some_and(|id| id != SessionId::from(resumed.conversation_id))
                && let Some(session_id) = self.legacy_worker_session_id(stored).await
            {
                agent_control.restore_session_id(session_id);
            }
        }
        let user_instructions = self
            .user_instructions_for_spawn(&initial_history, &session_source, parent_thread_id, forked_from_thread_id)
            .await?;
        let tracked_session_source = session_source.clone();
        let multi_agent_version = self
            .initial_multi_agent_version_for_spawn(
                &initial_history,
                Some(&session_source),
                parent_thread_id,
                forked_from_thread_id,
            )
            .await;
        let originator = self
            .effective_originator(
                &initial_history,
                metrics_service_name.as_deref(),
                &session_source,
                parent_thread_id,
                forked_from_thread_id,
            )
            .await;
        let models_manager = models_manager_for_config(
            &self.models_manager,
            &self.models_manager_provider_id,
            &self.models_manager_provider,
            &config,
            Arc::clone(&auth_manager),
        );
        if Arc::ptr_eq(&models_manager, &self.models_manager)
            && config.model_catalog != self.startup_model_catalog
        {
            let effective_catalog = match &self.startup_model_catalog_path {
                Some(path) => format!("the startup snapshot of `{path}`"),
                None if self.startup_model_catalog.is_some() => "the startup catalog snapshot".to_owned(),
                None => "the provider's default catalog".to_owned(),
            };
            config.startup_warnings.push(format!(
                "The thread's `model_catalog_json` override was not applied; this thread uses {effective_catalog}."
            ));
        }
        let CodexSpawnOk {
            codex, thread_id, ..
        } = Box::pin(Codex::spawn_with_fork_origins(CodexSpawnArgs {
            config,
            allow_provider_model_fallback,
            user_instructions,
            installation_id: self.installation_id.clone(),
            auth_manager,
            models_manager,
            environment_manager: Arc::clone(&self.environment_manager),
            skills_service: Arc::clone(&self.skills_service),
            plugins_manager: Arc::clone(&self.plugins_manager),
            mcp_manager: Arc::clone(&self.mcp_manager),
            code_mode_session_provider: Arc::clone(&self.code_mode_session_provider),
            extensions: Arc::clone(&self.extensions),
            conversation_history: initial_history,
            requested_history_mode: history_mode,
            session_source,
            forked_from_thread_id,
            parent_thread_id,
            thread_source,
            originator,
            agent_control,
            dynamic_tools,
            metrics_service_name,
            inherited_environments,
            inherited_exec_policy,
            user_shell_override,
            parent_trace,
            environment_selections: environments,
            thread_extension_init,
            supports_openai_form_elicitation,
            analytics_events_client: self.analytics_events_client.clone(),
            thread_store: Arc::clone(&self.thread_store),
            attestation_provider: self.attestation_provider.clone(),
            inherited_multi_agent_version: multi_agent_version,
        }, fork_origins))
        .await?;
        let new_thread = self
            .finalize_thread_spawn(
                codex,
                thread_id,
                tracked_session_source,
                rollback_persistence_on_finalize_error,
                resume_setup,
            )
            .await?;
        if is_resumed_thread {
            new_thread.thread.emit_thread_resume_lifecycle().await;
        }
        Ok(new_thread)
    }

    async fn finalize_thread_spawn(
        &self,
        codex: Codex,
        thread_id: ThreadId,
        session_source: SessionSource,
        rollback_persistence_on_error: bool,
        resume_setup: Option<ResumedRuntimeSetup>,
    ) -> CodexResult<NewThread> {
        let event = match codex.next_event().await {
            Ok(event) => event,
            Err(err) => {
                if let Err(shutdown_err) = codex.shutdown_and_wait_for_terminals().await {
                    warn!("failed to shut down unregistered thread {thread_id}: {shutdown_err}");
                }
                if rollback_persistence_on_error {
                    rollback_created_thread_persistence(&self.thread_store, thread_id).await;
                }
                return Err(err);
            }
        };
        let session_configured = match event {
            Event {
                id,
                msg: EventMsg::SessionConfigured(session_configured),
            } if id == INITIAL_SUBMIT_ID => session_configured,
            _ => {
                if let Err(err) = codex.shutdown_and_wait_for_terminals().await {
                    warn!("failed to shut down unregistered thread {thread_id}: {err}");
                }
                if rollback_persistence_on_error {
                    rollback_created_thread_persistence(&self.thread_store, thread_id).await;
                }
                return Err(CodexErr::SessionConfiguredNotFirstEvent);
            }
        };

        let thread = Arc::new(CodexThread::new(
            codex,
            session_configured.clone(),
            session_configured.rollout_path.clone(),
            session_source,
        ));
        let new_thread = NewThread {
            thread_id,
            thread: Arc::clone(&thread),
            session_configured,
            was_already_running: false,
        };
        if let Some(setup) = resume_setup {
            let restored = async {
                // Historical resume is runtime-only until the first turn.
                self.restore_reconstructed_runtime_settings(
                    &new_thread, &setup.settings, setup.explicit_overrides, false,
                ).await?;
                if setup.recover_descendants
                    && thread.multi_agent_version() == Some(MultiAgentVersion::V2)
                    && thread.session_source.parent_thread_id().is_none()
                {
                    let control = &thread.codex.session.services.agent_control;
                    control.register_session_root(thread_id, None);
                    control.restore_cold_descendants(thread_id).await?;
                }
                Ok::<_, CodexErr>(())
            }.await;
            if let Err(error) = restored {
                if let Err(shutdown_error) = thread.codex.shutdown_and_wait_for_terminals().await {
                    warn!(%thread_id, %shutdown_error, "failed to shut down unpublished resumed thread");
                }
                return Err(error);
            }
        }

        let removal_blocked;
        let agent_close_blocked;
        {
            let _thread_registry_lease = self.acquire_thread_registry_lease(thread_id).await;
            let mut threads = self.write_thread_map().await;
            {
                let removing = self.removing_threads.lock().unwrap_or_else(PoisonError::into_inner);
                removal_blocked = removing.contains_key(&thread_id)
                    || thread.session_source.parent_thread_id().is_some_and(|parent| removing.contains_key(&parent));
            }
            agent_close_blocked = thread.codex.session.services.agent_control.registry()
                .is_closing_agent_or_parent(thread_id, thread.session_source.parent_thread_id());
            if !removal_blocked && !agent_close_blocked
                && let std::collections::hash_map::Entry::Vacant(e) = threads.entry(thread_id)
            {
                if thread.multi_agent_version() == Some(MultiAgentVersion::V2) {
                    thread
                        .codex
                        .session
                        .services
                        .agent_control
                        .remember_input_queue(
                            thread_id,
                            Arc::clone(&thread.codex.session.input_queue),
                        );
                }
                e.insert(Arc::clone(&thread));
                return Ok(new_thread);
            }
        }

        if let Err(err) = thread.codex.shutdown_and_wait_for_terminals().await {
            warn!("failed to shut down duplicate thread {thread_id}: {err}");
        }
        if removal_blocked {
            if rollback_persistence_on_error {
                rollback_created_thread_persistence(&self.thread_store, thread_id).await;
            }
            return Err(CodexErr::InvalidRequest(format!(
                "thread {thread_id} or its parent is being deleted"
            )));
        }
        if agent_close_blocked {
            if rollback_persistence_on_error {
                rollback_created_thread_persistence(&self.thread_store, thread_id).await;
            }
            return Err(CodexErr::InvalidRequest(format!(
                "agent {thread_id} or its parent is closing"
            )));
        }
        Err(CodexErr::InvalidRequest(format!(
            "thread {thread_id} is already running"
        )))
    }

    pub(crate) async fn notify_thread_created(
        &self,
        thread_id: ThreadId,
        thread: &Arc<CodexThread>,
    ) {
        let _thread_registry_lease = self.acquire_thread_registry_lease(thread_id).await;
        let threads = self.threads.read().await;
        if !threads
            .get(&thread_id)
            .is_some_and(|loaded_thread| Arc::ptr_eq(loaded_thread, thread))
        {
            return;
        }
        self.thread_created_instances
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(thread_id, Arc::downgrade(thread));
        let _ = self.thread_created_tx.send(thread_id);
    }

}

fn stored_thread_to_initial_history(
    stored_thread: StoredThread,
    rollout_path: Option<PathBuf>,
) -> CodexResult<InitialHistory> {
    let thread_id = stored_thread.thread_id;
    let history = stored_thread.history.ok_or_else(|| {
        CodexErr::Fatal(format!(
            "thread {thread_id} did not include persisted history"
        ))
    })?;
    Ok(InitialHistory::Resumed(ResumedHistory {
        conversation_id: thread_id,
        history: Arc::new(history.items),
        rollout_path: rollout_path.or(stored_thread.rollout_path),
        diagnostic_origins: history.diagnostic_origins,
    }))
}

fn thread_store_rollout_read_error(err: ThreadStoreError) -> CodexErr {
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

fn thread_store_metadata_update_error(thread_id: ThreadId, err: ThreadStoreError) -> CodexErr {
    match err {
        ThreadStoreError::ThreadNotFound { thread_id } => CodexErr::ThreadNotFound(thread_id),
        ThreadStoreError::InvalidRequest { message } => CodexErr::InvalidRequest(message),
        ThreadStoreError::Unsupported { operation } => CodexErr::UnsupportedOperation(format!(
            "thread metadata update is not supported by this store: {operation}"
        )),
        ThreadStoreError::GitCompatibilityPending {
            thread_id,
            intent_id,
            outcome_unknown,
        } => CodexErr::GitCompatibilityPending {
            thread_id,
            intent_id,
            outcome_unknown,
        },
        err => CodexErr::Fatal(format!(
            "failed to update thread metadata {thread_id}: {err}"
        )),
    }
}

