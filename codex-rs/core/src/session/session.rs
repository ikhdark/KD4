use super::input_queue::InputQueue;
use super::*;
use crate::agents_md_manager::AgentsMdManager;
use crate::environment_selection::ThreadEnvironments;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::git_workspace::GitWorkspaceCache;
use crate::skills::SkillError;
use crate::startup_timing::StartupTimingState;
use crate::state::ActiveTurn;
use codex_extension_api::ExtensionDataInit;
use codex_protocol::SessionId;
use codex_protocol::capabilities::SelectedCapabilityRoot;
use std::sync::OnceLock;
use tokio::sync::Semaphore;
use tokio::sync::watch;

mod configuration;
mod tool_history_persistence;

pub(crate) use configuration::SessionConfiguration;
pub(crate) use configuration::SessionSettingsUpdate;
pub(super) use tool_history_persistence::*;

pub(super) struct SessionStorageOwnership {
    _ledger: codex_file_system::AtomicWriteLock,
    _artifacts: Arc<std::fs::File>,
}

async fn acquire_session_storage_ownership(
    home: &std::path::Path,
    thread_id: ThreadId,
) -> std::io::Result<Arc<SessionStorageOwnership>> {
    let artifacts = crate::tools::command_output_artifact::acquire_artifact_residency(
        home,
        &thread_id.to_string(),
    )
    .await?;
    if tokio::fs::try_exists(
        home.join("tool-history")
            .join(format!("{thread_id}.retired")),
    )
    .await?
    {
        return Err(std::io::Error::other(
            "thread storage was permanently retired",
        ));
    }
    // Separate lifecycle ownership from the short checkpoint transaction lock.
    let owner_path = home.join("tool-history").join(format!("{thread_id}.owner"));
    let ledger = tokio::task::spawn_blocking(move || {
        codex_file_system::try_acquire_atomic_write_lock(&owner_path)?.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "completed-tool history has another live owner; retry after it closes",
            )
        })
    })
    .await
    .map_err(std::io::Error::other)??;
    Ok(Arc::new(SessionStorageOwnership {
        _ledger: ledger,
        _artifacts: artifacts,
    }))
}

/// Context for an initialized model agent
///
/// A session has at most 1 running task at a time, and can be interrupted by user input.
pub(crate) struct Session {
    pub(super) self_weak: std::sync::Weak<Session>,
    pub(super) turn_mcp_elicitation_lifetimes:
        std::sync::Mutex<std::collections::HashMap<String, tokio_util::sync::CancellationToken>>,
    pub(crate) thread_id: ThreadId,
    pub(super) _storage_ownership: std::sync::Mutex<Option<Arc<SessionStorageOwnership>>>,
    pub(crate) installation_id: String,
    pub(super) tx_event: Sender<Event>,
    pub(super) agent_status: watch::Sender<AgentStatus>,
    /// Serializes ownership checks with watch publication, never across I/O.
    pub(super) agent_status_turn: std::sync::Mutex<Option<String>>,
    pub(crate) agent_report_snapshot: std::sync::Mutex<Option<Arc<crate::agent::control::AgentReportSnapshot>>>,
    pub(crate) fallback_activity_at: std::sync::atomic::AtomicI64,
    pub(super) state: Mutex<SessionState>,
    /// Serializes cancellation-shielded rollout/history commits.
    pub(super) durable_history_commit_gate: Arc<Semaphore>,
    /// Counts cancellation-shielded ordered commits so terminal flush cannot overtake one.
    pub(super) durable_history_commits_in_flight: std::sync::atomic::AtomicUsize,
    pub(super) durable_history_commits_changed: tokio::sync::Notify,
    /// Serializes completed-tool ledger snapshots with artifact protection changes so
    /// compaction cannot remove a marker while a concurrent candidate is being persisted.
    pub(super) tool_history_io_gate: Arc<Semaphore>,
    /// Serializes live ledger mutations with reconciliation without keeping the
    /// broader session-state mutex locked across file I/O.
    pub(super) tool_history_reconciliation_gate: Arc<Semaphore>,
    /// Keeps ledger durability ordered without delaying nested result relay.
    pub(super) tool_history_persistence: ToolHistoryPersistenceQueue,
    pub(super) durable_process_cache:
        std::sync::Mutex<Option<super::resume_inventory::DurableProcessCache>>,
    /// Serializes accepted configuration changes and runtime refreshes.
    pub(super) configuration_update_lock: Semaphore,
    /// The set of enabled features should be invariant for the lifetime of the
    /// session.
    pub(super) features: ManagedFeatures,
    pub(super) pending_mcp_server_refresh_config: Mutex<Option<Arc<McpServerRefreshConfig>>>,
    /// Serializes turn replacement/startup and rollback history publication.
    /// Owned permits keep rollback admission protected after observer cancellation.
    pub(crate) task_start_gate: Arc<Semaphore>,
    /// At most one capacity waiter for this session's retained trigger mail.
    pub(crate) pending_work_retry: Arc<std::sync::atomic::AtomicBool>,
    /// Bounds ordinary submissions across channels and deferred preparation,
    /// without preventing controls from reaching a blocked preparation.
    pub(crate) submission_preparation_slots: Arc<Semaphore>,
    /// Stores reserved-ID admissions without keeping a mutex guard across startup awaits.
    pub(crate) task_start_state: Mutex<TaskStartState>,
    // A queued submission owns its admission; the index never keeps dropped work alive.
    pub(super) manual_compactions:
        std::sync::Mutex<HashMap<String, std::sync::Weak<super::ManualCompactAdmission>>>,
    pub(crate) input_receipt_gate: Mutex<()>,
    pub(crate) active_turn: Mutex<Option<ActiveTurn>>,
    /// Correlated pre-turn startup phases, frozen at the first model send.
    pub(crate) startup_timing: Arc<StartupTimingState>,
    pub(super) startup_diagnostics_id: uuid::Uuid,
    pub(super) startup_diagnostics_writer: tokio::sync::Semaphore,
    pub(super) persisted_startup_diagnostics: std::sync::Mutex<(usize, bool)>,
    pub(crate) startup_cancellation: CancellationToken,
    /// One-shot startup-prepared router handoff to the first pending-turn plan.
    pub(crate) startup_prepared_router: crate::session_startup_prewarm::StartupPreparedRouterCache,
    /// Stable request artifacts retained across turns and invalidated by their exact owners.
    pub(super) prepared_tool_router: super::turn::SessionPreparedRouterCache,
    pub(super) request_scaffold_cache: std::sync::Mutex<super::turn::RequestScaffoldCache>,
    pub(super) turn_config_cache:
        std::sync::Mutex<Option<(std::sync::Weak<Config>, Arc<Config>)>>,
    /// Last tool-surface definition queued for this rollout. Repeated requests persist a compact
    /// reference while the terminal barrier remains the durability owner.
    pub(super) queued_tool_manifest_hash: std::sync::Mutex<Option<String>>,
    /// Owns terminal coordinators so request cancellation cannot strand a claimed turn.
    pub(crate) terminal_tasks: tokio_util::task::TaskTracker,
    /// Writer retirement can outlive the loop's bounded shutdown observation.
    pub(crate) persistence_tasks: tokio_util::task::TaskTracker,
    pub(crate) request_capture_tasks: tokio_util::task::TaskTracker,
    pub(crate) materialize_rollout_on_shutdown: std::sync::atomic::AtomicBool,
    pub(crate) persistence_retirement_result: std::sync::Mutex<Option<Result<(), String>>>,
    /// The submission loop exits after its bounded observation, without
    /// waiting for terminal work that can still outlive the observation.
    pub(super) submission_loop_termination: OnceLock<SessionLoopTermination>,
    pub(crate) shutdown_observation: std::sync::Mutex<Option<ShutdownObservation>>,
    /// Only another real durable barrier may clear a failed checkpoint.
    pub(crate) rollout_durability_error: tokio::sync::Mutex<Option<String>>,
    /// Admission stays closed while the prior turn is between terminal claim and the
    /// interaction-released milestone, even if its raw active-turn slot is being detached.
    pub(crate) terminal_interaction_pending: std::sync::atomic::AtomicBool,
    /// Unsettled failed turns with agents a Stop can still reach. An unnamed
    /// Stop uses the newest entry; named requests claim only the exact ID.
    pub(crate) agents_left_running_by_failed_turn: std::sync::Mutex<crate::tasks::FailedTurnStops>,
    /// Startup-hook stops retain input but forbid automatic pending-work starts.
    pub(crate) session_start_suspended: std::sync::atomic::AtomicBool,
    /// Prevents terminal cleanup from waking queued work after shutdown begins.
    pub(crate) shutting_down: std::sync::atomic::AtomicBool,
    /// Whether any attached consumer asked for `RawResponseItem` events.
    ///
    /// Raw events mirror every recorded history item, so producing them clones each tool
    /// output and spends a bounded event-channel slot. Consumers opt in per thread and the
    /// flag is monotonic for the thread's lifetime, matching the app-server's own
    /// `experimental_raw_events` semantics.
    pub(crate) raw_response_items_requested: std::sync::atomic::AtomicBool,
    /// Internal history consumers need accepted-input provenance, not every
    /// potentially large tool result. This opt-in is also lifetime-monotonic.
    pub(crate) raw_user_turn_boundaries_requested: std::sync::atomic::AtomicBool,
    pub(crate) input_queue: Arc<InputQueue>,
    pub(crate) services: SessionServices,
    pub(super) next_internal_sub_id: AtomicU64,
}

