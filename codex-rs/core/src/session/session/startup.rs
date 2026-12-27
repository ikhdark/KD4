//! Owns the ordered startup of a session, including its rollback.

mod configured_event;
mod job_custody;
mod mcp_launch;
mod telemetry;
mod thread_identity;
mod thread_persistence;

use codex_extension_api::ExtensionDataInit;
use codex_protocol::capabilities::SelectedCapabilityRoot;
use tokio::sync::Semaphore;
use tokio::sync::watch;

use crate::agents_md_manager::AgentsMdManager;
use crate::environment_selection::ThreadEnvironments;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::git_workspace::GitWorkspaceCache;
use crate::startup_timing::StartupTimingState;
use super::Session;
use super::TaskStartState;
use super::configuration::SessionConfiguration;
use super::configuration;
use super::storage_ownership::acquire_session_storage_ownership;
use super::super::*;
use super::super::input_queue::InputQueue;
use super::tool_history_persistence::*;
use super::super::startup_warnings::StartupWarnings;
use super::super::tool_history_startup::install_initial_tool_history;
use super::super::tool_history_startup::load_initial_tool_history;
use configured_event::session_configured_event;
use job_custody::observe_job_custody;
use mcp_launch::load_auth_and_mcp;
use mcp_launch::mcp_runtime_context;
use telemetry::start_session_telemetry;
use thread_identity::ThreadLineage;
use thread_identity::resolve_session_id;
use thread_identity::resolve_thread_lineage;
use thread_persistence::adopt_opened_history;
use thread_persistence::open_live_thread;

/// Owns cancellation outside the unpublished session/task Arc cycle. Dropping
/// construction leaves one explicit cleanup task, never unowned speculation.
#[derive(Default)]
struct SessionRuntimeInitGuard(Option<Arc<Session>>);

impl SessionRuntimeInitGuard {
    pub(super) fn cleanup(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let session = self.0.take()?;
        session.startup_cancellation.cancel();
        session.services.agent_control.registry().resource_locks.fence_session(&session);
        session.services.turn_environments.shutdown();
        Some(tokio::spawn(async move {
            super::super::handlers::shutdown_unpublished_session(&session).await;
        }))
    }

    async fn rollback(&mut self) {
        if let Some(mut cleanup) = self.cleanup() {
            // The task remains the owner if observation expires; dropping the
            // JoinHandle must not cancel accepted storage or host cleanup.
            match tokio::time::timeout(std::time::Duration::from_secs(10), &mut cleanup).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::warn!(target: super::LOG_TARGET, %error, "unpublished session cleanup task failed"),
                Err(_) => tracing::warn!(target: super::LOG_TARGET, "unpublished session cleanup remains pending"),
            }
        }
    }
}

impl Drop for SessionRuntimeInitGuard {
    fn drop(&mut self) {
        drop(self.cleanup());
    }
}

