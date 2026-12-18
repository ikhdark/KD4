use crate::SkillsService;
mod agent_tree;
mod registry;
mod retirement;
mod settings;
mod spawn;
mod startup;

use registry::ThreadRegistryLeases;
use settings::apply_reconstructed_settings_to_config_async;
pub(crate) use settings::capture_inherited_user_instructions;
use settings::invalid_reconstructed_setting;
use settings::remove_explicit_overrides_and_retarget_roots;
use settings::resolve_persisted_thread_settings;

mod fork_history;
mod removal;
use crate::agent::AgentControl;
use crate::agent::AgentRegistry;
use crate::attestation::AttestationProvider;
use crate::codex_thread::CodexThread;
use crate::codex_thread::StoppedThreadRetirement;
use crate::config::Config;
use crate::mcp::McpManager;
use crate::session::Codex;
use crate::tasks::InterruptedTurnHistoryMarker;
use codex_agent_graph_store::AgentGraphStore;
use codex_agent_graph_store::LocalAgentGraphStore;
use codex_analytics::AnalyticsEventsClient;
use codex_code_mode::CodeModeSessionProvider;
use codex_code_mode::ProcessOwnedCodeModeSessionProvider;
use codex_core_plugins::PluginsManager;
use codex_exec_server::EnvironmentManager;
use codex_extension_api::ExtensionDataInit;
use codex_extension_api::ExtensionRegistry;
use codex_extension_api::UserInstructionsProvider;
use codex_login::AuthManager;
use codex_model_provider::create_model_provider;
use codex_models_manager::manager::SharedModelsManager;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::persisted_thread_settings::PersistedThreadSettings;
use codex_protocol::persisted_thread_settings::PersistedThreadSettingsOverrideMask;
use codex_protocol::protocol::DiagnosticOrigins;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::InitialHistory;
use codex_protocol::protocol::McpServerRefreshConfig;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ResumedHistory;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::SessionConfiguredEvent;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::protocol::W3cTraceContext;
use codex_rollout::state_integration::StateDbHandle;
use codex_thread_store::LocalThreadStore;
use codex_thread_store::LocalThreadStoreConfig;
use codex_thread_store::ReadThreadParams;
use codex_thread_store::StoredThread;
use codex_thread_store::ThreadMetadataPatch;
use codex_thread_store::ThreadStore;
use codex_thread_store::ThreadStoreError;
use codex_thread_store::UpdateThreadMetadataParams;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::Weak;
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::OwnedMutexGuard;
use tokio::sync::RwLock;
use tokio::sync::broadcast;
use tracing::warn;

use fork_history::fork_history_from_snapshot;
pub use fork_history::ForkSnapshot;
pub use fork_history::interrupted_fork_history_for_display;
pub(crate) use fork_history::resumed_rollout_unfinished_turn;

const THREAD_CREATED_CHANNEL_CAPACITY: usize = 1024;
const RESUMED_THREAD_ROLLBACK_TIMEOUT: Duration = Duration::from_secs(30);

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