#[derive(Default)]
pub(crate) struct TaskStartState {
    pub(crate) pending_start_only_admissions:
        HashMap<String, (oneshot::Sender<CodexResult<()>>, CancellationToken)>,
}

/// Owns cancellation outside the unpublished session/task Arc cycle. Dropping
/// construction leaves one explicit cleanup task, never unowned speculation.
#[derive(Default)]
struct SessionRuntimeInitGuard(Option<Arc<Session>>);

impl SessionRuntimeInitGuard {
    fn cleanup(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let session = self.0.take()?;
        session.startup_cancellation.cancel();
        session.services.agent_control.registry().resource_locks.fence_session(&session);
        session.services.turn_environments.shutdown();
        Some(tokio::spawn(async move {
            super::handlers::shutdown_unpublished_session(&session).await;
        }))
    }

    async fn rollback(&mut self) {
        if let Some(mut cleanup) = self.cleanup() {
            // The task remains the owner if observation expires; dropping the
            // JoinHandle must not cancel accepted storage or host cleanup.
            match tokio::time::timeout(std::time::Duration::from_secs(10), &mut cleanup).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::warn!(%error, "unpublished session cleanup task failed"),
                Err(_) => tracing::warn!("unpublished session cleanup remains pending"),
            }
        }
    }
}

impl Drop for SessionRuntimeInitGuard {
    fn drop(&mut self) {
        drop(self.cleanup());
    }
}


pub(crate) struct AppServerClientMetadata {
    pub(crate) client_name: Option<String>,
    pub(crate) client_version: Option<String>,
}

async fn warm_plugins_and_skills_for_session_init(
    config: Arc<Config>,
    plugins_manager: Arc<PluginsManager>,
    skills_service: Arc<SkillsService>,
    turn_environments: &TurnEnvironmentSnapshot,
    repository_sandbox: Option<codex_file_system::FileSystemSandboxContext>,
) -> Vec<SkillError> {
    let fs = turn_environments.primary_host_path_filesystem();
    // The repository authority only applies to a filesystem that is discovered.
    let repository_sandbox = fs.as_ref().and(repository_sandbox);
    let plugins_input = config.plugins_config_input();
    let plugin_outcome = plugins_manager.plugins_for_config(&plugins_input).await;
    let effective_skill_roots = plugin_outcome.effective_plugin_skill_roots();
    let plugin_skill_snapshots = plugins_manager.plugin_skill_snapshots_for_config(&plugins_input);
    let skills_input = skills_load_input_from_config(config.as_ref(), effective_skill_roots)
        .with_plugin_skill_snapshots(plugin_skill_snapshots);
    skills_service
        .snapshot_for_config(&skills_input, fs, repository_sandbox.as_ref())
        .await
        .outcome()
        .errors
        .clone()
}

impl Session {
    /// Returns the concrete identity for this thread.
    pub(crate) fn thread_id(&self) -> ThreadId {
        self.thread_id
    }

    /// Returns the identity shared by the root thread and all descendant threads.
    pub(crate) fn session_id(&self) -> SessionId {
        self.services.agent_control.session_id()
    }

