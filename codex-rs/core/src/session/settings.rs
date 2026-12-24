use super::*;
use crate::config::resolve_tool_suggest_config_from_layer_stack;
use codex_hooks::HooksConfig;
use codex_protocol::protocol::ThreadSettingsAppliedEvent;
use codex_protocol::protocol::ThreadSettingsSnapshot;
use codex_config::ConfigLayerStackOrdering;

enum RuntimeRefresh<'a> {
    UserLayer,
    RebuiltThread,
    Queued(&'a Arc<McpServerRefreshConfig>),
}

impl Session {
    pub(crate) async fn thread_settings_applied_event(&self) -> EventMsg {
        let snapshot = {
            let state = self.state.lock().await;
            state.session_configuration.thread_config_snapshot()
        };
        Self::thread_settings_event_from_snapshot(snapshot)
    }

    fn thread_settings_event_from_snapshot(snapshot: ThreadConfigSnapshot) -> EventMsg {
        EventMsg::ThreadSettingsApplied(ThreadSettingsAppliedEvent {
            thread_settings: ThreadSettingsSnapshot {
                model: snapshot.model,
                model_provider_id: OPENAI_PROVIDER_ID.to_owned(),
                service_tier: Some(snapshot.service_tier),
                developer_instructions: Some(snapshot.developer_instructions),
                approval_policy: snapshot.approval_policy,
                permission_profile: snapshot.permission_profile,
                active_permission_profile: Some(snapshot.active_permission_profile),
                workspace_roots: Some(snapshot.workspace_roots),
                profile_workspace_roots: Some(snapshot.profile_workspace_roots),
                windows_sandbox_level: Some(snapshot.windows_sandbox_level),
                cwd: snapshot.cwd,
                reasoning_effort: Some(snapshot.reasoning_effort),
                reasoning_summary: Some(snapshot.reasoning_summary),
                personality: Some(snapshot.personality),
            },
        })
    }

    pub(crate) async fn persist_thread_settings_snapshot(&self) -> std::io::Result<()> {
        let event = self.thread_settings_applied_event().await;
        self.persist_rollout_items_durable(&[RolloutItem::EventMsg(event)])
            .await
    }

    pub(crate) async fn persist_thread_settings_snapshot_if_unmaterialized(
        &self,
    ) -> std::io::Result<bool> {
        let path = self.current_rollout_path().await.map_err(std::io::Error::other)?;
        if codex_rollout::existing_rollout_path(&path).await.is_some() {
            return Ok(false);
        }
        self.persist_thread_settings_snapshot().await?;
        Ok(true)
    }

    pub(crate) async fn update_settings(
        &self,
        updates: SessionSettingsUpdate,
    ) -> ConstraintResult<()> {
        self.update_settings_and_get(&updates, /*serialize_turn*/ false)
            .await
            .map(|_| ())
    }

    pub(super) async fn update_settings_and_get(
        &self,
        updates: &SessionSettingsUpdate,
        serialize_turn: bool,
    ) -> ConstraintResult<SessionConfiguration> {
        match self
            .update_settings_and_get_inner(updates, serialize_turn, false)
            .await
        {
            Ok(configuration) => Ok(configuration),
            Err(ThreadSettingsUpdateError::Invalid(error)) => Err(error),
            Err(ThreadSettingsUpdateError::Persistence(_)) => {
                unreachable!("non-durable settings updates do not write persistence")
            }
        }
    }

