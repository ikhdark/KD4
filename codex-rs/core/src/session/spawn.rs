//! Turning spawn arguments into a running session.

use super::*;
use codex_model_provider::create_model_provider;
use codex_analytics::AnalyticsEventsClient;
use codex_core_plugins::PluginsManager;
use codex_exec_server::EnvironmentManager;
use codex_extension_api::ExtensionDataInit;
use codex_extension_api::LoadedUserInstructions;
use codex_login::AuthManager;
use codex_models_manager::manager::SharedModelsManager;
use codex_protocol::ThreadId;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_protocol::protocol::InitialHistory;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::protocol::W3cTraceContext;
use codex_thread_store::LocalThreadStore;
use crate::agent::AgentControl;
use crate::attestation::AttestationProvider;
use crate::config::Config;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::exec_policy::ExecPolicyManager;
use crate::mcp::McpManager;
use std::sync::Arc;
use tokio::sync::watch;
use tracing::Instrument;
use tracing::error;
use tracing::info_span;
use tracing::warn;

fn event_channel() -> (async_channel::Sender<Event>, async_channel::Receiver<Event>) {
    // The queue bounds the event count. Only live-only offers are also capped
    // at `MAX_EVENT_BYTES`; required events are never refused for size, so the
    // queue has no fixed byte envelope.
    async_channel::bounded(codex_mcp::event_queue::EVENT_QUEUE_CAPACITY)
}

impl Codex {
    pub(crate) async fn spawn_with_fork_origins(
        args: CodexSpawnArgs,
        fork_origins: DiagnosticOrigins,
    ) -> CodexResult<CodexSpawnOk> {
        let parent_trace = match args.parent_trace {
            Some(trace) => {
                if codex_otel::context_from_w3c_trace_context(&trace).is_some() {
                    Some(trace)
                } else {
                    warn!(target: "codex_core::session", "ignoring invalid thread spawn trace carrier");
                    None
                }
            }
            None => None,
        };
        let thread_spawn_span = info_span!(target: "codex_core::session", "thread_spawn", otel.name = "thread_spawn");
        if let Some(trace) = parent_trace.as_ref() {
            let _ = set_parent_from_w3c_trace_context(&thread_spawn_span, trace);
        }
        Self::spawn_internal(CodexSpawnArgs {
            parent_trace,
            ..args
        }, fork_origins)
        .instrument(thread_spawn_span)
        .await
    }