    pub(crate) async fn originator(&self) -> String {
        let state = self.state.lock().await;
        state.session_configuration.originator.clone()
    }

    /// The current preference, including accepted updates after turn creation.
    /// Unpinned workers read the tree's root preference at each request boundary.
    pub(crate) async fn configured_service_tier(&self) -> Option<String> {
        let service_tier = self.state
            .lock()
            .await
            .session_configuration
            .service_tier
            .clone();
        if service_tier.is_none() && self.session_id() != SessionId::from(self.thread_id) {
            self.services.agent_control.root_service_tier()
        } else {
            service_tier
        }
    }

    #[instrument(name = "session_init", level = "info", skip_all)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn new(
        mut session_configuration: SessionConfiguration,
        session_reasoning_effort: Option<ReasoningEffortConfig>,
        startup_model_info: ModelInfo,
        config: Arc<Config>,
        user_instructions: Option<codex_extension_api::UserInstructions>,
        installation_id: String,
        auth_manager: Arc<AuthManager>,
        models_manager: SharedModelsManager,
        exec_policy: Arc<ExecPolicyManager>,
        tx_event: Sender<Event>,
        agent_status: watch::Sender<AgentStatus>,
        mut initial_history: InitialHistory,
        fork_origins: DiagnosticOrigins,
        session_source: SessionSource,
        skills_service: Arc<SkillsService>,
        plugins_manager: Arc<PluginsManager>,
        mcp_manager: Arc<McpManager>,
        code_mode_session_provider: Arc<dyn codex_code_mode::CodeModeSessionProvider>,
        extensions: Arc<codex_extension_api::ExtensionRegistry<crate::config::Config>>,
        mut thread_extension_init: ExtensionDataInit,
        supports_openai_form_elicitation: bool,
        agent_control: AgentControl,
        environment_manager: Arc<EnvironmentManager>,
        inherited_environments: Option<TurnEnvironmentSnapshot>,
        analytics_events_client: Option<AnalyticsEventsClient>,
        thread_store: Arc<LocalThreadStore>,
        attestation_provider: Option<Arc<dyn AttestationProvider>>,
    ) -> anyhow::Result<Arc<Self>> {
        debug!(
            "Configuring session: model={}; provider={} (responses)",
            session_configuration.model.as_str(),
            OPENAI_PROVIDER_NAME,
        );
        // Job Object custody phases join the runtime observations journal.
        #[cfg(windows)]
        codex_utils_pty::set_job_custody_sink(|record| {
            let _ = codex_protocol::timing::observations::record(
                "job_custody", "", "", &record.job.to_string(),
                serde_json::json!({
                    "phase": record.phase, "flags": record.flags, "query": record.queried,
                    "active": record.active, "t_us": record.elapsed_us as u64,
                    "dropped_before": record.dropped_before,
                }),
            );
        });
        let forked_from_id = session_configuration
            .forked_from_thread_id
            .or_else(|| initial_history.forked_from_id());
        session_configuration.forked_from_thread_id = forked_from_id;
        let tool_history_fork_source = matches!(&initial_history, InitialHistory::Forked(_))
            .then_some(forked_from_id)
            .flatten();
        let restores_initial_tool_history = matches!(
            &initial_history,
            InitialHistory::Resumed(_) | InitialHistory::Forked(_)
        );
        let parent_thread_id = session_configuration
            .parent_thread_id
            .or_else(|| initial_history.get_resumed_parent_thread_id());
        session_configuration.parent_thread_id = parent_thread_id;
        let thread_id = match &initial_history {
            InitialHistory::New | InitialHistory::Cleared | InitialHistory::Forked(_) => {
                ThreadId::default()
            }
            InitialHistory::Resumed(resumed_history) => resumed_history.conversation_id,
        };
        // One live canonical ledger owner, matching local rollout writer
        // admission. This also fences mutating startup recovery before loading.
        let mut phases = crate::StartupPhaseLog::start("session_init");
        let storage_ownership =
            acquire_session_storage_ownership(config.codex_home.as_path(), thread_id).await?;
        phases.mark("storage_ownership");
        let rollback_created_persistence_on_error = matches!(
            &initial_history,
            InitialHistory::New | InitialHistory::Cleared | InitialHistory::Forked(_)
        );
        let startup_timing = StartupTimingState::new(thread_id.to_string());
        let resumed_session_id = match &initial_history {
            InitialHistory::Resumed(resumed) => {
                resumed.history.iter().find_map(|item| match item {
                    RolloutItem::SessionMeta(meta_line) => Some(meta_line.meta.session_id),
                    _ => None,
                })
            }
            InitialHistory::New | InitialHistory::Cleared | InitialHistory::Forked(_) => None,
        };
        // Legacy subagent rollouts synthesize session_id from their own thread id.
        let resumed_session_id = resumed_session_id.filter(|session_id| {
            !session_configuration.session_source.is_non_root_agent()
                || *session_id != SessionId::from(thread_id)
        });
        let session_id = resumed_session_id.unwrap_or_else(|| {
            if session_configuration.session_source.is_non_root_agent() {
                agent_control.session_id()
            } else {
                SessionId::from(thread_id)
            }
        });
        let initial_auto_compact_window_ids = AutoCompactWindowIds::new_initial();
        let agent_control = agent_control.with_session_id(session_id);
        let selected_capability_roots =
            match thread_extension_init.get::<Vec<SelectedCapabilityRoot>>() {
                Some(roots) => roots.as_ref().clone(),
                None => {
                    let roots = initial_history.get_selected_capability_roots();
                    if !roots.is_empty() {
                        thread_extension_init.insert(roots.clone());
                    }
                    roots
                }
            };
        let mcp_thread_init = thread_extension_init.clone();
        let thread_extension_data = codex_extension_api::ExtensionData::new_with_init(
            thread_id.to_string(),
            thread_extension_init,
        );
        // Kick off independent async setup tasks in parallel to reduce startup latency.
        //
        // - initialize thread persistence with new or resumed session info
        // - load history metadata (skipped for subagents)
        let thread_persistence_fut = async {
            let (live_thread, resume_snapshot) = match &initial_history {
                InitialHistory::New | InitialHistory::Cleared | InitialHistory::Forked(_) => {
                    let params = CreateThreadParams {
                        session_id,
                        thread_id,
                        extra_config: config.extra_config.clone(),
                        forked_from_id,
                        parent_thread_id,
                        source: session_source,
                        thread_source: session_configuration.thread_source.clone(),
                        originator: session_configuration.originator.clone(),
                        base_instructions: BaseInstructions {
                            text: session_configuration.base_instructions.clone(),
                        },
                        dynamic_tools: session_configuration.dynamic_tools.clone(),
                        selected_capability_roots: selected_capability_roots.clone(),
                        initial_window_id: initial_auto_compact_window_ids
                            .window_id
                            .to_string(),
                        metadata: ThreadPersistenceMetadata {
                            cwd: Some(config.cwd.to_path_buf()),
                        },
                    };
                    (LiveThread::create(Arc::clone(&thread_store), params).await?, None)
                }
                InitialHistory::Resumed(resumed_history) => {
                    let params = ResumeThreadParams {
                        thread_id: resumed_history.conversation_id,
                        rollout_path: resumed_history.rollout_path.clone(),
                        history: Some(resumed_history.history.clone()),
                        include_archived: true,
                        metadata: ThreadPersistenceMetadata {
                            cwd: Some(config.cwd.to_path_buf()),
                        },
                    };
                    let (thread, history) = LiveThread::resume_with_history(
                        Arc::clone(&thread_store),
                        params,
                    )
                    .await?;
                    (thread, Some(history))
                }
            };
            // The other joined branches may still be pending when this one
            // completes. Keep persistence guarded while join! owns its result.
            let guarded = LiveThreadInitGuard::new(live_thread);
            Ok::<_, anyhow::Error>((guarded, resume_snapshot))
        }
        .instrument(info_span!(
            "session_init.thread_persistence",
            otel.name = "session_init.thread_persistence",
        ));
        let state_db_fut = thread_store.state_db().instrument(info_span!(
            "session_init.state_db",
            otel.name = "session_init.state_db",
        ));

        let tool_history_fut = async {
            if !config.completed_tool_history_projection || !restores_initial_tool_history {
                return None;
            }
            Some(if let Some(source_thread_id) = tool_history_fork_source {
                crate::tool_history::load_tool_history_state_for_fork(
                    config.codex_home.as_path(),
                    &source_thread_id.to_string(),
                )
                .await
            } else {
                crate::tool_history::load_tool_history_state_for_initialization(
                    config.codex_home.as_path(),
                    &thread_id.to_string(),
                )
                .await
            })
        };

        let auth_manager_clone = Arc::clone(&auth_manager);
        let config_for_mcp = Arc::clone(&config);
        let mcp_manager_for_mcp = Arc::clone(&mcp_manager);
        let mcp_thread_init_for_startup = &mcp_thread_init;
        let thread_extension_data_for_mcp = &thread_extension_data;
        let mcp_originator = session_configuration.originator.clone();
        let mcp_runtime_cwd = session_configuration.cwd().to_path_buf();
        // Spawned agents cannot call MCP tools (DynamicExternal), so they start
        // optional local stdio servers on first use when an identical server's
        // catalog is already known in this process.
        let mcp_runtime_context =
            McpRuntimeContext::new(Arc::clone(&environment_manager), mcp_runtime_cwd)
                .with_deferred_optional_stdio_startup(matches!(
                    session_configuration.session_source,
                    codex_protocol::protocol::SessionSource::SubAgent(_)
                ));
        let auth_and_mcp_fut = async move {
            let (auth, mcp_projection) = tokio::join!(
                auth_manager_clone.auth(),
                mcp_manager_for_mcp.runtime_config_for_step(
                    &config_for_mcp,
                    mcp_thread_init_for_startup,
                    thread_extension_data_for_mcp,
                    &mcp_originator,
                ),
            );
            let mcp_config = &mcp_projection.config;
            let mcp_servers = codex_mcp::configured_mcp_servers(mcp_config);
            let tool_plugin_provenance = codex_mcp::tool_plugin_provenance(mcp_config);
            (auth, mcp_projection, mcp_servers, tool_plugin_provenance)
        }
        .instrument(info_span!(
            "session_init.auth_mcp",
            otel.name = "session_init.auth_mcp",
        ));

        // Ledger loading can checkpoint/quarantine during recovery. It is not
        // independent of target persistence: acquire the existing writer lease
        // first, retaining its initialization guard through history installation.
        let persistence_and_history_fut = async {
            let persistence = phases
                .observe_branch("thread_persistence", thread_persistence_fut)
                .await;
            let history = if persistence.is_ok() {
                phases.observe_branch("tool_history", tool_history_fut).await
            } else {
                None
            };
            (persistence, history)
        };
        let (
            (thread_persistence_result, initial_tool_history),
            state_db_ctx,
            (auth, mcp_projection, mcp_servers, tool_plugin_provenance),
            config_validation,
        ) = tokio::join!(
            persistence_and_history_fut,
            phases.observe_branch("state_db", state_db_fut),
            phases.observe_branch("auth_and_mcp", auth_and_mcp_fut),
            phases.observe_branch(
                "config_lock",
                validate_config_lock_if_configured(&session_configuration),
            ),
        );
        phases.mark("persistence_state_auth_mcp");

        let (mut live_thread_init, resume_snapshot) = thread_persistence_result.map_err(|e| {
            error!("failed to initialize thread persistence: {e:#}");
            e
        })?;
        if let (InitialHistory::Resumed(resumed), Some(history)) =
            (&mut initial_history, resume_snapshot)
        {
            // The first SessionMeta supplies identity/configuration before the
            // parallel setup. A changed metadata owner requires a fresh open,
            // not a mixture of old configuration and new history.
            fn initial_metadata(items: &[RolloutItem]) -> serde_json::Result<Option<serde_json::Value>> {
                items.iter().find_map(|item| match item {
                    RolloutItem::SessionMeta(line) => Some(serde_json::to_value(&line.meta)),
                    _ => None,
                }).transpose()
            }
            anyhow::ensure!(
                initial_metadata(&resumed.history)? == initial_metadata(&history)?,
                "session metadata changed while opening the resumed history; retry resume"
            );
            resumed.history = history;
        }
        let mut runtime_init = SessionRuntimeInitGuard::default();
        let session_result: anyhow::Result<Arc<Self>> = async {
            // Already settled by the join above. A rejected config lock fails
            // the start here, through the same rollback as any later error,
            // instead of after coordination, Git, instruction and skill work.
            config_validation?;
            agent_control
                .task_coordinator()
                .initialize(state_db_ctx.clone(), session_id.to_string())
                .await
                .map_err(|error| anyhow::anyhow!("failed to initialize required agent task coordination: {error}"))?;
            let rollout_path = live_thread_init.thread().local_rollout_path().await?;
            crate::tools::command_output_artifact::retain_external_rollout_ownership(
                config.codex_home.as_path(),
                &thread_id.to_string(),
                &rollout_path,
            )
            .await?;
            phases.mark("coordination");
            let mut post_session_configured_events = Vec::<Event>::new();
            // Warnings about this thread's own durable state belong in its rollout.
            let mut thread_state_warning_events = Vec::<Event>::new();

            for message in &config.startup_warnings {
                post_session_configured_events.push(Event {
                    id: "".to_owned(),
                    msg: EventMsg::Warning(WarningEvent {
                        message: message.clone(),
                    }),
                });
            }
            let config_path = config.codex_home.join(CONFIG_TOML_FILE);
            {
                // Attribute each flagged key to the layer that set it. A key
                // injected by a managed or bundled layer is not in the user's
                // config.toml, so advising them to edit that file cannot help.
                let effective_config = config.config_layer_stack.effective_config();
                let feature_config = effective_config.get("features").and_then(TomlValue::as_table);
                let feature_origins = std::cell::OnceCell::new();
                let user_config_file = config_path.display().to_string();
                if let Some(event) = codex_features::unknown_features_warning_event_with_origins(
                    feature_config,
                    &user_config_file,
                    |key| {
                        let origins = feature_origins.get_or_init(|| {
                            config.config_layer_stack.origins_for_effective_config(&effective_config)
                        });
                        let metadata =
                            origins.get(&codex_config::config_origin_key(&["features", key]))?;
                        if matches!(metadata.name, codex_config::ConfigLayerSource::User { .. }) {
                            return None;
                        }
                        Some(codex_config::format_config_layer_source(
                            &metadata.name,
                            CONFIG_TOML_FILE,
                        ))
                    },
                ) {
                    post_session_configured_events.push(event);
                }
                if let Some(event) = unstable_features_warning_event(
                    feature_config,
                    config.suppress_unstable_features_warning,
                    &config.features,
                    &user_config_file,
                ) {
                    post_session_configured_events.push(event);
                }
            }
            let auth = auth.as_ref();
            let auth_mode = auth.map(CodexAuth::auth_mode);
            let account_id = auth.and_then(CodexAuth::get_account_id);
            let account_email = auth.and_then(CodexAuth::get_account_email);
            let originator = session_configuration.originator.clone();
            let terminal_type = user_agent();
            let session_model = session_configuration.model.clone();
            let auth_env_telemetry = collect_auth_env_telemetry();
            let mut session_telemetry = SessionTelemetry::new(
                thread_id,
                session_model.as_str(),
                session_model.as_str(),
                account_id.clone(),
                account_email.clone(),
                auth_mode,
                originator.clone(),
                config.otel.log_user_prompt,
                terminal_type.clone(),
                session_configuration.session_source.clone(),
            )
            .with_auth_env(auth_env_telemetry.to_otel_metadata());
            if let Some(service_name) = session_configuration.metrics_service_name.as_deref() {
                session_telemetry = session_telemetry.with_metrics_service_name(service_name);
            }
            config.features.emit_metrics(|feature, enabled| {
                session_telemetry.counter(
                    "codex.feature.state",
                    /*inc*/ 1,
                    &[("feature", feature), ("value", &enabled.to_string())],
                );
            });
            session_telemetry.conversation_starts(
                OPENAI_PROVIDER_NAME,
                session_configuration.model_reasoning_effort.clone(),
                config
                    .model_reasoning_summary
                    .unwrap_or(ReasoningSummaryConfig::Auto),
                startup_model_info.resolved_context_window(),
                startup_model_info.auto_compact_token_limit(),
                config.permissions.approval_policy.value(),
                config
                    .permissions
                    .legacy_sandbox_policy(session_configuration.cwd().as_path()),
                mcp_servers.keys().map(String::as_str).collect(),
            );

            phases.mark("warnings_telemetry");
            // Start (or inherit) the local workspace resolution without joining it.
            let turn_environments = Arc::new(ThreadEnvironments::new(
                environment_manager,
                inherited_environments.unwrap_or_default(),
            ));
            turn_environments.update_cwd(session_configuration.cwd());
            // This snapshot carries the starting generation without waiting for readiness.
            let (resolved_environments, thread_name) = tokio::join!(
                turn_environments.snapshot_for_startup(Arc::clone(&startup_timing)),
                thread_title_from_thread_store(live_thread_init.thread())
                    .instrument(info_span!(
                        "session_init.thread_name_lookup",
                        otel.name = "session_init.thread_name_lookup",
                    )),
            );
            phases.mark("environments");
            let git_workspace = GitWorkspaceCache::new();
            let agents_md_manager = Arc::new(
                AgentsMdManager::new(user_instructions).with_thread_id(thread_id.to_string()),
            );
            // Warm under the repository-skill authority the first turn will use.
            let repository_skill_sandbox = resolved_environments
                .primary()
                .map(|_| codex_file_system::FileSystemSandboxContext::default());
            let plugin_skill_warmup = warm_plugins_and_skills_for_session_init(
                Arc::clone(&config),
                Arc::clone(&plugins_manager),
                Arc::clone(&skills_service),
                &resolved_environments,
                repository_skill_sandbox,
            )
            .instrument(info_span!(
                "session_init.plugin_skill_warmup",
                otel.name = "session_init.plugin_skill_warmup",
            ));
            // Git discovery, instructions, skill warmup and hook discovery each
            // read only the resolved environment and the configuration, so they
            // overlap. Plugin loading is shared per configuration, so the two
            // branches that need it wait on one load. Hook discovery only
            // starts here: its outcome is taken where it was built before.
            let (initial_git_workspace, (), plugin_skill_errors, hooks_result) = tokio::join!(
                phases.observe_branch(
                    "git_workspace",
                    git_workspace.snapshot_with_project_discovery(
                        &resolved_environments,
                        config.config_layer_stack.project_discovery(),
                    ),
                ),
                phases.observe_branch(
                    "agents_md",
                    agents_md_manager.refresh(&config, &resolved_environments),
                ),
                phases.observe_branch("plugin_skill_warmup", plugin_skill_warmup),
                phases.observe_branch(
                    "hooks",
                    build_hooks_for_config(
                        &config,
                        plugins_manager.as_ref(),
                        resolved_environments.primary(),
                        &session_configuration.session_source,
                    ),
                ),
            );
            session_telemetry.counter(
                THREAD_STARTED_METRIC,
                /*inc*/ 1,
                &[(
                    "is_git",
                    if initial_git_workspace.primary_is_git() == Some(true) {
                        "true"
                    } else {
                        "false"
                    },
                )],
            );
            for err in &plugin_skill_errors {
                if err.is_warning {
                    warn!("skill metadata warning {}: {}", err.path.display(), err.message);
                } else {
                    error!("failed to load skill {}: {}", err.path.display(), err.message);
                }
            }
            phases.mark("git_agents_md_skills_hooks");
            session_configuration.thread_name = thread_name.clone();
            export_config_lock_if_configured(&session_configuration, thread_id).await?;
            let mut state = SessionState::new_with_auto_compact_window_ids(
                session_configuration.clone(),
                initial_auto_compact_window_ids,
            );
            state
                .history
                .set_pressure_reasoning_retirement(config.pressure_reasoning_retirement);
            let mut tool_history_read_only = false;
            if let Some(tool_history) = initial_tool_history {
                // Only a change this load made (checkpointed prefix, quarantined
                // ledger) is recorded once; a source every load reports again
                // (unsupported, unreadable, unretired) is delivered live only.
                let one_shot = tool_history.warning_is_one_shot();
                let (tool_history, ledger_warning) = tool_history.into_state_and_warning();
                if let Some(mut message) = ledger_warning {
                    // A recurring warning means the unreadable, unsupported or
                    // unretired source is still in place. Never write a partial
                    // mirror over it, even if access changes during the session.
                    // A fork writes to its own ledger, not the warned-about parent.
                    tool_history_read_only = !one_shot && tool_history_fork_source.is_none();
                    if tool_history_read_only {
                        message.push_str(". Completed-tool history is read-only for this session.");
                    }
                    tracing::warn!("{message}");
                    let event = Event {
                        id: INITIAL_SUBMIT_ID.to_owned(),
                        msg: EventMsg::Warning(WarningEvent { message }),
                    };
                    if one_shot {
                        thread_state_warning_events.push(event);
                    } else {
                        post_session_configured_events.push(event);
                    }
                }
                state.set_tool_history_state(tool_history);
            }
            // Local rollouts decide whether another thread can still read
            // its retained artifacts.
            crate::tools::command_output_artifact::spawn_unresumable_thread_artifact_reclaim(
                config.codex_home.to_path_buf(),
                thread_id.to_string(),
            );
            phases.mark("config_lock_state");
            let plugin_outcome = plugins_manager
                .plugins_for_config(&config.plugins_config_input())
                .await;
            phases.mark("plugins");
            for warning in plugin_outcome.load_warnings() {
                post_session_configured_events.push(Event {
                    id: INITIAL_SUBMIT_ID.to_owned(),
                    msg: EventMsg::Warning(WarningEvent {
                        message: warning.clone(),
                    }),
                });
            }
            let hooks = hooks_result
                .map_err(|err| anyhow::Error::new(err).context("hook discovery worker failed"))?;
            for warning in hooks.startup_warnings() {
                post_session_configured_events.push(Event {
                    id: INITIAL_SUBMIT_ID.to_owned(),
                    msg: EventMsg::Warning(WarningEvent {
                        message: warning.clone(),
                    }),
                });
            }

            let analytics_events_client = analytics_events_client.unwrap_or_else(|| {
                AnalyticsEventsClient::new(
                    Arc::clone(&auth_manager),
                    config.chatgpt_base_url.clone(),
                    config.analytics_enabled,
                    config.http_client_factory(),
                )
            });
            let mcp_runtime: Arc<arc_swap::ArcSwapOption<McpRuntimeSnapshot>> =
                Arc::new(arc_swap::ArcSwapOption::empty());
            let session_extension_data =
                codex_extension_api::ExtensionData::new(session_id.to_string());
            Self::run_thread_start_lifecycle(async {
                for contributor in extensions.thread_lifecycle_contributors() {
                    contributor
                        .on_thread_start(codex_extension_api::ThreadStartInput {
                            config: config.as_ref(),
                            session_source: &session_configuration.session_source,
                            persistent_thread_state_available: state_db_ctx.is_some(),
                            cwd: session_configuration.cwd(),
                            session_store: &session_extension_data,
                            thread_store: &thread_extension_data,
                        })
                        .await;
                }
            })
            .await?;
            let unified_exec_manager =
                UnifiedExecProcessManager::new(config.background_terminal_max_timeout);
            let command_execution =
                crate::tools::command_execution::CommandExecutionLedger::new(
                    session_configuration.cwd().as_path(),
                    Arc::clone(&git_workspace),
                );
            let hooks = hooks.with_mcp_executor(Arc::new(
                crate::hook_mcp_executor::CoreHookMcpExecutor {
                    runtime: Arc::clone(&mcp_runtime),
                    thread_id,
                },
            ));
            let services = SessionServices {
                // Initialize the MCP connection manager with an uninitialized
                // instance. It will be replaced with one created via
                // McpConnectionManager::new() once all its constructor args are
                // available. This also ensures `SessionConfigured` is emitted
                // before any MCP-related events. It is reasonable to consider
                // changing this to use Option or OnceCell, though the current
                // setup is straightforward enough and performs well.
                mcp_runtime,
                mcp_shutdown_managers: std::sync::Mutex::new(Vec::new()),
                planning_generation: std::sync::atomic::AtomicU64::new(0),
                mcp_projection_lock: Semaphore::new(1),
                mcp_startup_cancellation_token: Mutex::new(CancellationToken::new()),
                unified_exec_manager,
                command_execution,
                retained_patches: Default::default(),

                plan_store: crate::plan_store::PlanStore::default(),
                elicitations: crate::elicitation::ElicitationService::new(),
                analytics_events_client,
                hooks: arc_swap::ArcSwap::from_pointee(hooks),
                show_raw_agent_reasoning: config.show_raw_agent_reasoning,
                exec_policy,
                auth_manager: Arc::clone(&auth_manager),
                session_telemetry,
                models_manager: Arc::clone(&models_manager),
                tool_approvals: Mutex::new(ApprovalStore::default()),

                skills_service,
                agents_md_manager,
                plugins_manager: Arc::clone(&plugins_manager),
                mcp_manager: Arc::clone(&mcp_manager),
                extensions,
                // TODO(jif): extract session to share between sub-agents
                session_extension_data,
                thread_extension_data,
                selected_capability_roots,
                mcp_thread_init,
                supports_openai_form_elicitation: std::sync::atomic::AtomicBool::new(
                    supports_openai_form_elicitation,
                ),
                agent_control,
                state_db: state_db_ctx.clone(),
                live_thread: live_thread_init.thread().clone(),
                thread_store: Arc::clone(&thread_store),
                attestation_provider: attestation_provider.clone(),
                model_client: ModelClient::new(
                    Some(Arc::clone(&auth_manager)),
                    thread_id,
                    session_configuration.session_source.clone(),
                    session_configuration.originator.clone(),
                    config.model_verbosity,
                    Self::build_model_client_beta_features_header(config.as_ref()),
                    attestation_provider,
                    config.http_client_factory(),
                )
                .with_startup_timing(Arc::clone(&startup_timing)),
                code_mode_service: crate::tools::code_mode::CodeModeService::new(Arc::clone(
                    &code_mode_session_provider,
                ))
                .with_recovery_path(
                    config
                        .codex_home
                        .join("code-mode-state")
                        .join(format!("{thread_id}.json")),
                ),
                tool_search_handler_cache: Default::default(),
                turn_environments: Arc::clone(&turn_environments),
                git_workspace,
            };
            let tool_history_io_gate = Arc::new(Semaphore::new(/*permits*/ 1));
            let tool_history_persistence = ToolHistoryPersistenceQueue::new_with_owner(
                Arc::clone(&tool_history_io_gate),
                config.codex_home.to_path_buf(),
                thread_id,
                state.tool_history_state(),
                Some(Arc::clone(&storage_ownership)),
                tool_history_read_only,
            );
            let sess = Arc::new_cyclic(|self_weak| Session {
                self_weak: self_weak.clone(),
                turn_mcp_elicitation_lifetimes: Default::default(),
                thread_id,
                _storage_ownership: std::sync::Mutex::new(Some(Arc::clone(&storage_ownership))),
                installation_id,
                tx_event: tx_event.clone(),
                agent_status,
                agent_status_turn: std::sync::Mutex::new(None),
                agent_report_snapshot: std::sync::Mutex::new(None),
                fallback_activity_at: std::sync::atomic::AtomicI64::new(chrono::Utc::now().timestamp()),
                state: Mutex::new(state),
                durable_history_commit_gate: Arc::new(Semaphore::new(1)),
                durable_history_commits_in_flight: std::sync::atomic::AtomicUsize::new(0),
                durable_history_commits_changed: tokio::sync::Notify::new(),
                tool_history_io_gate,
                tool_history_reconciliation_gate: Arc::new(Semaphore::new(/*permits*/ 1)),
                tool_history_persistence,
                durable_process_cache: Default::default(),
                configuration_update_lock: Semaphore::new(/*permits*/ 1),
                features: config.features.clone(),
                pending_mcp_server_refresh_config: Mutex::new(None),
                task_start_gate: Arc::new(Semaphore::new(/*permits*/ 1)),
                pending_work_retry: Default::default(),
                submission_preparation_slots: Arc::new(Semaphore::new(SUBMISSION_CHANNEL_CAPACITY)),
                task_start_state: Mutex::new(TaskStartState::default()),
                manual_compactions: Default::default(),
                input_receipt_gate: Mutex::new(()),
                active_turn: Mutex::new(None),
                startup_timing: Arc::clone(&startup_timing),
                startup_diagnostics_id: uuid::Uuid::new_v4(),
                startup_diagnostics_writer: tokio::sync::Semaphore::new(1),
                persisted_startup_diagnostics: std::sync::Mutex::new((0, false)),
                startup_cancellation: CancellationToken::new(),
                startup_prepared_router: Default::default(),
                prepared_tool_router: Default::default(),
                request_scaffold_cache: Default::default(),
                turn_config_cache: Default::default(),
                queued_tool_manifest_hash: Default::default(),
                terminal_tasks: tokio_util::task::TaskTracker::new(),
                persistence_tasks: tokio_util::task::TaskTracker::new(),
                request_capture_tasks: tokio_util::task::TaskTracker::new(),
                materialize_rollout_on_shutdown: Default::default(),
                persistence_retirement_result: Default::default(),
                submission_loop_termination: Default::default(),
                shutdown_observation: Default::default(),
                rollout_durability_error: Default::default(),
                terminal_interaction_pending: std::sync::atomic::AtomicBool::new(false),
                agents_left_running_by_failed_turn: Default::default(),
                session_start_suspended: std::sync::atomic::AtomicBool::new(false),
                shutting_down: std::sync::atomic::AtomicBool::new(false),
                raw_response_items_requested: std::sync::atomic::AtomicBool::new(false),
                raw_user_turn_boundaries_requested: std::sync::atomic::AtomicBool::new(false),
                input_queue: services
                    .agent_control
                    .retained_input_queue(thread_id)
                    .unwrap_or_else(|| Arc::new(InputQueue::new())),
                services,
                next_internal_sub_id: AtomicU64::new(0),
            });
            phases.mark("hooks_services");
            let capture_session = Arc::downgrade(&sess);
            sess.services.model_client.set_retained_request_capture(Arc::new(move |capture| {
                use codex_model_client::client::RetainedRequestEvidence;

                let session = capture_session.upgrade();
                if matches!(&capture, RetainedRequestEvidence::Full(capture) if capture.dispatch_overlapped)
                    && let Some(session) = session.as_ref()
                {
                    // Register synchronously before the model client can dispatch or drop
                    // its receipt. Only the publication gate authorizes the prepared
                    // body; shutdown waits for these owners before retiring the writer.
                    let owner = Arc::clone(session);
                    let task = session.request_capture_tasks.spawn(async move {
                        owner.retain_context_replay_capture(capture).await
                    });
                    return Box::pin(async move {
                        task.await.map_err(|error| {
                            CodexErr::Fatal(format!("context replay capture task failed: {error}"))
                        })?
                    });
                }
                Box::pin(async move {
                    let session = session.ok_or(CodexErr::TurnAborted)?;
                    session.retain_context_replay_capture(capture).await
                })
            }));
            runtime_init.0 = Some(Arc::clone(&sess));
            sess.schedule_startup_transport_preconnect().await;
            // Dispatch the SessionConfiguredEvent first and then report any errors.
            // If resuming, include converted initial messages in the payload so UIs can render them immediately.
            let mut startup_rollout_facts = StartupRolloutFacts::reduce(&initial_history);
            sess.input_queue
                .attach_mailbox_storage(
                    config.codex_home.to_path_buf(),
                    &sess,
                    &storage_ownership,
                    sess.live_thread(),
                    !matches!(&initial_history, InitialHistory::Resumed(_)),
                    &rollout_path,
                )
                .await?;
            sess.input_queue
                .seed_seen_mailbox_communication_ids_from_ids(std::mem::take(
                    &mut startup_rollout_facts.mailbox_communication_ids,
                ))
                .await;
            let initial_messages = startup_rollout_facts.initial_messages.take();
            sess.input_queue.seed_mailbox_progress(std::mem::take(
                &mut startup_rollout_facts.mailbox_progress,
            )).await;
            let session_configured = Event {
                id: INITIAL_SUBMIT_ID.to_owned(),
                msg: EventMsg::SessionConfigured(SessionConfiguredEvent {
                    session_id,
                    thread_id,
                    forked_from_id,
                    parent_thread_id,
                    thread_source: session_configuration.thread_source.clone(),
                    thread_name: session_configuration.thread_name.clone(),
                    model: session_configuration.model.clone(),
                    model_provider_id: OPENAI_PROVIDER_ID.to_owned(),
                    service_tier: session_configuration.service_tier.clone(),
                    approval_policy: session_configuration.approval_policy.value(),
                    permission_profile: session_configuration.permission_profile(),
                    active_permission_profile: session_configuration.active_permission_profile(),
                    cwd: session_configuration.cwd().clone(),
                    reasoning_effort: session_reasoning_effort,
                    initial_messages,
                    rollout_path: Some(rollout_path),
                }),
            };
            // Startup metadata must be visible immediately without turning an otherwise
            // empty thread into a persisted rollout.
            sess.send_event_raw_without_materializing_rollout(session_configured)
                .await;
            // A completed-tool history ledger this load checkpointed or quarantined is a
            // one-time change to this thread, so it keeps the existing persist-in-place path.
            // Ledger states that every load reports again are delivered live only below.
            for event in thread_state_warning_events {
                sess.send_event_raw_without_materializing_rollout(event).await;
            }
            // Keep the process configuration observations without forcing a
            // new rollout to materialize before its normal persistence boundary.
            for event in post_session_configured_events {
                sess.send_event_raw(event).await;
            }

            let mcp_startup_cancellation_token = {
                let mut cancel_guard = sess.services.mcp_startup_cancellation_token.lock().await;
                cancel_guard.cancel();
                let cancel_token = CancellationToken::new();
                *cancel_guard = cancel_token.clone();
                cancel_token
            };
            let startup_route =
                codex_mcp::ElicitationRequestRouter::default().startup_route(thread_id);
            let mcp_connection_manager = McpConnectionManager::new(
                &mcp_servers,
                &session_configuration.approval_policy,
                codex_mcp::McpStartupOrigin::from(INITIAL_SUBMIT_ID.to_owned())
                    .with_diagnostics(sess.mcp_diagnostics()),
                tx_event.clone(),
                mcp_startup_cancellation_token,
                session_configuration.permission_profile(),
                mcp_runtime_context.clone(),
                /*prefix_mcp_tool_names*/ true,
                mcp_projection.config.client_elicitation_capability.clone(),
                sess.services
                    .supports_openai_form_elicitation
                    .load(std::sync::atomic::Ordering::Relaxed),
                tool_plugin_provenance,
                Some(sess.mcp_elicitation_lifecycle()),
                startup_route.router(),
                /*previous_manager*/ None,
            )
            .instrument(info_span!(
                "session_init.mcp_manager_init",
                otel.name = "session_init.mcp_manager_init",
            ))
            .await;
            sess.services
                .install_mcp_connection_manager(
                    Arc::new(mcp_projection.config),
                    mcp_projection.plugins_available,
                    mcp_runtime_context,
                    mcp_connection_manager,
                )
                .await?;
            phases.mark("session_configured_mcp");
            sess.schedule_startup_prewarm().await;
            let session_start_source = match &initial_history {
                InitialHistory::Resumed(_) => codex_hooks::SessionStartSource::Resume,
                InitialHistory::New | InitialHistory::Forked(_) => {
                    codex_hooks::SessionStartSource::Startup
                }
                InitialHistory::Cleared => codex_hooks::SessionStartSource::Clear,
            };

            // record_initial_history can emit events. We record only after the SessionConfiguredEvent is emitted.
            Box::pin(
                sess.record_initial_history_with_facts(initial_history, startup_rollout_facts, fork_origins),
            )
            .await?;
            if config.completed_tool_history_projection
                && restores_initial_tool_history
                && !tool_history_read_only
            {
                sess.finalize_initial_tool_history_state(
                    config.codex_home.as_path(),
                    tool_history_fork_source,
                )
                .await?;
            }
            {
                let mut state = sess.state.lock().await;
                state.queue_pending_session_start_source(session_start_source);
            }
            startup_timing.finish_session_initialization();
            Ok(sess)
        }
        .await;
        match session_result {
            Ok(sess) => {
                runtime_init.0 = None;
                live_thread_init.commit();
                Ok(sess)
            }
            Err(err) => {
                runtime_init.rollback().await;
                live_thread_init.discard().await;
                if rollback_created_persistence_on_error {
                    crate::thread_manager::rollback_created_thread_persistence(
                        &thread_store,
                        thread_id,
                    )
                    .await;
                }
                Err(err)
            }
        }
    }
}
