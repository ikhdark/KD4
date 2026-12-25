use super::*;
use crate::mcp::McpRuntimeProjection;
use codex_exec_server::ResolvedSelectedCapabilityRoot;
use codex_mcp::McpStartupOrigin;
use codex_protocol::approvals::ElicitationReplyFailure;
use crate::state::MCP_PROJECTION_GATE_OPEN;

mod elicitation;

struct McpStartupCancellationGuard {
    token: CancellationToken,
    published: bool,
}

impl McpStartupCancellationGuard {
    fn new() -> Self {
        Self {
            token: CancellationToken::new(),
            published: false,
        }
    }

    fn token(&self) -> CancellationToken {
        self.token.clone()
    }

    fn mark_published(&mut self) {
        self.published = true;
    }
}

impl Drop for McpStartupCancellationGuard {
    fn drop(&mut self) {
        if !self.published {
            self.token.cancel();
        }
    }
}

pub(crate) struct McpServerElicitationOutcome {
    pub(crate) response: Option<ElicitationResponse>,
    pub(crate) failure: Option<ElicitationReplyFailure>,
    pub(crate) sent: bool,
}

/// Only the immutable request authority consumed by MCP projection/startup.
/// Ordinary turns borrow it; out-of-band calls need no synthetic TurnContext.
struct McpRequestBinding<'a> {
    config: &'a Config,
    originator: &'a str,
    sub_id: &'a str,
    approval_policy: &'a codex_config::Constrained<AskForApproval>,
    permission_profile: &'a codex_protocol::models::PermissionProfile,
}

impl<'a> McpRequestBinding<'a> {
    fn from_turn(turn: &'a TurnContext) -> Self {
        Self {
            config: &turn.config,
            originator: &turn.originator,
            sub_id: &turn.sub_id,
            approval_policy: &turn.approval_policy,
            permission_profile: &turn.permission_profile,
        }
    }
}

