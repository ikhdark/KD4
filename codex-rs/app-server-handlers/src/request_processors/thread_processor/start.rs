use super::ThreadRequestProcessor;
use super::core_thread_write_error;
use super::projection::build_thread_from_snapshot;
use super::unsupported_thread_store_operation;
use codex_app_server_protocol_types::SelectedCapabilityRoot;
use codex_extension_api::ExtensionDataInit;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_thread_store::LocalThreadStore;
use codex_tools::validate_dynamic_tools;
use crate::error_code::method_not_found;
use crate::request_processors::Arc;
use crate::request_processors::CodexErr;
use crate::request_processors::ConfigEditsBuilder;
use crate::request_processors::ConfigManager;
use crate::request_processors::ConfigOverrides;
use crate::request_processors::ConfigWarningNotification;
use crate::request_processors::ConnectionRequestId;
use crate::request_processors::DynamicToolSpec;
use crate::request_processors::EnsureConversationListenerResult;
use crate::request_processors::HashMap;
use crate::request_processors::InitialHistory;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::LOCAL_FS;
use crate::request_processors::ListenerTaskContext;
use crate::request_processors::NewThread;
use crate::request_processors::RequestContext;
use crate::request_processors::Result;
use crate::request_processors::ServerNotification;
use crate::request_processors::StartThreadOptions;
use crate::request_processors::StoreThreadMetadataPatch;
use crate::request_processors::ThreadStartParams;
use crate::request_processors::ThreadStartResponse;
use crate::request_processors::ThreadStore;
use crate::request_processors::ThreadStoreError;
use crate::request_processors::TomlValue;
use crate::request_processors::TrustLevel;
use crate::request_processors::W3cTraceContext;
use crate::request_processors::config_errors::ConfigLoadResultExt;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use crate::request_processors::is_config_generation_changed;
use crate::request_processors::project_trust_key;
use crate::request_processors::resolve_root_git_project_for_trust;
use crate::request_processors::resolve_runtime_workspace_roots;
use crate::request_processors::resolve_thread_status;
use crate::request_processors::thread_access::set_app_server_client_info;
use crate::request_processors::thread_response_active_permission_profile;
use crate::request_processors::thread_started_notification;
use crate::request_processors::warn;
use tracing::Instrument;

const MAX_THREAD_START_CONFIG_ATTEMPTS: usize = 3;