    pub(crate) async fn update_settings_durable(
        &self,
        updates: &SessionSettingsUpdate,
    ) -> Result<EventMsg, ThreadSettingsUpdateError> {
        let configuration = self
            .update_settings_and_get_inner(updates, true, true)
            .await?;
        Ok(Self::thread_settings_event_from_snapshot(
            configuration.thread_config_snapshot(),
        ))
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serialize settings projection, persistence and commit against concurrent accepted updates"
    )]
    async fn update_settings_and_get_inner(
        &self,
        updates: &SessionSettingsUpdate,
        serialize_turn: bool,
        persist: bool,
    ) -> Result<SessionConfiguration, ThreadSettingsUpdateError> {
        // Keep contributor notifications in their accepted settings order, including
        // updates that require neither durable persistence nor environment changes.
        let notify_config_contributors = !self.services.extensions.config_contributors().is_empty();
        let _refresh_guard = if notify_config_contributors || serialize_turn
            || updates.model.is_some()
            || updates.reasoning_effort.is_some()
            || updates.permission_profile.is_some()
            || updates.cwd.is_some()
            || updates.workspace_roots.is_some()
        {
            let Ok(refresh_guard) = self.configuration_update_lock.acquire().await else {
                unreachable!("configuration update semaphore is never closed");
            };
            Some(refresh_guard)
        } else {
            None
        };
        // Model and effort updates are serialized above. Release the state lock
        // for catalog I/O and apply to the latest state, not the lookup snapshot.
        let mut projected = updates.clone();
        if updates.model.is_some() && updates.reasoning_effort.is_none() {
            let current = self.state.lock().await.session_configuration.clone();
            current.resolve_model_switch(&self.services.models_manager, &mut projected).await?;
        }
        let (previous_config, new_config, updated) = {
            let mut state = self.state.lock().await;
            let updated = match state.session_configuration.apply_async(projected).await {
                Ok(updated) => updated,
                Err(err) => {
                    warn!(target: "codex_core::session", "rejected session settings update: {err}");
                    return Err(ThreadSettingsUpdateError::Invalid(err));
                }
            };

            let previous_config = notify_config_contributors
                .then(|| Self::build_effective_session_config(&state.session_configuration));
            let new_config =
                notify_config_contributors.then(|| Self::build_effective_session_config(&updated));
            if persist {
                let event =
                    Self::thread_settings_event_from_snapshot(updated.thread_config_snapshot());
                let metadata_result = self
                    .persist_rollout_items_with_metadata_result(&[RolloutItem::EventMsg(event)])
                    .await?;
                if let Err(error) = metadata_result {
                    // The exact settings event was flushed. A later barrier can recover
                    // pending metadata; do not reject or resubmit the settings event.
                    warn!(target: "codex_core::session", %error, thread_id = %self.thread_id, "thread settings flushed but metadata settlement failed");
                }
            }
            // Publish the new configuration after its rollout write barrier succeeds.
            state.session_configuration = updated.clone();
            if updates.service_tier.is_some()
                && self.session_id() == SessionId::from(self.thread_id)
            {
                self.services
                    .agent_control
                    .set_root_service_tier(updated.service_tier.clone());
            }
            // Publish live policy at the accepted settings boundary, never from
            // an async context builder (including speculative startup previews).
            let mcp_runtime = self.services.latest_mcp_runtime();
            mcp_runtime
                .manager()
                .set_approval_policy(&updated.approval_policy);
            mcp_runtime
                .manager()
                .set_permission_profile(updated.permission_profile());
            // Restating the same cwd must not invalidate the tool router.
            if updates.cwd.is_some()
                && self.services.turn_environments.update_cwd(updated.cwd())
            {
                self.services.advance_planning_generation(&mut state);
            }
            (previous_config, new_config, updated)
        };
        self.emit_config_changed_contributors(previous_config.as_ref(), new_config.as_ref());

        Ok(updated)
    }

    pub(crate) async fn preview_settings(
        &self,
        updates: &SessionSettingsUpdate,
    ) -> ConstraintResult<ThreadConfigSnapshot> {
        let configuration = { self.state.lock().await.session_configuration.clone() };
        let mut projected = updates.clone();
        configuration
            .resolve_model_switch(&self.services.models_manager, &mut projected)
            .await?;
        configuration
            .apply_async(projected)
            .await
            .map(|configuration| configuration.thread_config_snapshot())
    }

    pub(crate) async fn get_config(&self) -> std::sync::Arc<Config> {
        let state = self.state.lock().await;
        state
            .session_configuration
            .original_config_do_not_use
            .clone()
    }

    /// Fresh project discovery follows accepted cwd, not the start snapshot.
    /// Keep the session layers and permission constraints for the caller's rebuild.
    pub(crate) async fn get_config_for_project_discovery(&self) -> std::sync::Arc<Config> {
        let state = self.state.lock().await;
        let configuration = &state.session_configuration;
        let mut config = configuration.original_config_do_not_use.as_ref().clone();
        config.cwd = configuration.cwd().clone();
        std::sync::Arc::new(config)
    }

    pub(crate) async fn thread_config_snapshot(&self) -> ThreadConfigSnapshot {
        let state = self.state.lock().await;
        state.session_configuration.thread_config_snapshot()
    }

    pub(crate) async fn user_instructions(&self) -> Option<codex_extension_api::UserInstructions> {
        self.services.agents_md_manager.user_instructions()
    }

    pub(crate) async fn refresh_runtime_config(&self, next_config: Config) {
        self.refresh_runtime_config_features(next_config, &[]).await;
    }

    pub(crate) async fn refresh_runtime_config_features(
        &self,
        next_config: Config,
        refreshed_features: &[Feature],
    ) {
        let _ = self
            .refresh_runtime_config_features_inner(&next_config, refreshed_features, RuntimeRefresh::UserLayer)
            .await;
    }

    pub(crate) async fn refresh_runtime_config_features_after_discovery_invalidation(
        &self,
        next_config: Config,
        refreshed_features: &[Feature],
    ) -> std::io::Result<()> {
        self.refresh_runtime_config_features_inner(&next_config, refreshed_features, RuntimeRefresh::RebuiltThread)
            .await
    }

    /// Only an admitted strict batch may change session authority. Prepare hooks
    /// without holding the queue lock; recheck request identity at publication.
    pub(super) async fn adopt_queued_mcp_config(&self) -> std::io::Result<bool> {
        let mut adopted = false;
        loop {
            let request = self.lock_pending_mcp_server_refresh_config().await.clone();
            let Some(request) = request else { return Ok(adopted) };
            let McpServerRefreshConfig::Reload { config, .. } = request.as_ref() else {
                return Ok(adopted);
            };
            self.refresh_runtime_config_features_inner(config, &[], RuntimeRefresh::Queued(&request))
                .await?;
            adopted = true;
        }
    }

    async fn refresh_runtime_config_features_inner(
        &self,
        next_config: &Config,
        refreshed_features: &[Feature],
        source: RuntimeRefresh<'_>,
    ) -> std::io::Result<()> {
        let refresh_started = std::time::Instant::now();
        // Serialize refreshes with environment/profile updates while preparing
        // the hooks that will be published with this configuration.
        let Ok(_refresh_guard) = self.configuration_update_lock.acquire().await else {
            unreachable!("configuration update semaphore is never closed");
        };
        if let RuntimeRefresh::Queued(request) = &source
            && !self.lock_pending_mcp_server_refresh_config().await.as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, request))
        {
            return Ok(());
        }
        let invalidate_discovery = matches!(source, RuntimeRefresh::UserLayer);
        let notify_config_contributors = !self.services.extensions.config_contributors().is_empty();
        let (config, mcp_changed) = {
            let previous = self.get_config().await;
            let mut config = previous.as_ref().clone();
            // The app server rebuilds from current managed policy and retained
            // session/lock layers. A plain local reload only supplies user layers.
            if invalidate_discovery {
                config.config_layer_stack = config.config_layer_stack
                    .with_user_layer_from(&next_config.config_layer_stack)
                    .into();
            } else {
                config.config_layer_stack = Arc::clone(&next_config.config_layer_stack);
                config.mcp_servers = next_config.mcp_servers.clone();
            }
            let before = previous.config_layer_stack.effective_config();
            let effective = config.config_layer_stack.effective_config();
            if invalidate_discovery && before.get("mcp_servers") != effective.get("mcp_servers") {
                let servers = effective.get("mcp_servers").cloned()
                    .map(toml::Value::try_into)
                    .transpose()
                    .map_err(std::io::Error::other)?
                    .unwrap_or_default();
                config.mcp_servers.set(servers).map_err(std::io::Error::other)?;
            }
            let old_policy = previous.config_layer_stack.requirements();
            let new_policy = config.config_layer_stack.requirements();
            let mcp_changed = previous.mcp_servers.get() != config.mcp_servers.get()
                || old_policy.mcp_servers != new_policy.mcp_servers
                || old_policy.plugins != new_policy.plugins
                || old_policy.marketplaces != new_policy.marketplaces
                || ["plugins", "marketplaces"].iter().any(|key| before.get(*key) != effective.get(*key));
            // Validate the effective section after retaining the thread's layers.
            // The resolver treats a malformed section like an absent one.
            if let Some(value) = effective.get("tool_suggest")
                && let Err(err) = value
                    .clone()
                    .try_into::<codex_config::types::ToolSuggestConfig>()
            {
                let message = format!("failed to parse tool_suggest while reloading layer: {err}");
                warn!(target: "codex_core::session", "{message}");
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, message));
            }
            for feature in refreshed_features {
                let enabled = next_config.features.enabled(*feature);
                if let Err(err) = config.features.set_enabled(*feature, enabled) {
                    tracing::warn!(target: "codex_core::session",
                        feature = feature.key(),
                        error = %err,
                        "failed to refresh runtime feature enablement"
                    );
                }
            }
            config.tool_suggest =
                resolve_tool_suggest_config_from_layer_stack(&config.config_layer_stack);
            (Arc::new(config), mcp_changed)
        };
        if invalidate_discovery {
            self.services.plugins_manager.clear_cache();
        }
        let environments = self.services.turn_environments.snapshot().await;
        let session_source = self.state.lock().await.session_configuration.session_source.clone();
        let hooks = match build_hooks_for_config(
            config.as_ref(),
            self.services.plugins_manager.as_ref(),
            environments.primary(),
            &session_source,
        )
        .await
        {
            Ok(hooks) => hooks,
            Err(err) => {
                // Runtime shutdown can cancel a queued blocking discovery job.
                // Keep the accepted config and hooks intact on any join failure.
                if err.is_cancelled() {
                    tracing::debug!(target: "codex_core::session", "hook discovery cancelled; retaining current runtime config");
                } else {
                    tracing::error!(target: "codex_core::session", "hook discovery failed; retaining current runtime config: {err}");
                }
                return Err(std::io::Error::other(format!(
                    "hook discovery worker failed: {err}"
                )));
            }
        };

        let (previous_config, new_config, hook_warnings) = {
            // Queue negotiation atomically with publication. A fresh request
            // identity keeps an older in-flight refresh from clearing it.
            let mut pending = self.lock_pending_mcp_server_refresh_config().await;
            if let RuntimeRefresh::Queued(request) = &source
                && !pending.as_ref().is_some_and(|current| Arc::ptr_eq(current, request))
            {
                return Ok(());
            }
            let mut state = self.state.lock().await;
            if mcp_changed || matches!(source, RuntimeRefresh::Queued(_))
                || (matches!(source, RuntimeRefresh::RebuiltThread)
                    && matches!(pending.as_deref(), Some(McpServerRefreshConfig::Reload { .. })))
            {
                let refresh_id = pending.as_ref().and_then(|request| request.refresh_id());
                *pending = Some(Arc::new(McpServerRefreshConfig::reproject(&config, refresh_id)));
            } else if state.session_configuration.original_config_do_not_use.features
                .enabled(Feature::AuthElicitation) != config.features.enabled(Feature::AuthElicitation)
            {
                *pending = Some(Arc::new(self.capability_refresh_config(pending.as_deref())));
            }
            let previous_config = notify_config_contributors
                .then(|| Self::build_effective_session_config(&state.session_configuration));
            // Cancellation during hook discovery leaves both accepted values intact.
            // Preserve ordinary session updates accepted while the build was pending.
            state.session_configuration.original_config_do_not_use = config;
            let runtime = self.services.latest_mcp_runtime();
            if invalidate_discovery {
                runtime.manager().invalidate_caches();
            }
            let previous_hooks = self.services.hooks.load();
            let hook_warnings = hooks
                .startup_warnings()
                .iter()
                .filter(|warning| !previous_hooks.startup_warnings().contains(warning))
                .cloned()
                .collect::<Vec<_>>();
            let hooks = hooks.with_run_history_from(&previous_hooks);
            let hooks = hooks.with_mcp_executor(Arc::new(
                crate::hook_mcp_executor::CoreHookMcpExecutor {
                    runtime: Arc::clone(&self.services.mcp_runtime),
                    thread_id: self.thread_id,
                },
            ));
            self.services.hooks.store(Arc::new(hooks));
            let new_config = notify_config_contributors
                .then(|| Self::build_effective_session_config(&state.session_configuration));
            (previous_config, new_config, hook_warnings)
        };
        self.emit_config_changed_contributors(previous_config.as_ref(), new_config.as_ref());
        // Recoverable discovery warnings do not reject a usable registry, but
        // newly rejected hook entries are both live feedback and rollout evidence.
        for message in hook_warnings {
            self.send_event_raw(Event {
                id: INITIAL_SUBMIT_ID.to_owned(),
                msg: EventMsg::Warning(WarningEvent { message }),
            })
            .await;
        }
        if plugin_refresh_trace_enabled() {
            tracing::info!(target: "codex_plugin_refresh", phase = "user_layer_published", thread_id = %self.thread_id, elapsed_us = refresh_started.elapsed().as_micros() as u64);
        }
        Ok(())
    }

    fn emit_config_changed_contributors(
        &self,
        previous_config: Option<&Config>,
        new_config: Option<&Config>,
    ) {
        let (Some(previous_config), Some(new_config)) = (previous_config, new_config) else {
            return;
        };
        if previous_config == new_config {
            return;
        }
        for contributor in self.services.extensions.config_contributors() {
            contributor.on_config_changed(
                &self.services.session_extension_data,
                &self.services.thread_extension_data,
                previous_config,
                new_config,
            );
        }
    }

    pub(crate) async fn reload_user_config_layer(&self) {
        // Refresh layer-backed runtime state for an existing session, including enabled plugin,
        // and hook state. Derived config fields such as feature gates and legacy notify
        // settings remain session-static.
        //
        // Prefer `refresh_runtime_config()` when the host can already provide a materialized
        // config snapshot. This file-based path exists for legacy local reload flows.
        let config_toml_paths = {
            let state = self.state.lock().await;
            let config = &state.session_configuration.original_config_do_not_use;
            let user_layers = config.config_layer_stack.get_user_layers(
                ConfigLayerStackOrdering::LowestPrecedenceFirst,
                /*include_disabled*/ true,
            );
            if user_layers.is_empty() {
                vec![
                    state
                        .session_configuration
                        .codex_home
                        .join(CONFIG_TOML_FILE),
                ]
            } else {
                user_layers
                    .into_iter()
                    .filter(|layer| !layer.is_disabled())
                    .filter_map(|layer| match &layer.name {
                        ConfigLayerSource::User { file, .. } => Some(file.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            }
        };

        let mut reloaded_user_configs = Vec::with_capacity(config_toml_paths.len());
        for config_toml_path in config_toml_paths {
            let user_config = match tokio::fs::read_to_string(&config_toml_path).await {
                Ok(contents) => match toml::from_str::<toml::Value>(&contents) {
                    Ok(config) => config,
                    Err(err) => {
                        warn!(target: "codex_core::session", "failed to parse user config while reloading layer: {err}");
                        return;
                    }
                },
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    toml::Value::Table(Default::default())
                }
                Err(err) => {
                    warn!(target: "codex_core::session", "failed to read user config while reloading layer: {err}");
                    return;
                }
            };
            reloaded_user_configs.push((config_toml_path, user_config));
        }

        let next_config = {
            let state = self.state.lock().await;
            let mut config = (*state.session_configuration.original_config_do_not_use).clone();
            for (config_toml_path, user_config) in reloaded_user_configs {
                config.config_layer_stack = config
                    .config_layer_stack
                    .with_user_config(&config_toml_path, user_config)
                    .into();
            }
            config
        };
        self.refresh_runtime_config(next_config).await;
    }
}

/// Builds the hook engine for one config snapshot, including any enabled plugin hooks.
pub(super) async fn build_hooks_for_config(
    config: &Config,
    plugins_manager: &PluginsManager,
    environment: Option<&TurnEnvironment>,
    session_source: &SessionSource,
) -> std::result::Result<Hooks, tokio::task::JoinError> {
    // Hooks can launch commands independently of the tool registry.
    if codex_sandboxing::retrieval_fixture().is_some() {
        return Ok(Hooks::new(HooksConfig::default()));
    }
    // Opaque command/MCP hooks cannot enforce a worker's source-write contract.
    // Apply at construction AND refresh, including unbound/CSV subagents.
    if matches!(session_source, SessionSource::SubAgent(_)) {
        tracing::debug!(target: "codex_core::session", "subagent hooks are root-owned; no opaque worker hooks admitted");
        return Ok(Hooks::new(HooksConfig::default()));
    }
    let pwsh_path = environment.map(|environment| environment.shell.shell_path.clone());
    let plugins_input = config.plugins_config_input();
    let plugin_outcome = plugins_manager.plugins_for_config(&plugins_input).await;
    let plugin_hook_sources = plugin_outcome.effective_plugin_hook_sources();
    let plugin_hook_load_warnings = plugin_outcome.effective_plugin_hook_warnings();
    let hooks_config = HooksConfig {
        bypass_hook_trust: config.bypass_hook_trust,
        config_layer_stack: Some(config.config_layer_stack.as_ref().clone()),
        plugin_hook_sources,
        plugin_hook_load_warnings,
        pwsh_path,
    };
    let access = plugins_manager.workspace_access();
    tokio::task::spawn_blocking(move || {
        Hooks::new(hooks_config).with_workspace_access(access).with_host_managed_output()
    }).await
}