struct ThreadRegistryLeaseEntry {
    thread_id: ThreadId,
    lock: Arc<AsyncMutex<()>>,
    registry: Weak<ThreadRegistryLeases>,
    v2_residency_owners: std::sync::Mutex<Vec<Weak<dyn V2ResidencyOwner>>>,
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
    pub initial_history: InitialHistory,
    pub session_source: Option<SessionSource>,
    pub thread_source: Option<ThreadSource>,
    pub dynamic_tools: Vec<codex_protocol::dynamic_tools::DynamicToolSpec>,
    pub metrics_service_name: Option<String>,
    pub parent_trace: Option<W3cTraceContext>,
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

struct ResumedRuntimeSetup {
    settings: PersistedThreadSettings,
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
    environment_manager: Arc<EnvironmentManager>,
    skills_service: Arc<SkillsService>,
    plugins_manager: Arc<PluginsManager>,
    mcp_manager: Arc<McpManager>,
    code_mode_session_provider: Arc<dyn CodeModeSessionProvider>,
    extensions: Arc<ExtensionRegistry<Config>>,
    user_instructions_provider: Arc<dyn UserInstructionsProvider>,
    thread_store: Arc<LocalThreadStore>,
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
    create_model_provider(Some(auth_manager))
        .models_manager(config.codex_home.to_path_buf())
}

pub fn local_thread_store(config: &Config, state_db: Option<StateDbHandle>) -> Arc<LocalThreadStore> {
    Arc::new(
        LocalThreadStore::new(LocalThreadStoreConfig::from_config(config), state_db)
            .with_archive_retention()
            .with_git_compatibility_recovery(),
    )
}

pub(crate) async fn rollback_created_thread_persistence(
    thread_store: &LocalThreadStore,
    thread_id: ThreadId,
) -> bool {
    match thread_store.rollback_created_thread(thread_id).await {
        Ok(()) => true,
        Err(err) => {
            warn!("failed to remove local persistence for rolled-back thread {thread_id}: {err}");
            false
        }
    }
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
        thread_store: Arc<LocalThreadStore>,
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
            auth_manager.auth_mode(),
        ).for_session_source(&session_source));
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
                root_service_tiers: Default::default(),
                thread_registry_leases: Default::default(),
                resume_leases: Default::default(),
                thread_created_tx,
                thread_created_instances: std::sync::Mutex::new(HashMap::new()),
                removing_threads: Default::default(),
                models_manager: build_models_manager(config, auth_manager.clone()),
                environment_manager,
                skills_service,
                plugins_manager,
                mcp_manager,
                code_mode_session_provider: Arc::new(ProcessOwnedCodeModeSessionProvider::default()),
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

    pub fn get_models_manager(&self) -> SharedModelsManager {
        self.state.models_manager.clone()
    }

    pub async fn list_thread_ids(&self) -> Vec<ThreadId> {
        self.state.list_thread_ids().await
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
        self.state
            .thread_store
            .resolve_existing_rollout_path(thread_id, include_archived)
            .await
            .map_err(|err| stored_thread_read_error(thread_id, err))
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
            if actual_thread_id != thread_id {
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

    fn agent_control(&self, config: &Config) -> AgentControl {
        AgentControl::new(
            Arc::downgrade(&self.state),
            config.multi_agent_v2.child_capacity(),
        )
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

    pub(crate) fn agent_graph_store(&self) -> Option<Arc<dyn AgentGraphStore>> {
        self.agent_graph_store.clone()
    }

    pub(crate) async fn list_thread_ids(&self) -> Vec<ThreadId> {
        let threads = self.threads.read().await;
        let removing = self.removing_threads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        threads
            .keys()
            .filter(|thread_id| removing.get(*thread_id) != Some(&ThreadRemovalPhase::Committed))
            .copied()
            .collect()
    }

    fn removal_is_committed(&self, thread_id: ThreadId) -> bool {
        self.removing_threads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&thread_id)
            == Some(&ThreadRemovalPhase::Committed)
    }

    async fn write_thread_map(
        &self,
    ) -> tokio::sync::RwLockWriteGuard<'_, HashMap<ThreadId, Arc<CodexThread>>> {
        let threads = self.threads.write().await;
        // Invalidate under the exclusive guard, before changing membership.
        self.spawn_graph_revision.fetch_add(1, std::sync::atomic::Ordering::Release);
        threads
    }

    /// Fetch a thread by ID or return ThreadNotFound.
    pub(crate) async fn get_thread(&self, thread_id: ThreadId) -> CodexResult<Arc<CodexThread>> {
        let threads = self.threads.read().await;
        match threads.get(&thread_id) {
            Some(thread) if !self.removal_is_committed(thread_id) => Ok(thread.clone()),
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