impl ThreadRequestProcessor {
    pub(crate) async fn thread_start(
        &self,
        request_id: ConnectionRequestId,
        params: ThreadStartParams,
        app_server_client_name: Option<String>,
        app_server_client_version: Option<String>,
        supports_openai_form_elicitation: bool,
        request_context: RequestContext,
    ) -> Result<(), JSONRPCErrorError> {
        let ThreadStartParams {
            model,
            service_tier,
            cwd,
            runtime_workspace_roots,
            approval_policy,
            permissions,
            config,
            service_name,
            base_instructions,
            developer_instructions,
            dynamic_tools,
            selected_capability_roots,
            experimental_raw_events,
            personality,
            session_start_source,
            thread_source,
            project_id,
        } = params;
        if let Some(id) = project_id.as_ref() {
            if id.is_empty() {
                return Err(invalid_request("projectId must not be empty"));
            }
            let project =
                self.thread_store
                    .read_project(id.clone())
                    .await
                    .map_err(|err| match err {
                        ThreadStoreError::Unsupported { operation } => {
                            unsupported_thread_store_operation(operation)
                        }
                        err => internal_error(format!("failed to read project: {err}")),
                    })?;
            if project.is_none() {
                return Err(invalid_request(format!("project not found: {id}")));
            }
        }
        let runtime_workspace_roots = runtime_workspace_roots.map(resolve_runtime_workspace_roots);
        let typesafe_overrides = self.build_thread_config_overrides(
            model,
            service_tier,
            cwd,
            runtime_workspace_roots,
            approval_policy,
            permissions,
            base_instructions,
            developer_instructions,
            personality,
        );
        let listener_task_context = self.listener_task_context();
        let request_trace = request_context.request_trace();
        let config_manager = self.config_manager.clone();
        let initial_config_warnings = Arc::clone(&self.initial_config_warnings);
        let outgoing = Arc::clone(&listener_task_context.outgoing);
        let error_request_id = request_id.clone();
        let thread_store = Arc::clone(&self.thread_store);
        let thread_start_task = async move {
            let thread_start_started_at = std::time::Instant::now();
            let selected_capability_roots = selected_capability_roots.unwrap_or_default();
            for attempt in 1..=MAX_THREAD_START_CONFIG_ATTEMPTS {
                let result = Self::thread_start_task(
                    listener_task_context.clone(),
                    Arc::clone(&thread_store),
                    config_manager.clone(),
                    request_id.clone(),
                    app_server_client_name.clone(),
                    app_server_client_version.clone(),
                    supports_openai_form_elicitation,
                    config.clone(),
                    typesafe_overrides.clone(),
                    dynamic_tools.clone(),
                    selected_capability_roots.clone(),
                    session_start_source,
                    thread_source.clone(),
                    project_id.clone(),
                    service_name.clone(),
                    experimental_raw_events,
                    request_trace.clone(),
                    Arc::clone(&initial_config_warnings),
                    thread_start_started_at,
                )
                .await;
                match result {
                    Ok(()) => break,
                    Err(error)
                        if is_config_generation_changed(&error)
                            && attempt < MAX_THREAD_START_CONFIG_ATTEMPTS =>
                    {
                        // Only unadmitted attempts with confirmed rollback may
                        // reach this path. Reload all config and recheck policy;
                        // never replay an accepted thread/start or a policy denial.
                        warn!(target: "codex_app_server_handlers::request_processors::thread_processor",
                            attempt,
                            "configuration changed during thread/start; retrying admission"
                        );
                    }
                    Err(error) => {
                        outgoing.send_error(error_request_id, error).await;
                        break;
                    }
                }
            }
        };
        thread_start_task.instrument(request_context.span()).await;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn thread_start_task(
        listener_task_context: ListenerTaskContext,
        thread_store: Arc<LocalThreadStore>,
        config_manager: ConfigManager,
        request_id: ConnectionRequestId,
        app_server_client_name: Option<String>,
        app_server_client_version: Option<String>,
        supports_openai_form_elicitation: bool,
        config_overrides: Option<HashMap<String, serde_json::Value>>,
        typesafe_overrides: ConfigOverrides,
        dynamic_tools: Option<Vec<DynamicToolSpec>>,
        selected_capability_roots: Vec<SelectedCapabilityRoot>,
        session_start_source: Option<codex_app_server_protocol_types::ThreadStartSource>,
        thread_source: Option<codex_protocol::protocol::ThreadSource>,
        project_id: Option<String>,
        service_name: Option<String>,
        experimental_raw_events: bool,
        request_trace: Option<W3cTraceContext>,
        initial_config_warnings: Arc<Vec<ConfigWarningNotification>>,
        thread_start_started_at: std::time::Instant,
    ) -> Result<(), JSONRPCErrorError> {
        let dynamic_tools = dynamic_tools.unwrap_or_default();
        if !dynamic_tools.is_empty() {
            validate_dynamic_tools(&dynamic_tools).map_err(invalid_request)?;
        }
        let mut phases = codex_core::StartupPhaseLog::start("thread_start");
        let requested_cwd = typesafe_overrides.cwd.clone();
        let mut policy_generation = config_manager.policy_generation();
        let mut config = config_manager
            .load_with_overrides(config_overrides.clone(), typesafe_overrides.clone())
            .await
            .map_config_load_error()?;
        phases.mark("config_load");

        // Preserve explicit write/full-access trust intent from config resolution.
        // KD4's forced full access is execution policy, not a new trust decision:
        // an old read-only request must not authorize project config or hooks.
        if requested_cwd.is_some()
            && config.active_project.trust_level.is_none()
            && config.explicit_permissions_trust_project
        {
            let trust_target = resolve_root_git_project_for_trust(LOCAL_FS.as_ref(), &config.cwd)
                .await
                .unwrap_or_else(|| config.cwd.clone());
            let current_cli_overrides = config_manager.current_cli_overrides();
            let cli_overrides_with_trust;
            // A directory outside any project (no root marker, git checkout or
            // project-local config) is trusted for this thread only. Persisting
            // it rewrites the user's config.toml for every scratch cwd and would
            // pre-approve project config created there later; upstream skips the
            // write for the same reason (`is_projectless`).
            let persisted = if config.config_layer_stack.is_projectless() {
                false
            } else if let Err(err) = ConfigEditsBuilder::for_config(&config)
                .set_project_trust_level(trust_target.as_path(), TrustLevel::Trusted)
                .apply()
                .await
            {
                warn!(target: "codex_app_server_handlers::request_processors::thread_processor",
                    "failed to persist trusted project state for {}; continuing with in-memory trust for this thread: {err}",
                    trust_target.display()
                );
                false
            } else {
                true
            };
            let cli_overrides_for_reload = if !persisted {
                let mut project = toml::map::Map::new();
                project.insert(
                    "trust_level".to_string(),
                    TomlValue::String("trusted".to_string()),
                );
                let mut projects = toml::map::Map::new();
                projects.insert(
                    project_trust_key(trust_target.as_path()),
                    TomlValue::Table(project),
                );
                cli_overrides_with_trust = current_cli_overrides
                    .iter()
                    .cloned()
                    .chain(std::iter::once((
                        "projects".to_string(),
                        TomlValue::Table(projects),
                    )))
                    .collect::<Vec<_>>();
                cli_overrides_with_trust.as_slice()
            } else {
                current_cli_overrides.as_slice()
            };

            if persisted {
                // The trust edit bypasses ConfigManager, and this reload repeats the
                // first load's cache key; without invalidation it returns pre-trust
                // config. The in-memory override changes the key, so it needs none.
                config_manager.invalidate_load_cache();
                policy_generation = config_manager.policy_generation();
            }
            config = config_manager
                .load_with_cli_overrides(
                    cli_overrides_for_reload,
                    config_overrides,
                    typesafe_overrides,
                    /*fallback_cwd*/ None,
                )
                .await
                .map_config_load_error()?;
        }
        phases.mark("project_trust");

        if let Ok(Some(err)) =
            codex_core::check_execpolicy_for_warnings(&config.config_layer_stack).await
        {
            let notification = crate::exec_policy_config_warning(&err);
            if !initial_config_warnings.contains(&notification) {
                listener_task_context
                    .outgoing
                    .send_server_notification_to_connections(
                        &[request_id.connection_id],
                        ServerNotification::ConfigWarning(notification),
                    )
                    .await;
            }
        }

        phases.mark("execpolicy");
        // Count callable functions rather than top-level namespace containers.
        let dynamic_tool_count: usize = dynamic_tools
            .iter()
            .map(|tool| match tool {
                DynamicToolSpec::Function(_) => 1,
                DynamicToolSpec::Namespace(namespace) => namespace.tools.len(),
            })
            .sum();
        let mut thread_extension_init = ExtensionDataInit::new();
        if !selected_capability_roots.is_empty() {
            thread_extension_init.insert(selected_capability_roots);
        }
        let create_thread_started_at = std::time::Instant::now();
        config_manager
            .validate_policy_generation(policy_generation)
            .map_config_load_error()?;
        // Cover the thread's skill roots before Session::new loads skills. Edits
        // made before a watcher covers a root are unobservable, so a snapshot taken
        // earlier cannot be certified and the listener's own registration would
        // discard it, rescanning on the first turn. Holding this lease across session
        // creation makes the listener's registration find the roots already covered.
        // It drops when this attempt returns, after the listener holds its own. A
        // failure here is reported again by that registration.
        let _skills_watch_lease = listener_task_context
            .skills_watcher
            .register_thread_config(
                &config,
                listener_task_context.thread_manager.as_ref(),
            )
            .await
            .unwrap_or_else(|err| {
                tracing::debug!(target: "codex_app_server_handlers::request_processors::thread_processor", "skills watcher pre-registration failed: {err}");
                Default::default()
            });
        phases.mark("skills_watch");
        // Match project deletion's publication owner. Validate again under it,
        // since config loading may have overlapped deletion after initial validation.
        let project_permit = if let Some(id) = project_id.as_ref() {
            let permit = listener_task_context
                .thread_list_state_permit
                .acquire_publication()
                .await;
            if thread_store
                .read_project(id.clone())
                .await
                .map_err(|error| internal_error(error.to_string()))?
                .is_none()
            {
                return Err(invalid_request(format!("project not found: {id}")));
            }
            Some(permit)
        } else {
            None
        };
        config_manager
            .validate_policy_generation(policy_generation)
            .map_config_load_error()?;
        let NewThread {
            thread_id,
            thread,
            session_configured,
            ..
        } = crate::bespoke_event_handling::with_startup_mcp_elicitation(
            Arc::clone(&listener_task_context.outgoing),
            request_id.connection_id,
            listener_task_context
                .thread_manager
                .start_thread_with_options(StartThreadOptions {
                    config,
                    initial_history: match session_start_source
                        .unwrap_or(codex_app_server_protocol_types::ThreadStartSource::Startup)
                    {
                        codex_app_server_protocol_types::ThreadStartSource::Startup => {
                            InitialHistory::New
                        }
                        codex_app_server_protocol_types::ThreadStartSource::Clear => {
                            InitialHistory::Cleared
                        }
                    },
                    session_source: None,
                    thread_source,
                    dynamic_tools,
                    metrics_service_name: service_name,
                    parent_trace: request_trace,
                    thread_extension_init,
                    supports_openai_form_elicitation,
                })
                .instrument(tracing::info_span!(target: "codex_app_server_handlers::request_processors::thread_processor",
                    "app_server.thread_start.create_thread",
                    otel.name = "app_server.thread_start.create_thread",
                    thread_start.dynamic_tool_count = dynamic_tool_count,
                )),
        )
        .await
        .map_err(|err| match err {
            CodexErr::InvalidRequest(message) => invalid_request(message),
            CodexErr::UnsupportedOperation(message) => method_not_found(message),
            err => internal_error(format!("error creating thread: {err}")),
        })?;
        phases.mark("start_thread");
        let session_telemetry = thread.session_telemetry();
        if let Err(error) = config_manager
            .validate_policy_generation(policy_generation)
            .map_config_load_error()
        {
            if !listener_task_context
                .thread_manager
                .rollback_thread_spawn(thread_id, &thread)
                .await
            {
                return Err(internal_error(format!(
                    "{error_message}; failed to roll back thread {thread_id}; admission was not retried",
                    error_message = error.message,
                )));
            }
            return Err(error);
        }
        session_telemetry.record_startup_phase(
            "thread_start_create_thread",
            create_thread_started_at.elapsed(),
            Some("ready"),
        );

        let setup_result = async {
            if let Some(id) = project_id.as_ref() {
                listener_task_context
                    .thread_manager
                    .update_thread_metadata(
                        thread_id,
                        StoreThreadMetadataPatch {
                            project_id: Some(Some(id.clone())),
                            ..Default::default()
                        },
                        true,
                    )
                    .await
                    .map_err(|err| core_thread_write_error("assign initial project", err))?;
            }
            set_app_server_client_info(
                thread.as_ref(),
                app_server_client_name,
                app_server_client_version,
            )
            .await
        }
        .await;
        if let Err(err) = setup_result {
            if !listener_task_context
                .thread_manager
                .rollback_thread_spawn(thread_id, &thread)
                .await
            {
                warn!(target: "codex_app_server_handlers::request_processors::thread_processor", "failed to roll back thread {thread_id} after thread/start setup failed");
            }
            return Err(err);
        }

        // Listener readiness is a prerequisite of a successful setup response.
        match crate::request_processors::thread_lifecycle::ensure_conversation_listener_for_instance(
            listener_task_context.clone(),
            thread_id,
            Arc::clone(&thread),
            request_id.connection_id,
            experimental_raw_events,
        )
        .await
        {
            Ok(EnsureConversationListenerResult::Attached) => {}
            Ok(EnsureConversationListenerResult::ConnectionClosed) => {
                crate::request_processors::thread_lifecycle::supervise_unsubscribed_thread(
                    listener_task_context.clone(), thread_id, Arc::clone(&thread),
                ).await?;
                return Err(invalid_request(
                    "thread/start connection closed during setup",
                ));
            }
            Err(error) => {
                listener_task_context
                    .thread_manager
                    .rollback_thread_spawn(thread_id, &thread)
                    .await;
                return Err(error);
            }
        }

        if dynamic_tool_count > 0 {
            listener_task_context
                .outgoing
                .register_dynamic_tool_owner(thread_id, request_id.connection_id)
                .await;
        }
        let instruction_sources = thread.legacy_instruction_sources().await;
        let config_snapshot = thread
            .config_snapshot()
            .instrument(tracing::info_span!(target: "codex_app_server_handlers::request_processors::thread_processor",
                "app_server.thread_start.config_snapshot",
                otel.name = "app_server.thread_start.config_snapshot",
            ))
            .await;
        let mut thread = build_thread_from_snapshot(
            thread_id,
            session_configured.session_id.to_string(),
            &config_snapshot,
            session_configured.rollout_path.clone(),
            &thread,
        );
        thread.project_id = project_id;

        listener_task_context
            .thread_watch_manager
            .upsert_thread_silently(&thread)
            .instrument(tracing::info_span!(target: "codex_app_server_handlers::request_processors::thread_processor",
                "app_server.thread_start.upsert_thread",
                otel.name = "app_server.thread_start.upsert_thread",
            ))
            .await;

        thread.status = resolve_thread_status(
            listener_task_context
                .thread_watch_manager
                .loaded_status_for_thread(&thread.id)
                .instrument(tracing::info_span!(target: "codex_app_server_handlers::request_processors::thread_processor",
                    "app_server.thread_start.resolve_status",
                    otel.name = "app_server.thread_start.resolve_status",
                ))
                .await,
            /*has_in_progress_turn*/ false,
        );

        let cwd = config_snapshot.cwd().clone();
        let active_permission_profile =
            thread_response_active_permission_profile(config_snapshot.active_permission_profile);
        let permission_profile = config_snapshot.permission_profile.clone();
        let thread_originator = config_snapshot.originator.clone();

        let notif = thread_started_notification(&mut thread);
        let response = ThreadStartResponse {
            thread,
            model: config_snapshot.model,
            model_provider: OPENAI_PROVIDER_ID.to_string(),
            service_tier: config_snapshot.service_tier,
            cwd,
            runtime_workspace_roots: config_snapshot.workspace_roots,
            instruction_sources,
            approval_policy: config_snapshot.approval_policy.into(),
            approvals_reviewer: codex_app_server_protocol_types::ApprovalsReviewer::User,
            sandbox: None,
            permission_profile,
            active_permission_profile,
            reasoning_effort: config_snapshot.reasoning_effort,
        };
        let _publication_delivery = project_permit.map(|permit| {
            listener_task_context
                .thread_list_state_permit
                .publication_delivery(permit, thread_id, None)
        });
        listener_task_context
            .outgoing
            .send_response_with_thread_originator(request_id, response, thread_originator)
            .instrument(tracing::info_span!(target: "codex_app_server_handlers::request_processors::thread_processor",
                "app_server.thread_start.send_response",
                otel.name = "app_server.thread_start.send_response",
            ))
            .await;

        listener_task_context
            .outgoing
            .send_server_notification(ServerNotification::ThreadStarted(notif))
            .instrument(tracing::info_span!(target: "codex_app_server_handlers::request_processors::thread_processor",
                "app_server.thread_start.notify_started",
                otel.name = "app_server.thread_start.notify_started",
            ))
            .await;
        session_telemetry.record_startup_phase(
            "thread_start_total",
            thread_start_started_at.elapsed(),
            Some("ready"),
        );
        Ok(())
    }
}
