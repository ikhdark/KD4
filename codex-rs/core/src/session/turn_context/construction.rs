use super::*;
use crate::git_workspace::GitWorkspaceMetadataSource;
use codex_file_system::FileSystemSandboxContext;
use codex_protocol::SessionId;
use tracing::instrument;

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
        && left.features == right.features
}

impl Session {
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
                && candidate.model.as_deref() == Some(session_configuration.model.as_str())
                && candidate.workspace_roots == session_configuration.workspace_roots
                && candidate.permissions == permissions
                && candidate.model_reasoning_effort == session_configuration.model_reasoning_effort.clone()
                && candidate.model_reasoning_summary == session_configuration.model_reasoning_summary
                && candidate.service_tier == session_configuration.service_tier
                && candidate.validation_mode == session_configuration.validation_mode
                && candidate.personality == session_configuration.personality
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
        per_turn_config.model = Some(session_configuration.model.clone());
        per_turn_config.workspace_roots = session_configuration.workspace_roots.clone();
        per_turn_config.permissions = permissions;
        per_turn_config.model_reasoning_effort = session_configuration.model_reasoning_effort.clone();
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
        provider: SharedModelProvider,
        session_configuration: &SessionConfiguration,

        per_turn_config: Arc<Config>,
        model_info: ModelInfo,
        available_models: Arc<Vec<ModelPreset>>,
        environments: TurnEnvironmentSnapshot,
        git_metadata_source: Option<GitWorkspaceMetadataSource>,
        sub_id: String,
        skills_snapshot: HostSkillsSnapshot,
    ) -> TurnContext {
        let configured_reasoning_effort =
            session_configuration.model_reasoning_effort.clone();
        let reasoning_effort = configured_reasoning_effort.clone();
        let reasoning_summary = session_configuration
            .model_reasoning_summary
            .unwrap_or(model_info.default_reasoning_summary);
        let session_telemetry = session_telemetry.clone().with_model(
            session_configuration.model.as_str(),
            model_info.slug.as_str(),
        );
        let session_source = session_configuration.session_source.clone();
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
            auth_manager,
            model_info,
            session_telemetry: session_telemetry_for_context,
            provider,
            configured_reasoning_effort,
            reasoning_effort,
            late_reasoning_effort: Default::default(),
            reasoning_summary,
            session_source,
            parent_thread_id: session_configuration.parent_thread_id,
            originator: session_configuration.originator.clone(),
            environments,
            current_date: Some(current_date),
            timezone: Some(timezone),
            app_server_client_name: session_configuration.app_server_client_name.clone(),
            developer_instructions: session_configuration.developer_instructions.clone(),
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
    ) -> CodexResult<Arc<TurnContext>> {
        self.new_turn_context_from_configuration(
            sub_id,
            session_configuration,
            final_output_json_schema,
            /*enrich_git_metadata*/ true,
            /*admitted_turn_start*/ true,
        )
        .await
    }

    async fn new_startup_prewarm_turn_from_configuration(
        &self,
        sub_id: String,
        session_configuration: SessionConfiguration,
    ) -> CodexResult<Arc<TurnContext>> {
        self.new_turn_context_from_configuration(
            sub_id,
            session_configuration,
            /*final_output_json_schema*/ None,
            /*enrich_git_metadata*/ false,
            /*admitted_turn_start*/ false,
        )
        .await
    }

    #[instrument(target = "codex_core::session::turn_context", name = "turn_context.build", level = "trace", skip_all)]
    async fn new_turn_context_from_configuration(
        &self,
        sub_id: String,
        session_configuration: SessionConfiguration,
        final_output_json_schema: Option<Option<Arc<PreparedOutputSchema>>>,
        enrich_git_metadata: bool,
        admitted_turn_start: bool,
    ) -> CodexResult<Arc<TurnContext>> {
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
        let cwd = turn_environments.cwd().unwrap_or_else(|| session_configuration.cwd()).clone();
        let previous_config = self.turn_config_cache.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let per_turn_config = Self::build_per_turn_config_with_reuse(
            &session_configuration, cwd.clone(), previous_config.as_ref(),
        );
        drop(previous_config);
        // Keep the plugin/skill dependency chain independent of the catalog,
        // but resolve model metadata and picker entries from one catalog snapshot.
        let models_config = per_turn_config.to_models_manager_config();
        let (selection, skills_snapshot) = tokio::try_join!(
            self.services.models_manager.get_model_info_and_available_models(
                session_configuration.model.as_str(),
                &models_config,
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
                    .map(|_| FileSystemSandboxContext::default());
                Ok(self.services
                    .skills_service
                    .snapshot_for_config(&skills_input, fs, repository_sandbox.as_ref())
                    .await)
            },
        )?;
        let model_info = selection.model_info;
        let available_models = selection.available_models;
        self.services
            .thread_extension_data
            .insert(model_info.clone());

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
        turn_context.turn_timing_state.bind_detail_archive(
            &turn_context.config.codex_home, &self.thread_id.to_string(), &turn_context.sub_id,
        );
        turn_context
            .turn_timing_state
            .bind_live_phase_events(turn_context.sub_id.clone(), self.tx_event.clone());
        let turn_context = Arc::new(turn_context);
        if enrich_git_metadata && turn_context.environments.primary().is_some() {
            turn_context.turn_metadata_state.spawn_git_enrichment_task();
        }
        Ok(turn_context)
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

        if let Some(message) = self.services.code_mode_service.take_unavailable_warning() {
            self.send_event(tc, EventMsg::Warning(WarningEvent { message }))
                .await;
        }
    }

    pub(crate) async fn new_default_turn(&self) -> CodexResult<Arc<TurnContext>> {
        self.new_default_turn_with_sub_id(self.next_internal_sub_id())
            .await
    }

    pub(crate) async fn new_default_turn_with_sub_id(&self, sub_id: String) -> CodexResult<Arc<TurnContext>> {
        let session_configuration = self.default_turn_configuration().await;
        self.new_turn_context_from_configuration(
            sub_id,
            session_configuration,
            /*final_output_json_schema*/ None,
            /*enrich_git_metadata*/ true,
            /*admitted_turn_start*/ false,
        )
        .await
    }

    /// Default-settings context for an admitted regular turn start, such as a
    /// mailbox or idle-work wake.
    pub(crate) async fn new_default_admitted_turn_with_sub_id(
        &self,
        sub_id: String,
    ) -> CodexResult<Arc<TurnContext>> {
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
    ) -> CodexResult<Arc<TurnContext>> {
        let session_configuration = self.default_turn_configuration().await;
        self.new_startup_prewarm_turn_from_configuration(sub_id, session_configuration)
            .await
    }

    async fn default_turn_configuration(&self) -> SessionConfiguration {
        let state = self.state.lock().await;
        state.session_configuration.clone()
    }
}