impl Session {
    #[instrument(target = "codex_core::session::session", name = "session_init", level = "info", skip_all)]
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
        initial_service_tier_warning: Option<String>,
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
        offline_driver: Option<crate::offline_driver::OfflineDriver>,
    ) -> anyhow::Result<Arc<Self>> {
        debug!(
            target: super::LOG_TARGET, "Configuring session: model={}; provider={} (responses)",
            session_configuration.model.as_str(),
            OPENAI_PROVIDER_NAME,
        );
        observe_job_custody();
        let lineage = resolve_thread_lineage(&mut session_configuration, &initial_history);
        let ThreadLineage {
            thread_id,
            tool_history_fork_source,
            ..
        } = lineage;
        let restores_initial_tool_history = matches!(
            &initial_history,
            InitialHistory::Resumed(_) | InitialHistory::Forked(_)
        );
        // One live canonical ledger owner, matching local rollout writer
        // admission. This also fences mutating startup recovery before loading.
        let mut phases = crate::StartupPhaseLog::start("session_init");
        let storage_ownership =
            acquire_session_storage_ownership(config.codex_home.as_path(), thread_id).await?;
        phases.mark("storage_ownership");
        let creates_thread = !matches!(&initial_history, InitialHistory::Resumed(_));
        let startup_timing = StartupTimingState::new(thread_id.to_string());
        let session_id = resolve_session_id(
            &initial_history,
            &session_configuration.session_source,
            &agent_control,
            thread_id,
        );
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
        let thread_persistence_fut = open_live_thread(
            &initial_history,
            &thread_store,
            &config,
            &session_configuration,
            session_id,
            &lineage,
            &selected_capability_roots,
            &initial_auto_compact_window_ids,
        )
        .instrument(info_span!(
            target: super::LOG_TARGET, "session_init.thread_persistence",
            otel.name = "session_init.thread_persistence",
        ));
        let state_db_fut = thread_store.state_db().instrument(info_span!(
            target: super::LOG_TARGET, "session_init.state_db",
            otel.name = "session_init.state_db",
        ));

        let tool_history_fut = load_initial_tool_history(
            &config,
            restores_initial_tool_history,
            tool_history_fork_source,
            thread_id,
        );

        let mcp_runtime_context = mcp_runtime_context(&environment_manager, &session_configuration);
        let auth_and_mcp_fut = load_auth_and_mcp(
            &auth_manager,
            &mcp_manager,
            &config,
            &mcp_thread_init,
            &thread_extension_data,
            &session_configuration.originator,
        )
        .instrument(info_span!(
            target: super::LOG_TARGET, "session_init.auth_mcp",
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
            (auth, mcp_launch),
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
            error!(target: super::LOG_TARGET, "failed to initialize thread persistence: {e:#}");
            e
        })?;
        adopt_opened_history(&mut initial_history, resume_snapshot).await?;
        let mut runtime_init = SessionRuntimeInitGuard::default();
        let session_result: anyhow::Result<Arc<Self>> = async {
            // Already settled by the join above. A rejected config lock fails
            // the start here, through the same rollback as any later error,
            // instead of after coordination, Git, instruction and hook work.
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
            let mut startup_warnings = StartupWarnings::default();

            configuration::append_startup_config_warnings(&config, &mut startup_warnings.post_session_configured_events);
            let session_telemetry = start_session_telemetry(
                thread_id,
                &config,
                &session_configuration,
                &startup_model_info,
                auth.as_ref(),
                &mcp_launch.mcp_servers,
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
                        target: super::LOG_TARGET, "session_init.thread_name_lookup",
                        otel.name = "session_init.thread_name_lookup",
                    )),
            );
            phases.mark("environments");
            let git_workspace = GitWorkspaceCache::new();
            let agents_md_manager = Arc::new(
                AgentsMdManager::new(user_instructions).with_thread_id(thread_id.to_string()),
            );
        // Join independent startup work on the resolved environment.
            let (initial_git_workspace, (), hooks_result) = tokio::join!(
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
                phases.observe_branch(
                    "hooks",
                    build_hooks_for_config(
                        &config,
                        plugins_manager.as_ref(),
                        Arc::clone(&turn_environments) as _,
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
        phases.mark("git_agents_md_hooks");
            session_configuration.thread_name = thread_name.clone();
            export_config_lock_if_configured(&session_configuration, thread_id).await?;
            let mut state = SessionState::new_with_auto_compact_window_ids(
                session_configuration.clone(),
                initial_auto_compact_window_ids,
            );
            state
                .history
                .set_pressure_reasoning_retirement(config.pressure_reasoning_retirement);
            let tool_history_read_only = install_initial_tool_history(
                &mut state,
                initial_tool_history,
                tool_history_fork_source,
                &mut startup_warnings,
            );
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
                startup_warnings.push(warning.clone());
            }
            let hooks = hooks_result
                .map_err(|err| anyhow::Error::new(err).context("hook discovery worker failed"))?;
            for warning in hooks.startup_warnings() {
                startup_warnings.push(warning.clone());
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
            let hooks = hooks.bind_mcp_runtime(Arc::clone(&mcp_runtime), thread_id);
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
                .with_models_manager(Arc::clone(&models_manager))
                .with_startup_timing(Arc::clone(&startup_timing))
                .with_scripted_model(offline_driver.as_ref().map(|driver| Arc::clone(&driver.model))),
                offline_tools: offline_driver.map(|driver| driver.tools),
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
            sess.install_retained_request_capture();
            runtime_init.0 = Some(Arc::clone(&sess));
            if matches!(&initial_history, InitialHistory::New | InitialHistory::Cleared)
                && let EventMsg::ThreadSettingsApplied(settings) = sess.thread_settings_applied_event().await
            {
                sess.live_thread().defer_creation_settings(settings).await;
            }
            sess.schedule_startup_transport_preconnect().await;
            // Dispatch the SessionConfiguredEvent first and then report any errors.
            // If resuming, include converted initial messages in the payload so UIs can render them immediately.
            let mut startup_rollout_facts = StartupRolloutFacts::prepare(&mut initial_history);
            sess.input_queue
                .attach_mailbox_storage(
                    config.codex_home.to_path_buf(),
                    &sess,
                    &storage_ownership,
                    sess.live_thread(),
                    creates_thread,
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
            let session_configured = session_configured_event(
                session_id,
                &lineage,
                &session_configuration,
                session_reasoning_effort,
                initial_messages,
                rollout_path,
            );
            // Startup metadata must be visible immediately without turning an otherwise
            // empty thread into a persisted rollout.
            sess.send_event_raw_without_materializing_rollout(session_configured)
                .await;
            startup_warnings.send(&sess).await;

            // Held to the end of the startup, which owns these elicitations.
            let _startup_route = mcp_launch
                .install(&sess, &session_configuration, mcp_runtime_context)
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
            // Keep both initialization guards armed through the last async send.
            // After committing, spawn can hand off to the loop without yielding.
            if let Some(message) = initial_service_tier_warning {
                sess.send_event_raw(Event {
                    id: INITIAL_SUBMIT_ID.to_owned(),
                    msg: EventMsg::Warning(WarningEvent { message }),
                })
                .await;
            }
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
                if creates_thread {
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