    async fn spawn_internal(
        args: CodexSpawnArgs,
        fork_origins: DiagnosticOrigins,
    ) -> CodexResult<CodexSpawnOk> {
        let CodexSpawnArgs {
            mut config,
            user_instructions,
            installation_id,
            auth_manager,
            models_manager,
            environment_manager,
            plugins_manager,
            mcp_manager,
            code_mode_session_provider,
            extensions,
            conversation_history,
            session_source,
            forked_from_thread_id,
            parent_thread_id,
            thread_source,
            originator,
            agent_control,
            dynamic_tools,
            metrics_service_name,
            inherited_exec_policy,
            inherited_environments,
            parent_trace: _,
            thread_extension_init,
            supports_openai_form_elicitation,
            analytics_events_client,
            thread_store,
            attestation_provider,
        } = args;
        let (tx_sub, rx_sub) = async_channel::bounded(SUBMISSION_CHANNEL_CAPACITY);
        let (tx_event, rx_event) = event_channel();

        let LoadedUserInstructions {
            instructions: user_instructions,
            warnings: user_instruction_provider_warnings,
        } = user_instructions;
        // TODO(anp) pull startup_warnings out of Config
        config
            .startup_warnings
            .extend(user_instruction_provider_warnings);
        let exec_policy = if let Some(exec_policy) = &inherited_exec_policy {
            Arc::clone(exec_policy)
        } else {
            Arc::new(
                ExecPolicyManager::load(&config.config_layer_stack)
                    .await
                    .map_err(|err| CodexErr::Fatal(format!("failed to load rules: {err}")))?,
            )
        };

        // New registrations remain strict. On restore, quarantine only invalid
        // capabilities so a descriptor defect cannot make history inaccessible.
        let dynamic_tools = if dynamic_tools.is_empty() {
            let mut restored = Vec::new();
            let mut validator = codex_tools::DynamicToolRegistrationValidator::default();
            for tool in conversation_history.get_dynamic_tools().unwrap_or_default() {
                if let Err(error) = validator.validate(&tool) {
                    config
                        .startup_warnings
                        .push(format!("A restored dynamic tool is unavailable: {error}"));
                } else {
                    restored.push(tool);
                }
            }
            restored
        } else {
            codex_tools::validate_dynamic_tools(&dynamic_tools)
                .map_err(CodexErr::InvalidRequest)?;
            dynamic_tools
        };
        let model = models_manager
            .get_default_model(&config.model, config.http_client_factory())
            .await?;

        // Resolve the neutral base instructions from the active model. Config overrides have
        // already been applied by the models manager. Persisted instructions describe the old
        // request and must not pin resumed threads to a stale model prompt.
        let model_info = models_manager
            .get_model_info(
                model.as_str(),
                &config.to_models_manager_config(),
                config.http_client_factory(),
            )
            .await?;
        // Fresh root threads have no reconstruction step. Resolve inherited
        // defaults against the same catalog entry used for session startup.
        if matches!(&conversation_history, InitialHistory::New | InitialHistory::Cleared)
            && !session_source.is_non_root_agent()
            && config.model.is_some()
            && let Some(effort) = &config.model_reasoning_effort
            && config.inherits_reasoning_effort_for_model(&model)
        {
            config.model_reasoning_effort =
                SessionConfiguration::compatible_inherited_effort(&model_info, effort);
        }
        let config = Arc::new(config);
        let base_instructions = model_info.base_instructions.clone();

        // Resume and fork echo the picker selection, not Ultra's internal
        // sampling effort. Preserve the legacy fallback for unsupported settings.
        let selected = config.model_reasoning_effort.as_ref()
            .or(model_info.default_reasoning_level.as_ref());
        let session_reasoning_effort = match selected {
            Some(effort) if model_info.supported_reasoning_levels.iter()
                .any(|level| &level.effort == effort) => Some(effort.clone()),
            _ => crate::client::request_effort_for_model(
                &model_info,
                config.model_reasoning_effort.clone(),
            ),
        };
        let fast_mode_enabled = config.features.enabled(Feature::FastMode);
        let initial_service_tier_warning = unsupported_service_tier_warning(
            config.service_tier.as_deref(),
            fast_mode_enabled,
            &model_info,
        );
        // Preserve the requested preference across metadata refreshes. Sampling
        // still filters unsupported tiers using the current model metadata.
        let service_tier = config.service_tier.clone();
        let persisted_validation = conversation_history
            .get_rollout_items()
            .iter()
            .rev()
            .find_map(|item| match item {
                RolloutItem::TurnContext(context) if context.validation_mode.is_some() => {
                    Some(context)
                }
                _ => None,
            });
        let inherited_validation = agent_control.inherited_validation_context.as_ref();
        let session_configuration = SessionConfiguration {
            provider: create_model_provider(Some(Arc::clone(&auth_manager))),
            model: model.clone(),
            model_reasoning_effort: config.model_reasoning_effort.clone(),
            model_reasoning_summary: config.model_reasoning_summary,
            service_tier,
            validation_mode: inherited_validation
                .map(|context| context.mode)
                .or_else(|| persisted_validation.and_then(|context| context.validation_mode))
                .unwrap_or(config.validation_mode),
            validation_root_turn: inherited_validation
                .map(|context| context.scope.clone())
                .or_else(|| persisted_validation.and_then(|context| context.validation_root_turn.clone())),
            validation_attempts: persisted_validation
                .filter(|context| inherited_validation.is_none_or(|inherited| {
                    context.validation_root_turn.as_ref() == Some(&inherited.scope)
                }))
                .map(|context| context.validation_attempts.clone())
                .unwrap_or_default(),
            developer_instructions: config.developer_instructions.clone(),
            personality: config.personality,
            base_instructions,
            approval_policy: config.permissions.approval_policy.clone(),
            permission_profile_state: session_permission_profile_state_from_config(&config)?,
            windows_sandbox_level: WindowsSandboxLevel::Disabled,
            cwd: config.cwd.clone(),
            workspace_roots: config.workspace_roots.clone(),
            codex_home: config.codex_home.clone(),
            thread_name: None,
            original_config_do_not_use: Arc::clone(&config),
            metrics_service_name,
            app_server_client_name: None,
            app_server_client_version: None,
            session_source,
            forked_from_thread_id,
            parent_thread_id,
            thread_source,
            originator,
            dynamic_tools,
        };

        let (agent_status_tx, agent_status_rx) = watch::channel(AgentStatus::PendingInit);

        let session = Box::pin(Session::new(
            session_configuration,
            session_reasoning_effort,
            model_info,
            config.clone(),
            user_instructions,
            installation_id,
            auth_manager.clone(),
            models_manager.clone(),
            exec_policy,
            tx_event.clone(),
            agent_status_tx.clone(),
            conversation_history,
            fork_origins,
            initial_service_tier_warning,
            plugins_manager,
            mcp_manager.clone(),
            code_mode_session_provider,
            extensions,
            thread_extension_init,
            supports_openai_form_elicitation,
            agent_control,
            environment_manager,
            inherited_environments,
            analytics_events_client,
            thread_store,
            attestation_provider,
        ))
        .await
        .map_err(|e| {
            error!(target: "codex_core::session", "Failed to create session: {e:#}");
            map_session_init_error(&e)
        })?;
        // Initialization may rejoin a tree with live workers. Publish only
        // after it succeeds, using the session-bound shared preference.
        if session.session_id() == SessionId::from(session.thread_id) {
            session
                .services
                .agent_control
                .set_root_service_tier(config.service_tier.clone());
        }
        let thread_id = session.thread_id;

        // This task will run until Op::Shutdown is received.
        let session_for_loop = Arc::clone(&session);
        let session_loop_handle = tokio::spawn(async move {
            submission_loop(Arc::clone(&session_for_loop), rx_sub)
                .instrument(info_span!(target: "codex_core::session", "session_loop", thread_id = %thread_id))
                .await;
            session_for_loop.terminal_tasks.close();
        });
        let submission_loop_termination = session
            .submission_loop_termination
            .get_or_init(|| session_loop_termination_from_handle(session_loop_handle))
            .clone();
        // Keep the full completion used by admission waiters,
        // while direct shutdown only observes the submission loop.
        let terminal_tasks = session.terminal_tasks.clone();
        let session_loop_termination = async move {
            submission_loop_termination.await?;
            terminal_tasks.wait().await;
            Ok(())
        }
        .boxed()
        .shared();
        let codex = Codex {
            tx_sub,
            rx_event,
            agent_status: agent_status_rx,
            session,
            session_loop_termination,
        };

        Ok(CodexSpawnOk { codex, thread_id })
    }
}

