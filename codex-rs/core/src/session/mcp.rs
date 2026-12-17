use super::*;
use crate::mcp::McpRuntimeProjection;
use crate::state::ElicitationReply;
use crate::turn_timing::InteractiveWaitKind;
use codex_exec_server::ResolvedSelectedCapabilityRoot;
use codex_mcp::McpStartupOrigin;
use codex_protocol::approvals::ElicitationReplyFailure;
use codex_protocol::mcp_approval_meta::APPROVAL_KIND_KEY as MCP_ELICITATION_APPROVAL_KIND_KEY;
use codex_protocol::mcp_approval_meta::APPROVAL_KIND_TOOL_SUGGESTION as MCP_ELICITATION_APPROVAL_KIND_TOOL_SUGGESTION;
use codex_protocol::mcp_approval_meta::TOOL_NAME_KEY as MCP_ELICITATION_TOOL_NAME_KEY;
use serde_json::Map;

const TOOL_SUGGESTION_ACTION_INSTALL: &str = "install";
const TOOL_SUGGESTION_ACTION_KEY: &str = "suggest_type";
const TOOL_SUGGESTION_TOOL_ID_KEY: &str = "tool_id";
const TOOL_SUGGESTION_TOOL_TYPE_KEY: &str = "tool_type";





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

