use crate::request_processors::outcome::{PhaseOutcome, finish_phase};
use super::CatalogRequestProcessor;
use codex_protocol::timing::observations;
use crate::request_processors::ClientResponsePayload;
use crate::request_processors::ConfigOverrides;
use crate::request_processors::HookMetadata;
use crate::request_processors::HooksListParams;
use crate::request_processors::HooksListResponse;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Result;
use crate::request_processors::workspace_codex_plugins_enabled;
use futures::StreamExt;

const HOOKS_LIST_CWD_CONCURRENCY: usize = 5;

fn hooks_to_info(hooks: &[codex_hooks::HookListEntry]) -> Vec<HookMetadata> {
    hooks
        .iter()
        .map(|hook| HookMetadata {
            key: hook.key.clone(),
            event_name: hook.event_name.into(),
            handler_type: hook.handler_type.into(),
            matcher: hook.matcher.clone(),
            command: hook.command.clone(),
            timeout_sec: hook.timeout_sec,
            status_message: hook.status_message.clone(),
            source_path: hook.source_path.clone(),
            source: hook.source.into(),
            plugin_id: hook.plugin_id.clone(),
            display_order: hook.display_order,
            enabled: hook.enabled,
            is_managed: hook.is_managed,
            current_hash: hook.current_hash.clone(),
            trust_status: hook.trust_status.into(),
        })
        .collect()
}

impl CatalogRequestProcessor {
    pub(crate) async fn hooks_list(
        &self,
        params: HooksListParams,
        observation_id: Option<&str>,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.hooks_list_response(params, observation_id)
            .await
            .map(|response| Some(response.into()))
    }