fn session_permission_profile_state_from_config(
    config: &Config,
) -> CodexResult<PermissionProfileState> {
    Ok(config.permissions.permission_profile_state().clone())
}

pub(crate) struct CodexSpawnArgs {
    pub(crate) config: Config,
    pub(crate) user_instructions: LoadedUserInstructions,
    pub(crate) installation_id: String,
    pub(crate) auth_manager: Arc<AuthManager>,
    pub(crate) models_manager: SharedModelsManager,
    pub(crate) environment_manager: Arc<EnvironmentManager>,
    pub(crate) plugins_manager: Arc<PluginsManager>,
    pub(crate) mcp_manager: Arc<McpManager>,
    pub(crate) code_mode_session_provider: Arc<dyn codex_code_mode::CodeModeSessionProvider>,
    pub(crate) extensions: Arc<codex_extension_api::ExtensionRegistry<crate::config::Config>>,
    pub(crate) conversation_history: InitialHistory,
    pub(crate) session_source: SessionSource,
    pub(crate) forked_from_thread_id: Option<ThreadId>,
    pub(crate) parent_thread_id: Option<ThreadId>,
    pub(crate) thread_source: Option<ThreadSource>,
    pub(crate) originator: String,
    pub(crate) agent_control: AgentControl,
    pub(crate) dynamic_tools: Vec<DynamicToolSpec>,
    pub(crate) metrics_service_name: Option<String>,
    pub(crate) inherited_exec_policy: Option<Arc<ExecPolicyManager>>,
    pub(crate) inherited_environments: Option<TurnEnvironmentSnapshot>,
    pub(crate) parent_trace: Option<W3cTraceContext>,
    pub(crate) thread_extension_init: ExtensionDataInit,
    pub(crate) supports_openai_form_elicitation: bool,
    pub(crate) analytics_events_client: Option<AnalyticsEventsClient>,
    pub(crate) thread_store: Arc<LocalThreadStore>,
    pub(crate) attestation_provider: Option<Arc<dyn AttestationProvider>>,
}