#[derive(Debug, PartialEq, Eq)]
struct PluginInstallElicitationTelemetryMetadata {
    tool_type: String,
    tool_id: String,
    tool_name: String,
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
        if current.runtime_context().selected_scope_matches(&context) {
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
        // those inputs exact on a rebuild, without discovering skills,
        // refreshing instructions/plan state, or spawning Git enrichment.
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
                    .configured_servers()
                    .values()
                    .filter(|server| server.enabled)
                    .all(|server| {
                        runtime
                            .runtime_context()
                            .server_scope_matches(&local_context, server)
                    })
            };
            if expected_runtime
                .runtime_context()
                .selected_scope_matches(&local_context)
            {
                return Ok(expected_runtime);
            }
            let mcp_projection = self
                .services
                .mcp_manager
                .runtime_config_for_bound_step(
                    binding.config,
                    &self.services.mcp_thread_init,
                    &self.services.thread_extension_data,
                    binding.originator,
                    selected_capability_roots,
                )
                .await;
            let expected_runtime = {
                let Ok(_guard) = self.services.mcp_projection_lock.acquire().await else {
                    unreachable!("MCP projection semaphore is never closed");
                };
                let current = self.services.latest_mcp_runtime();
                if current.runtime_context().selected_scope_matches(&local_context) {
                    return Ok(current);
                }
                if !Arc::ptr_eq(&current, &expected_runtime) {
                    continue;
                }
                let mcp_config = &mcp_projection.config;
                if scope_matches(&current)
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
                    /*refresh_id*/ None,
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

    pub(crate) fn mcp_elicitation_lifecycle(&self) -> codex_mcp::ElicitationLifecycle {
        let elicitations = self.services.elicitations.clone();
        codex_mcp::ElicitationLifecycle::new(move || elicitations.register())
    }

    pub(crate) fn turn_mcp_elicitation_lifetime(
        &self,
        request_id: &codex_protocol::mcp::RequestId,
    ) -> Option<tokio_util::sync::CancellationToken> {
        let codex_protocol::mcp::RequestId::String(token) = request_id else {
            return None;
        };
        if !token.starts_with("codex-turn-elicitation-") {
            return None;
        }
        let lifetimes = self.turn_mcp_elicitation_lifetimes.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Some(lifetimes.get(token).cloned().unwrap_or_else(|| {
            // A retired turn-owned event may still be in the delivery queue.
            let retired = tokio_util::sync::CancellationToken::new();
            retired.cancel();
            retired
        }))
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn checks and turn state updates must remain atomic"
    )]
    pub async fn request_mcp_server_elicitation(
        &self,
        turn_context: &TurnContext,
        server_name: String,
        _provider_request_id: RequestId,
        request: ElicitationRequest,
    ) -> McpServerElicitationOutcome {
        if self
            .services
            .latest_mcp_runtime()
            .manager()
            .elicitations_auto_deny()
        {
            return McpServerElicitationOutcome {
                response: Some(ElicitationResponse {
                    action: codex_rmcp_client::ElicitationAction::Decline,
                    content: None,
                    meta: None,
                }),
                failure: None,
                sent: false,
            };
        }

        // Provider and delegated request IDs can be reused in later turns.
        // The response route names this exact registration instead.
        let token = format!("codex-turn-elicitation-{}", uuid::Uuid::new_v4());
        let request_id = RequestId::String(token.clone().into());
        let (tx_response, rx_response) = oneshot::channel();
        let (owner, cleanup, originating_turn_state, prev_entry, _elicitation) = {
            let mut active = self.active_turn.lock().await;
            match active.as_mut().filter(|at| {
                // Terminal claim removes the task under this same lock. A
                // taskless startup reservation cannot own an interaction.
                at.task.as_ref().is_some_and(|task| {
                    task.turn_context.sub_id == turn_context.sub_id
                        && !task.cancellation_token.is_cancelled()
                }) && at
                    .terminal
                    .as_ref()
                    .is_some_and(|terminal| terminal.turn_id() == turn_context.sub_id)
            }) {
                Some(at) => {
                    let Some(task) = at.task.as_ref() else {
                        unreachable!("matched task");
                    };
                    let owner = task.cancellation_token.clone();
                    let mut ts = at.turn_state.lock().await;
                    let cleanup = owner.child_token();
                    self.turn_mcp_elicitation_lifetimes.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(token.clone(), cleanup.clone());
                    let previous = ts.insert_pending_elicitation(
                        server_name.clone(),
                        request_id.clone(),
                        tx_response,
                    );
                    (
                        owner,
                        cleanup,
                        Arc::clone(&at.turn_state),
                        previous,
                        self.services.elicitations.register(),
                    )
                }
                None => {
                    return McpServerElicitationOutcome {
                        response: None,
                        failure: None,
                        sent: false,
                    };
                }
            }
        };
        let _cleanup_on_drop = cleanup.clone().drop_guard();
        {
            let turn_state = originating_turn_state;
            let server_name = server_name.clone();
            let request_id = request_id.clone();
            let token = token.clone();
            let session = self.self_weak.clone();
            self.terminal_tasks.spawn(async move {
                cleanup.cancelled().await;
                if let Some(session) = session.upgrade() {
                    session.turn_mcp_elicitation_lifetimes.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&token);
                }
                let sender = turn_state.lock().await.remove_pending_elicitation(&server_name, &request_id);
                drop(sender);
            });
        }
        if prev_entry.is_some() {
            warn!(
                "Overwriting existing pending elicitation for server_name: {server_name}, request_id: {request_id}"
            );
        }
        drop(prev_entry);
        let id = codex_protocol::mcp::RequestId::String(token);
        let event = EventMsg::ElicitationRequest(ElicitationRequestEvent {
            turn_id: Some(turn_context.sub_id.clone()),
            server_name,
            id,
            request,
        });
        let plugin_install_telemetry = plugin_install_elicitation_telemetry_metadata(&event);
        turn_context
            .turn_metadata_state
            .mark_user_input_requested_during_turn();
        tokio::select! {
            biased;
            () = owner.cancelled() => {
                return McpServerElicitationOutcome { response: None, failure: None, sent: false };
            }
            () = self.send_event(turn_context, event) => {}
        }
        if let Some(plugin_install_telemetry) = plugin_install_telemetry {
            turn_context
                .session_telemetry
                .record_plugin_install_elicitation_sent(
                    plugin_install_telemetry.tool_type.as_str(),
                    plugin_install_telemetry.tool_id.as_str(),
                    plugin_install_telemetry.tool_name.as_str(),
                );
        }
        let _interactive_wait_guard = turn_context
            .turn_timing_state
            .begin_interactive_wait(InteractiveWaitKind::McpElicitation);
        let (response, failure) = tokio::select! {
            biased;
            () = owner.cancelled() => (None, None),
            reply = rx_response => match reply {
                Ok(Ok(response)) => (Some(response), None),
                Ok(Err(failure)) => (None, Some(failure)),
                Err(_) => (None, Some(ElicitationReplyFailure::MissingResponse)),
            },
        };
        McpServerElicitationOutcome {
            response,
            failure,
            sent: true,
        }
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn checks and manager fallback must stay serialized"
    )]
    pub async fn resolve_elicitation(
        &self,
        server_name: String,
        id: RequestId,
        reply: ElicitationReply,
    ) -> anyhow::Result<()> {
        let turn_owned = matches!(&id,
            rmcp::model::NumberOrString::String(value)
                if value.starts_with("codex-turn-elicitation-"));
        let entry = {
            let mut active = self.active_turn.lock().await;
            match active.as_mut() {
                Some(at) if turn_owned && at.task.as_ref()
                    .is_some_and(|task| !task.cancellation_token.is_cancelled()) =>
                {
                    let mut ts = at.turn_state.lock().await;
                    ts.remove_pending_elicitation(&server_name, &id)
                }
                _ => None,
            }
        };
        if let Some(tx_response) = entry {
            tx_response
                .send(reply)
                .map_err(|e| anyhow::anyhow!("failed to send elicitation response: {e:?}"))?;
            return Ok(());
        }

        if turn_owned {
            anyhow::bail!("elicitation request is no longer active");
        }
        self.services
            .latest_mcp_runtime()
            .manager_arc()
            .resolve_elicitation(
                server_name,
                id,
                reply.unwrap_or_else(|_| ElicitationResponse {
                    action: codex_rmcp_client::ElicitationAction::Decline,
                    content: None,
                    meta: None,
                }),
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
        refresh_id: Option<String>,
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
        let tool_plugin_provenance = codex_mcp::tool_plugin_provenance(&mcp_config);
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
        let refreshed_manager = McpConnectionManager::new(
            &mcp_servers,
            binding.approval_policy,
            McpStartupOrigin::new(binding.sub_id.to_string(), refresh_id)
                .with_diagnostics(self.mcp_diagnostics()),
            self.get_tx_event(),
            mcp_startup_cancellation_token.clone(),
            (*binding.permission_profile).clone(),
            mcp_runtime_context.clone(),
            mcp_config.prefix_mcp_tool_names,
            mcp_config.client_elicitation_capability.clone(),
            self.services
                .supports_openai_form_elicitation
                .load(std::sync::atomic::Ordering::Relaxed),
            tool_plugin_provenance,
            Some(self.mcp_elicitation_lifecycle()),
            expected_runtime.manager().elicitation_router(),
            Some(expected_runtime.manager()),
        )
        .await;
        refreshed_manager
            .set_elicitations_auto_deny(expected_runtime.manager().elicitations_auto_deny());

        let Ok(projection_guard) = self.services.mcp_projection_lock.acquire().await else {
            unreachable!("MCP projection semaphore is never closed");
        };
        let current_runtime = self.services.latest_mcp_runtime();
        if !Arc::ptr_eq(&current_runtime, &expected_runtime) {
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
        runtime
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

        let McpServerRefreshConfig {
            refresh_id,
            mcp_servers,
        } = requested.as_ref().clone();

        let mcp_servers =
            match serde_json::from_value::<HashMap<String, McpServerConfig>>(mcp_servers) {
                Ok(servers) => servers,
                Err(err) => {
                    warn!("failed to parse MCP server refresh config: {err}");
                    self.acknowledge_mcp_server_refresh(&requested).await;
                    return;
                }
            };
        self.services
            .latest_mcp_runtime()
            .manager()
            .invalidate_caches();
        let refresh_config = self.get_config().await;

        let (mcp_projection, expected_runtime) = loop {
            let expected_runtime = self.services.latest_mcp_runtime();
            let mut mcp_projection = self
                .services
                .mcp_manager
                .runtime_config_for_step(
                    &refresh_config,
                    &self.services.mcp_thread_init,
                    &self.services.thread_extension_data,
                    &turn_context.originator,
                )
                .await;
            mcp_projection.config.mcp_server_catalog = mcp_projection
                .config
                .mcp_server_catalog
                .with_materialized_servers(mcp_servers.clone());
            let expected_runtime = {
                let Ok(_guard) = self.services.mcp_projection_lock.acquire().await else {
                    unreachable!("MCP projection semaphore is never closed");
                };
                let current = self.services.latest_mcp_runtime();
                if !Arc::ptr_eq(&current, &expected_runtime) {
                    continue;
                }
                current
            };
            break (mcp_projection, expected_runtime);
        };
        let local_context =
            self.local_mcp_context(&turn_context.environments, expected_runtime.runtime_context());
        let runtime = self
            .refresh_mcp_servers_inner(
                &McpRequestBinding::from_turn(turn_context),
                mcp_projection,
                expected_runtime,
                local_context,
                refresh_id,
            )
            .await;
        // A lost compare-and-publish race returns the winning runtime. Only
        // acknowledge if that authoritative runtime satisfies this request.
        if codex_mcp::configured_mcp_servers(runtime.config()) == mcp_servers {
            if plugin_refresh_trace_enabled() {
                tracing::info!(target: "codex_plugin_refresh", phase = "applied", thread_id = %self.thread_id, pending_id = Arc::as_ptr(&requested) as usize as u64, runtime_generation = runtime.generation(), server_count = mcp_servers.len(), elapsed_us = refresh_started.elapsed().as_micros() as u64);
            }
            self.acknowledge_mcp_server_refresh(&requested).await;
        }
    }

    async fn acknowledge_mcp_server_refresh(&self, applied: &Arc<McpServerRefreshConfig>) {
        let mut pending = self.pending_mcp_server_refresh_config.lock().await;
        // Value equality cannot distinguish a later identical refresh (for
        // example, a changed elicitation capability using the same server map).
        if pending
            .as_ref()
            .is_some_and(|pending| Arc::ptr_eq(pending, applied))
        {
            *pending = None;
        }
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
        let refresh_config = if let Some(current) = pending.as_deref() {
            current.clone()
        } else {
            // Use the latest published catalog, not the original session config.
            let runtime = self.services.latest_mcp_runtime();
            let config = runtime.config();
            McpServerRefreshConfig {
                refresh_id: None,
                mcp_servers: serde_json::to_value(codex_mcp::configured_mcp_servers(config))?,
            }
        };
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
        let (mcp_projection, expected_runtime) = loop {
            let expected_runtime = self.services.latest_mcp_runtime();
            let mcp_projection = self
                .services
                .mcp_manager
                .runtime_config_for_step(
                    refresh_config,
                    &self.services.mcp_thread_init,
                    &self.services.thread_extension_data,
                    &turn_context.originator,
                )
                .await;
            let expected_runtime = {
                let Ok(_guard) = self.services.mcp_projection_lock.acquire().await else {
                    unreachable!("MCP projection semaphore is never closed");
                };
                let current = self.services.latest_mcp_runtime();
                if !Arc::ptr_eq(&current, &expected_runtime) {
                    continue;
                }
                current
            };
            break (mcp_projection, expected_runtime);
        };
        let local_context =
            self.local_mcp_context(&turn_context.environments, expected_runtime.runtime_context());
        self.refresh_mcp_servers_inner(
            &McpRequestBinding::from_turn(turn_context),
            mcp_projection,
            expected_runtime,
            local_context,
            /*refresh_id*/ None,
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

    pub(crate) async fn mcp_dependency_prompted(&self) -> HashSet<String> {
        let state = self.state.lock().await;
        state.mcp_dependency_prompted()
    }

    pub(crate) async fn record_mcp_dependency_prompted<I>(&self, names: I)
    where
        I: IntoIterator<Item = String>,
    {
        let mut state = self.state.lock().await;
        state.record_mcp_dependency_prompted(names);
    }
}

fn metadata_str<'a>(meta: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    meta.get(key).and_then(Value::as_str)
}

fn metadata_owned_string(meta: &Map<String, Value>, key: &str) -> Option<String> {
    metadata_str(meta, key)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn plugin_install_elicitation_telemetry_metadata(
    event: &EventMsg,
) -> Option<PluginInstallElicitationTelemetryMetadata> {
    let EventMsg::ElicitationRequest(ElicitationRequestEvent { request, .. }) = event else {
        return None;
    };
    let codex_protocol::approvals::ElicitationRequest::Form {
        meta: Some(Value::Object(meta)),
        ..
    } = request
    else {
        return None;
    };
    if metadata_str(meta, MCP_ELICITATION_APPROVAL_KIND_KEY)
        != Some(MCP_ELICITATION_APPROVAL_KIND_TOOL_SUGGESTION)
        || metadata_str(meta, TOOL_SUGGESTION_ACTION_KEY) != Some(TOOL_SUGGESTION_ACTION_INSTALL)
    {
        return None;
    }

    Some(PluginInstallElicitationTelemetryMetadata {
        tool_type: metadata_owned_string(meta, TOOL_SUGGESTION_TOOL_TYPE_KEY)?,
        tool_id: metadata_owned_string(meta, TOOL_SUGGESTION_TOOL_ID_KEY)?,
        tool_name: metadata_owned_string(meta, MCP_ELICITATION_TOOL_NAME_KEY)?,
    })
}