impl Session {
    pub(crate) async fn lock_pending_mcp_server_refresh_config(
        &self,
    ) -> tokio::sync::MutexGuard<'_, Option<Arc<McpServerRefreshConfig>>> {
        self.pending_mcp_server_refresh_config.lock().await
    }

    pub(crate) async fn runtime_mcp_config(&self, config: &Config) -> McpConfig {
        let originator = self.originator().await;
        let environments = self.services.turn_environments.snapshot().await;
        let selected_capability_roots = self.resolve_selected_capability_roots_for_step(&environments);
        self.services
            .mcp_manager
            .runtime_config_for_bound_step(
                config,
                &self.services.mcp_thread_init,
                &self.services.thread_extension_data,
                &originator,
                &selected_capability_roots,
            )
            .await
            .config
    }

    pub(crate) async fn mcp_runtime_for_step(
        self: &Arc<Self>,
        turn_context: &TurnContext,
        environments: &TurnEnvironmentSnapshot,
        selected_capability_roots: &[ResolvedSelectedCapabilityRoot],
    ) -> codex_protocol::error::Result<Arc<McpRuntimeSnapshot>> {
        self.mcp_runtime_for_binding(
            &McpRequestBinding::from_turn(turn_context),
            environments,
            selected_capability_roots,
        )
        .await
    }

    pub(crate) async fn capture_current_mcp_runtime(
        self: &Arc<Self>,
    ) -> codex_protocol::error::Result<Arc<McpRuntimeSnapshot>> {
        let environments = self.services.turn_environments.snapshot().await;
        let current = self.services.latest_mcp_runtime();
        let context = self.local_mcp_context(&environments, current.runtime_context());
        if self.workspace_admits_runtime(&current).await && current.runtime_context().selected_scope_matches(&context) {
            return Ok(current);
        }
        let roots = self.resolve_selected_capability_roots_for_step(&environments);
        let configuration = self.state.lock().await.session_configuration.clone();
        let cwd = environments
            .cwd()
            .cloned()
            .unwrap_or_else(|| configuration.cwd().clone());
        let mut config = Self::build_per_turn_config(&configuration, cwd);
        // Contributors receive the effective Config and thread ModelInfo. Keep
        // those inputs exact without refreshing instructions or plan state
        // or spawning Git enrichment.
        let model = self.services.models_manager.get_model_info(
            configuration.model.as_str(),
            &config.to_models_manager_config(),
            config.http_client_factory(),
        ).await?;
        self.services.thread_extension_data.insert(model.clone());
        let tier = get_service_tier(
            config.service_tier.clone(), config.features.enabled(Feature::FastMode), &model,
        );
        if config.service_tier != tier {
            Arc::make_mut(&mut config).service_tier = tier;
        }
        let permission_profile = configuration.permission_profile();
        let sub_id = self.next_internal_sub_id();
        let binding = McpRequestBinding {
            config: &config,
            originator: &configuration.originator,
            sub_id: &sub_id,
            approval_policy: &configuration.approval_policy,
            permission_profile: &permission_profile,
        };
        self.mcp_runtime_for_binding(&binding, &environments, &roots).await
    }

    fn local_mcp_context(
        &self,
        environments: &TurnEnvironmentSnapshot,
        previous: &McpRuntimeContext,
    ) -> McpRuntimeContext {
        let cwd = environments
            .cwd()
            .map(codex_utils_absolute_path::AbsolutePathBuf::to_path_buf)
            .unwrap_or_else(|| previous.local_fallback_cwd());
        McpRuntimeContext::new(self.services.turn_environments.environment_manager(), cwd)
            .with_deferred_optional_stdio_startup(previous.defers_optional_stdio_startup())
    }

    async fn workspace_admits_runtime(&self, runtime: &McpRuntimeSnapshot) -> bool {
        !runtime.plugins_available() || self.services.plugins_manager.workspace_plugins_enabled().await
    }

    async fn mcp_runtime_for_binding(
        self: &Arc<Self>,
        binding: &McpRequestBinding<'_>,
        environments: &TurnEnvironmentSnapshot,
        selected_capability_roots: &[ResolvedSelectedCapabilityRoot],
    ) -> codex_protocol::error::Result<Arc<McpRuntimeSnapshot>> {
        let initial = self.services.latest_mcp_runtime();
        let local_context = self.local_mcp_context(environments, initial.runtime_context());
        loop {
            let expected_runtime = self.services.latest_mcp_runtime();
            let scope_matches = |runtime: &McpRuntimeSnapshot| {
                runtime
                    .config()
                    .mcp_server_catalog
                    .enabled_configs()
                    .all(|server| {
                        runtime
                            .runtime_context()
                            .server_scope_matches(&local_context, server)
                    })
            };
            if expected_runtime
                .runtime_context()
                .selected_scope_matches(&local_context)
                && self.workspace_admits_runtime(&expected_runtime).await
            {
                return Ok(expected_runtime);
            }
            // A rebind may be using a turn snapshot taken before a completed
            // reload. Retain its cwd/model, but never revive retired MCP inputs.
            let accepted = self.get_config().await;
            let mut refreshed;
            let config = if Arc::ptr_eq(&accepted.config_layer_stack, &binding.config.config_layer_stack) {
                binding.config
            } else {
                refreshed = binding.config.clone();
                refreshed.config_layer_stack = Arc::clone(&accepted.config_layer_stack);
                refreshed.mcp_servers = accepted.mcp_servers.clone();
                &refreshed
            };
            let mcp_projection = self
                .services
                .mcp_manager
                .runtime_config_for_bound_step(
                    config,
                    &self.services.mcp_thread_init,
                    &self.services.thread_extension_data,
                    binding.originator,
                    selected_capability_roots,
                )
                .await;
            let expected_runtime = {
                let Ok(_guard) = self.services.mcp_projection_lock.acquire().await else {
                    unreachable!("{MCP_PROJECTION_GATE_OPEN}");
                };
                let current = self.services.latest_mcp_runtime();
                if !Arc::ptr_eq(&current, &expected_runtime) {
                    continue;
                }
                let mcp_config = &mcp_projection.config;
                if scope_matches(&current)
                    && current.config().client_elicitation_capability == mcp_config.client_elicitation_capability
                    && current
                        .config()
                        .mcp_server_catalog
                        .has_same_servers(&mcp_config.mcp_server_catalog)
                {
                    // The local fallback cwd changed, but the active servers and their cwd
                    // did not. Publish the new context without replacing their live connections.
                    let mut state_owner = self.state.lock().await;
                    return Ok(self.services.publish_mcp_runtime_reusing_manager(
                        &mut state_owner,
                        Arc::new(current.config().clone()),
                        mcp_projection.plugins_available,
                        local_context.clone(),
                        current.as_ref(),
                    ));
                }
                current
            };
            // Cancellation only blocks a refresh that must start a new manager.
            // A local cwd change that leaves server scopes unchanged can reuse the manager.
            if self
                .services
                .mcp_startup_cancellation_token
                .lock()
                .await
                .is_cancelled()
            {
                return Err(codex_protocol::error::CodexErr::TurnAborted);
            }
            self.services.auth_manager.check_auth_load()?;
            let runtime = self
                .refresh_mcp_servers_inner(
                    binding,
                    mcp_projection,
                    expected_runtime,
                    local_context.clone(),
                    /*request*/ None,
                )
                .await;
            if runtime.runtime_context().selected_scope_matches(&local_context) {
                return Ok(runtime);
            }
            // A concurrent refresh published a different local cwd. Retry against that
            // publication rather than returning an MCP runtime for the wrong workspace.
            tokio::task::yield_now().await;
        }
    }

    pub(crate) fn resolve_selected_capability_roots_for_step(
        &self,
        environments: &TurnEnvironmentSnapshot,
    ) -> Vec<ResolvedSelectedCapabilityRoot> {
        if environments.primary().is_none() {
            return Vec::new();
        }
        self.services
            .turn_environments
            .environment_manager()
            .resolve_selected_capability_roots(&self.services.selected_capability_roots)
    }

    /// Every connection manager of this session is built here, so none can lack
    /// the session's diagnostics, elicitation or workspace access. Publishing it
    /// and replacing the session's cancellation token stay with the caller.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::session) async fn connect_mcp_servers(
        &self,
        mcp_servers: &HashMap<String, codex_config::McpServerConfig>,
        mcp_config: &McpConfig,
        approval_policy: &codex_config::Constrained<AskForApproval>,
        permission_profile: codex_protocol::models::PermissionProfile,
        origin: McpStartupOrigin,
        startup_cancellation: CancellationToken,
        runtime_context: McpRuntimeContext,
        elicitation_router: codex_mcp::ElicitationRequestRouter,
        previous_manager: Option<&McpConnectionManager>,
    ) -> McpConnectionManager {
        McpConnectionManager::new(
            mcp_servers,
            approval_policy,
            origin.with_diagnostics(self.mcp_diagnostics()),
            self.get_tx_event(),
            startup_cancellation,
            permission_profile,
            runtime_context,
            mcp_config.prefix_mcp_tool_names,
            mcp_config.client_elicitation_capability.clone(),
            self.services
                .supports_openai_form_elicitation
                .load(std::sync::atomic::Ordering::Relaxed),
            codex_mcp::tool_plugin_provenance(mcp_config)
                .with_workspace_access(self.services.plugins_manager.workspace_access()),
            Some(self.mcp_elicitation_lifecycle()),
            elicitation_router,
            previous_manager,
        )
        .await
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "the projection lock must serialize the final compare-and-publish state transition"
    )]
    #[allow(clippy::too_many_arguments)]
    async fn refresh_mcp_servers_inner(
        &self,
        binding: &McpRequestBinding<'_>,
        mcp_projection: McpRuntimeProjection,
        expected_runtime: Arc<McpRuntimeSnapshot>,
        mcp_runtime_context: McpRuntimeContext,
        request: Option<(&Arc<McpServerRefreshConfig>, std::time::Instant)>,
    ) -> Arc<McpRuntimeSnapshot> {
        let published_startup_token = self
            .services
            .mcp_startup_cancellation_token
            .lock()
            .await
            .clone();
        if self.startup_cancellation.is_cancelled() || published_startup_token.is_cancelled() {
            return expected_runtime;
        }
        let McpRuntimeProjection {
            config: mcp_config,
            plugins_available,
        } = mcp_projection;
        let mcp_config = Arc::new(mcp_config);
        let mcp_servers = codex_mcp::configured_mcp_servers(&mcp_config);
        let current_runtime = self.services.latest_mcp_runtime();
        if !Arc::ptr_eq(&current_runtime, &expected_runtime) {
            return current_runtime;
        }
        let mut startup_cancellation = McpStartupCancellationGuard::new();
        let mcp_startup_cancellation_token = startup_cancellation.token();

        let cancellation_forwarding_stop = CancellationToken::new();
        let _cancellation_forwarder = tokio::spawn({
            let candidate_token = mcp_startup_cancellation_token.clone();
            let forwarding_stop = cancellation_forwarding_stop.clone();
            let published_startup_token = published_startup_token.clone();
            let shutdown = self.startup_cancellation.clone();
            async move {
                tokio::select! {
                    biased;
                    _ = forwarding_stop.cancelled() => {}
                    _ = candidate_token.cancelled() => {}
                    _ = published_startup_token.cancelled() => candidate_token.cancel(),
                    _ = shutdown.cancelled() => candidate_token.cancel(),
                }
            }
        });
        let refreshed_manager = self.connect_mcp_servers(
            &mcp_servers,
            &mcp_config,
            binding.approval_policy,
            (*binding.permission_profile).clone(),
            McpStartupOrigin::new(binding.sub_id.to_string(), request.and_then(|(item, _)| item.refresh_id())),
            mcp_startup_cancellation_token.clone(),
            mcp_runtime_context.clone(),
            expected_runtime.manager().elicitation_router(),
            Some(expected_runtime.manager()),
        )
        .await;
        refreshed_manager
            .set_elicitations_auto_deny(expected_runtime.manager().elicitations_auto_deny());

        let Ok(projection_guard) = self.services.mcp_projection_lock.acquire().await else {
            unreachable!("{MCP_PROJECTION_GATE_OPEN}");
        };
        let mut pending = if request.is_some() {
            Some(self.lock_pending_mcp_server_refresh_config().await)
        } else {
            None
        };
        let current_runtime = self.services.latest_mcp_runtime();
        if !Arc::ptr_eq(&current_runtime, &expected_runtime)
            || request.is_some_and(|(requested, _)| {
                !pending.as_deref().and_then(Option::as_ref)
                    .is_some_and(|current| Arc::ptr_eq(current, requested))
            })
        {
            drop(pending);
            drop(projection_guard);
            cancellation_forwarding_stop.cancel();
            refreshed_manager.shutdown().await;
            return current_runtime;
        }
        // Take the publication guards before replacing the token. Cancelling
        // a refresh while it waits for state must leave the old runtime's token intact.
        let mut state_owner = self.state.lock().await;
        let mut published_token = self.services.mcp_startup_cancellation_token.lock().await;
        if self.startup_cancellation.is_cancelled()
            || published_startup_token.is_cancelled()
            || published_token.is_cancelled()
            || mcp_startup_cancellation_token.is_cancelled()
        {
            drop(published_token);
            drop(state_owner);
            drop(pending);
            drop(projection_guard);
            cancellation_forwarding_stop.cancel();
            refreshed_manager.shutdown().await;
            return current_runtime;
        }
        *published_token = mcp_startup_cancellation_token;
        cancellation_forwarding_stop.cancel();
        // The previous runtime may still be serving an in-flight step. Connections adopted by
        // this runtime remain live until the final manager lease is released.
        let runtime = self.services.publish_mcp_runtime(
            &mut state_owner,
            mcp_config,
            plugins_available,
            mcp_runtime_context,
            refreshed_manager,
        );
        startup_cancellation.mark_published();
        // No await between publication and acknowledgement. A canceled or
        // superseded candidate must leave the latest request queued.
        if let Some(pending) = pending.as_deref_mut() {
            *pending = None;
        }
        if let Some((requested, refresh_started)) = request
            && plugin_refresh_trace_enabled()
        {
            tracing::info!(target: "codex_plugin_refresh", phase = "applied", thread_id = %self.thread_id, pending_id = Arc::as_ptr(requested) as usize as u64, runtime_generation = runtime.generation(), server_count = mcp_servers.len(), elapsed_us = refresh_started.elapsed().as_micros() as u64);
        }
        runtime
    }

    // Both refresh paths must retry a projection if a different runtime wins
    // while contributors are loading. Never hold the lock across their awaits.
    async fn prepare_mcp_refresh(
        &self,
        turn_context: &TurnContext,
        refresh_config: &Config,
        capability_only: bool,
    ) -> (McpRuntimeProjection, Arc<McpRuntimeSnapshot>) {
        let roots = self.resolve_selected_capability_roots_for_step(&turn_context.environments);
        loop {
            let expected_runtime = self.services.latest_mcp_runtime();
            let mut mcp_projection = self
                .services
                .mcp_manager
                .runtime_config_for_bound_step(
                    refresh_config,
                    &self.services.mcp_thread_init,
                    &self.services.thread_extension_data,
                    &turn_context.originator,
                    &roots,
                )
                .await;
            // A negotiation-only change can retain the selected catalog, but
            // must not restore a plugin removed by a newer authority decision.
            if capability_only
                && expected_runtime.plugins_available() == mcp_projection.plugins_available
                && expected_runtime.config().mcp_server_catalog.plugin_attributions_by_server_name().is_empty()
                && mcp_projection.config.mcp_server_catalog.plugin_attributions_by_server_name().is_empty()
                && expected_runtime.runtime_context().selected_scope_matches(
                    &self.local_mcp_context(&turn_context.environments, expected_runtime.runtime_context()),
                )
            {
                mcp_projection.config.mcp_server_catalog = expected_runtime.config().mcp_server_catalog.clone();
                mcp_projection.plugins_available = expected_runtime.plugins_available();
            }
            let Ok(_guard) = self.services.mcp_projection_lock.acquire().await else {
                unreachable!("{MCP_PROJECTION_GATE_OPEN}");
            };
            if Arc::ptr_eq(&self.services.latest_mcp_runtime(), &expected_runtime) {
                return (mcp_projection, expected_runtime);
            }
        }
    }

    pub(crate) async fn refresh_mcp_servers_if_requested(&self, turn_context: &TurnContext) {
        // Preparation is cancellable by the submission dispatcher. Keep the request
        // queued until its configuration is actually published, without holding the
        // pending-config lock across startup or adding a background retry owner.
        let requested = { self.pending_mcp_server_refresh_config.lock().await.clone() };
        let Some(requested) = requested else {
            return;
        };

        let refresh_started = std::time::Instant::now();
        if plugin_refresh_trace_enabled() {
            tracing::info!(target: "codex_plugin_refresh", phase = "apply_started", thread_id = %self.thread_id, pending_id = Arc::as_ptr(&requested) as usize as u64, runtime_generation = self.services.latest_mcp_runtime().generation());
        }

        let capability_only = match requested.as_ref() {
            // Arrived after this turn captured the admitted configuration.
            McpServerRefreshConfig::Reload { .. } => return,
            McpServerRefreshConfig::Reproject { .. } => false,
            McpServerRefreshConfig::Capability => true,
        };
        self.services
            .latest_mcp_runtime()
            .manager()
            .invalidate_caches();
        let refresh_config = self.get_config().await;

        loop {
            let (mcp_projection, expected_runtime) = self
                .prepare_mcp_refresh(turn_context, &refresh_config, capability_only)
                .await;
            let local_context =
                self.local_mcp_context(&turn_context.environments, expected_runtime.runtime_context());
            let runtime = self.refresh_mcp_servers_inner(
                &McpRequestBinding::from_turn(turn_context),
                mcp_projection,
                Arc::clone(&expected_runtime),
                local_context,
                Some((&requested, refresh_started)),
            ).await;
            if Arc::ptr_eq(&runtime, &expected_runtime)
                || !self.lock_pending_mcp_server_refresh_config().await.as_ref()
                    .is_some_and(|pending| Arc::ptr_eq(pending, &requested))
            {
                return;
            }
            // A concurrent cwd rebind won publication, not the queued request.
            tokio::task::yield_now().await;
        }
    }

    pub(super) fn capability_refresh_config(
        &self,
        pending: Option<&McpServerRefreshConfig>,
    ) -> McpServerRefreshConfig {
        pending.cloned().unwrap_or(McpServerRefreshConfig::Capability)
    }

    pub(crate) async fn set_openai_form_elicitation_support(
        &self,
        supported: bool,
    ) -> anyhow::Result<()> {
        let _projection = self.services.mcp_projection_lock.acquire().await?;
        let mut pending = self.pending_mcp_server_refresh_config.lock().await;
        if self.services.supports_openai_form_elicitation.load(std::sync::atomic::Ordering::Relaxed)
            == supported
        {
            return Ok(());
        }
        let refresh_config = self.capability_refresh_config(pending.as_deref());
        self.services.supports_openai_form_elicitation.store(
            supported, std::sync::atomic::Ordering::Relaxed,
        );
        // A fresh identity prevents an in-flight refresh from acknowledging
        // the capability change it did not own.
        *pending = Some(Arc::new(refresh_config));
        Ok(())
    }

    pub(crate) async fn refresh_mcp_servers_now(
        &self,
        turn_context: &TurnContext,
        refresh_config: &Config,
    ) {
        self.services
            .latest_mcp_runtime()
            .manager()
            .invalidate_caches();
        let (mcp_projection, expected_runtime) = self
            .prepare_mcp_refresh(turn_context, refresh_config, /*capability_only*/ false)
            .await;
        let local_context =
            self.local_mcp_context(&turn_context.environments, expected_runtime.runtime_context());
        self.refresh_mcp_servers_inner(
            &McpRequestBinding::from_turn(turn_context),
            mcp_projection,
            expected_runtime,
            local_context,
            /*request*/ None,
        )
        .await;
    }

    pub(crate) async fn cancel_mcp_startup(&self) {
        let mut token = self.services.mcp_startup_cancellation_token.lock().await;
        // In-flight candidates retain the canceled generation. The next
        // authorized rebuild belongs to a new generation, unless shutting down.
        token.cancel();
        if !self.startup_cancellation.is_cancelled() {
            *token = CancellationToken::new();
        }
    }
}