    /// Handle `hooks/list` by resolving hooks for each requested cwd.
    async fn hooks_list_response(
        &self,
        params: HooksListParams,
        observation_id: Option<&str>,
    ) -> Result<HooksListResponse, JSONRPCErrorError> {
        let HooksListParams { cwds } = params;
        let default_cwd = cwds.is_empty();
        let cwds = if default_cwd {
            vec![self.config.cwd.to_path_buf()]
        } else {
            cwds
        };

        let fallback_operation = (observation_id.is_none() && observations::enabled())
            .then(|| uuid::Uuid::now_v7().to_string());
        let operation = observation_id.or(fallback_operation.as_deref());
        let request_span = operation.map(|id| {
            observations::Span::start(
                "hooks_list",
                "",
                "",
                id,
                serde_json::json!({ "cwd_count": cwds.len(), "default_cwd": default_cwd }),
            )
        });
        let auth_span = hooks_list_phase(operation, "hooks_list_auth", None);
        let auth = self.auth_manager.auth().await;
        finish_phase(auth_span, PhaseOutcome::Completed);
        let plugins_manager = self.thread_manager.plugins_manager();
        let jobs = cwds.into_iter().enumerate().map(|(cwd_index, cwd)| {
            let auth = &auth;
            let plugins_manager = &plugins_manager;
            let phase = move |kind: &'static str| hooks_list_phase(operation, kind, Some(cwd_index));
            async move {
                let config_span = phase("hooks_list_config");
                let config = self
                    .config_manager
                    .load_for_cwd(
                        /*request_overrides*/ None,
                        ConfigOverrides::default(),
                        Some(cwd.clone()),
                    )
                    .await;
                finish_phase(config_span, PhaseOutcome::Ok.for_result(&config));
                let config = match config {
                    Ok(config) => config,
                    Err(err) => {
                        let error_path = cwd.clone();
                        return codex_app_server_protocol_types::HooksListEntry {
                            cwd,
                            hooks: Vec::new(),
                            warnings: Vec::new(),
                            errors: vec![codex_app_server_protocol_types::HookErrorInfo {
                                path: error_path,
                                message: err.to_string(),
                            }],
                        };
                    }
                };
                let workspace_span = phase("hooks_list_workspace_policy");
                let workspace_allows_plugins = workspace_codex_plugins_enabled(
                    &self.thread_manager, &config,
                    auth.as_ref(),
                    &self.workspace_settings_cache,
                )
                .await;
                finish_phase(
                    workspace_span,
                    if workspace_allows_plugins { PhaseOutcome::Allowed } else { PhaseOutcome::Denied },
                );
                let mut errors = Vec::new();
                let plugin_hooks = if workspace_allows_plugins {
                    let plugins_span = phase("hooks_list_plugins");
                    let plugins_input = config.plugins_config_input();
                    let plugin_outcome = plugins_manager.plugins_for_config(&plugins_input).await;
                    errors.extend(plugin_outcome.discovery_warnings().iter().map(|message| {
                        codex_app_server_protocol_types::HookErrorInfo {
                            path: cwd.clone(),
                            message: message.clone(),
                        }
                    }));
                    let hook_outcome = codex_core_plugins::PluginHookLoadOutcome {
                        hook_sources: plugin_outcome.effective_plugin_hook_sources(),
                        hook_load_warnings: plugin_outcome.effective_plugin_hook_warnings(),
                    };
                    finish_phase(plugins_span, PhaseOutcome::Completed);
                    hook_outcome
                } else {
                    codex_core_plugins::PluginHookLoadOutcome::default()
                };
                let hooks_config = codex_hooks::HooksConfig {
                    bypass_hook_trust: config.bypass_hook_trust,
                    config_layer_stack: Some(config.config_layer_stack.as_ref().clone()),
                    plugin_hook_sources: plugin_hooks.hook_sources,
                    plugin_hook_load_warnings: plugin_hooks.hook_load_warnings,
                    ..Default::default()
                };
                let discovery_wait_span = phase("hooks_list_discovery_wait");
                let discovery_operation = operation.map(str::to_owned);
                // Include blocking-pool queue time. Dropping this request also
                // stops queued work and cooperatively cancels bundle traversal.
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
                let (cancelled, _cancel_on_drop) = tokio::sync::oneshot::channel::<()>();
                let discovery = tokio::task::spawn_blocking(move || {
                    let discovery_span = hooks_list_phase(
                        discovery_operation.as_deref(),
                        "hooks_list_discovery",
                        Some(cwd_index),
                    );
                    let hooks = codex_hooks::list_hooks_cancellable(hooks_config, &|| {
                        cancelled.is_closed() || tokio::time::Instant::now() >= deadline
                    });
                    finish_phase(
                        discovery_span,
                        if hooks.is_some() { PhaseOutcome::Completed } else { PhaseOutcome::Cancelled },
                    );
                    hooks
                });
                let (hooks, outcome) = match tokio::time::timeout_at(deadline, discovery).await {
                    Ok(Ok(Some(hooks))) => (Ok(hooks), PhaseOutcome::Ok),
                    Ok(Err(err)) => (Err(format!("hook discovery task failed: {err}")), PhaseOutcome::JoinError),
                    Ok(Ok(None)) | Err(_) => (Err("hook discovery timed out".to_owned()), PhaseOutcome::TimedOut),
                };
                finish_phase(discovery_wait_span, outcome);
                let hooks = match hooks {
                    Ok(hooks) => hooks,
                    Err(message) => {
                        errors.push(codex_app_server_protocol_types::HookErrorInfo {
                            path: cwd.clone(),
                            message,
                        });
                        return codex_app_server_protocol_types::HooksListEntry {
                            errors,
                            cwd,
                            hooks: Vec::new(),
                            warnings: Vec::new(),
                        };
                    }
                };
                codex_app_server_protocol_types::HooksListEntry {
                    cwd,
                    hooks: hooks_to_info(&hooks.hooks),
                    warnings: hooks.warnings,
                    errors,
                }
            }
        });
        let data = collect_hook_entries(jobs).await;
        finish_phase(request_span, PhaseOutcome::Assembled);
        Ok(HooksListResponse { data })
    }
}

fn hooks_list_phase(
    operation: Option<&str>,
    kind: &str,
    cwd_index: Option<usize>,
) -> Option<observations::Span> {
    operation.map(|id| {
        observations::Span::start(kind, "", "", id, serde_json::json!({ "cwd_index": cwd_index }))
    })
}

// Free completed slots immediately; response ordering is restored only after
// every directory has been inspected, including entries containing errors.
async fn collect_hook_entries<'a, T, I, F>(jobs: I) -> Vec<T>
where
    T: Send + 'a,
    I: IntoIterator<Item = F>,
    I::IntoIter: Send,
    F: std::future::Future<Output = T> + Send + 'a,
{
    let mut jobs = jobs.into_iter().enumerate();
    let mut pending =
        futures::stream::FuturesUnordered::<futures::future::BoxFuture<'a, (usize, T)>>::new();
    let mut entries = Vec::new();
    loop {
        // Erase each admitted future without retaining a higher-ranked map
        // adapter across await. At most the concurrency limit is allocated.
        while pending.len() < HOOKS_LIST_CWD_CONCURRENCY {
            let Some((index, job)) = jobs.next() else {
                break;
            };
            pending.push(Box::pin(async move { (index, job.await) }));
        }
        let Some(entry) = pending.next().await else {
            break;
        };
        entries.push(entry);
    }
    entries.sort_unstable_by_key(|(index, _)| *index);
    entries.into_iter().map(|(_, entry)| entry).collect()
}
