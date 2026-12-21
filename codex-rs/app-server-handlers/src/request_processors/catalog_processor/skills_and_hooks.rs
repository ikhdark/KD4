use super::CatalogRequestProcessor;
use codex_protocol::timing::observations;
use crate::request_processors::AbsolutePathBuf;
use crate::request_processors::ClientResponsePayload;
use crate::request_processors::ConfigEdit;
use crate::request_processors::ConfigEditsBuilder;
use crate::request_processors::ConfigOverrides;
use crate::request_processors::HashSet;
use crate::request_processors::HookMetadata;
use crate::request_processors::HooksListParams;
use crate::request_processors::HooksListResponse;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::PathBuf;
use crate::request_processors::Result;
use crate::request_processors::ServerNotification;
use crate::request_processors::SkillsConfigWriteParams;
use crate::request_processors::SkillsConfigWriteResponse;
use crate::request_processors::SkillsExtraRootsSetParams;
use crate::request_processors::SkillsExtraRootsSetResponse;
use crate::request_processors::SkillsListParams;
use crate::request_processors::SkillsListResponse;
use crate::request_processors::config_errors::ConfigLoadResultExt;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_params;
use crate::request_processors::load_latest_config;
use crate::request_processors::workspace_codex_plugins_enabled;
use futures::StreamExt;
use std::collections::HashMap;

const SKILLS_LIST_CWD_CONCURRENCY: usize = 5;

fn skills_to_info<'a>(
    skills: impl Iterator<Item = &'a codex_core::skills::SkillMetadata>,
    disabled_paths: &HashSet<AbsolutePathBuf>,
) -> Vec<codex_app_server_protocol_types::SkillMetadata> {
    skills
        .map(|skill| {
            let enabled =
                skill.source.is_some() || !disabled_paths.contains(&skill.path_to_skills_md);
            codex_app_server_protocol_types::SkillMetadata {
                name: skill.name.clone(),
                description: skill.description.clone(),
                short_description: skill.short_description.clone(),
                interface: skill.interface.clone().map(Into::into),
                dependencies: skill.dependencies.clone().map(Into::into),
                path: skill.path_to_skills_md.clone(),
                scope: skill.scope.into(),
                enabled,
            }
        })
        .collect()
}

fn skills_list_error(
    index: usize,
    cwd: PathBuf,
    message: String,
) -> (usize, codex_app_server_protocol_types::SkillsListEntry) {
    let error = codex_app_server_protocol_types::SkillErrorInfo {
        path: cwd.clone(),
        message,
    };
    (
        index,
        codex_app_server_protocol_types::SkillsListEntry {
            cwd,
            skills: Vec::new(),
            errors: vec![error],
        },
    )
}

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

fn errors_to_info(
    errors: &[codex_core::skills::SkillError],
) -> Vec<codex_app_server_protocol_types::SkillErrorInfo> {
    errors
        .iter()
        .map(|err| codex_app_server_protocol_types::SkillErrorInfo {
            path: err.path.to_path_buf(),
            message: err.message.clone(),
        })
        .collect()
}

impl CatalogRequestProcessor {
    pub(crate) async fn skills_list(
        &self,
        params: SkillsListParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.skills_list_response(params, |_| true)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn hooks_list(
        &self,
        params: HooksListParams,
        observation_id: Option<&str>,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.hooks_list_response(params, observation_id)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn skills_config_write(
        &self,
        params: SkillsConfigWriteParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.skills_config_write_response_inner(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn skills_extra_roots_set(
        &self,
        params: SkillsExtraRootsSetParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.skills_extra_roots_set_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    async fn skills_list_response(
        &self,
        params: SkillsListParams,
        include_skill: impl Fn(&codex_core::skills::SkillMetadata) -> bool + Sync,
    ) -> Result<SkillsListResponse, JSONRPCErrorError> {
        let SkillsListParams { cwds, force_reload } = params;
        let cwds = if cwds.is_empty() {
            vec![self.config.cwd.to_path_buf()]
        } else {
            cwds
        };

        let config = load_latest_config(&self.config_manager, /*fallback_cwd*/ None).await?;
        let auth = self.auth_manager.auth().await;
        let workspace_codex_plugins_enabled = workspace_codex_plugins_enabled(
            &config,
            auth.as_ref(),
            Some(&self.workspace_settings_cache),
        )
        .await;
        let skills_service = self.thread_manager.skills_service();
        if force_reload {
            // One generation fence per RPC, before parallel cwd loads.
            skills_service.clear_cache();
        }
        let skill_snapshot_generation = skills_service.snapshot_generation();
        let plugin_discovery_generation = skills_service.reusable_snapshot_generation();
        let plugins_manager = self.thread_manager.plugins_manager();
        let fs = self
            .thread_manager
            .environment_manager()
            .environment()
            .get_filesystem();
        // Use the same lexical cwd resolution as discovery. Filesystem aliases
        // such as symlinks can still have different project config.
        let mut groups: Vec<(_, Vec<_>)> = Vec::new();
        let mut group_indices = HashMap::new();
        let mut data = Vec::with_capacity(cwds.len());
        for (index, cwd) in cwds.into_iter().enumerate() {
            match AbsolutePathBuf::relative_to_current_dir(&cwd) {
                Ok(cwd_abs) => {
                    let group_index = *group_indices.entry(cwd_abs.clone()).or_insert_with(|| {
                        let group_index = groups.len();
                        groups.push((cwd_abs, Vec::new()));
                        group_index
                    });
                    groups[group_index].1.push((index, cwd));
                }
                Err(error) => data.push(skills_list_error(index, cwd, error.to_string())),
            }
        }
        let mut data = futures::stream::iter(groups)
            .map(|(cwd_abs, requested)| {
                let config = &config;
                let fs = fs.clone();
                let plugins_manager = &plugins_manager;
                let skills_service = &skills_service;
                let include_skill = &include_skill;
                async move {
                    let outcome = async {
                        let config_layer_stack = self
                            .config_manager
                            .load_config_layers_for_cwd(cwd_abs.clone())
                            .await
                            .map_config_load_error()
                            .map_err(|error| error.message)?;
                        let (effective_skill_roots, plugin_skill_snapshots) = if workspace_codex_plugins_enabled {
                            plugins_manager
                                .effective_skill_roots_with_snapshots_for_layer_stack(
                                    &config_layer_stack,
                                    plugin_discovery_generation,
                                )
                                .await
                        } else {
                            (Vec::new(), None)
                        };
                        let skills_input = codex_core::skills::SkillsLoadInput::new(
                            cwd_abs.clone(),
                            effective_skill_roots,
                            config_layer_stack,
                            config.bundled_skills_enabled(),
                        );
                        let snapshot = skills_service
                            // The RPC already fenced both cache tiers once, before parallel loads.
                            .snapshot_for_cwd_with_plugin_skill_preload(
                                &skills_input,
                                false,
                                Some(fs),
                                plugin_skill_snapshots.as_ref().map(|snapshots| {
                                    (skill_snapshot_generation, snapshots)
                                }),
                            )
                            .await;
                        let outcome = snapshot.outcome();
                        let skills = skills_to_info(
                            outcome.skills.iter().filter(|skill| include_skill(skill)),
                            &outcome.disabled_paths,
                        );
                        Ok::<_, String>((skills, errors_to_info(&outcome.errors)))
                    }
                    .await;
                    let entry = |(index, cwd), outcome| match outcome {
                        Ok((skills, errors)) => (
                            index,
                            codex_app_server_protocol_types::SkillsListEntry { cwd, skills, errors },
                        ),
                        Err(message) => skills_list_error(index, cwd, message),
                    };
                    // Preserve the original cwd spelling and one entry per input.
                    // Move the result for the first input; clone only for aliases.
                    let mut requested = requested.into_iter();
                    let Some(first) = requested.next() else {
                        unreachable!("each discovery job has a cwd");
                    };
                    let mut entries = Vec::with_capacity(requested.len() + 1);
                    entries.extend(requested.map(|cwd| entry(cwd, outcome.clone())));
                    entries.push(entry(first, outcome));
                    entries
                }
            })
            .buffer_unordered(SKILLS_LIST_CWD_CONCURRENCY)
            .fold(data, |mut data, entries| async {
                data.extend(entries);
                data
            })
            .await;
        data.sort_unstable_by_key(|(index, _)| *index);
        let data = data.into_iter().map(|(_, entry)| entry).collect();
        Ok(SkillsListResponse { data })
    }

    async fn skills_extra_roots_set_response(
        &self,
        params: SkillsExtraRootsSetParams,
    ) -> Result<SkillsExtraRootsSetResponse, JSONRPCErrorError> {
        let SkillsExtraRootsSetParams { extra_roots } = params;
        self.skills_watcher
            .set_runtime_extra_roots(extra_roots)
            .await
            .map_err(internal_error)?;
        self.outgoing
            .send_server_notification(ServerNotification::SkillsChanged(
                codex_app_server_protocol_types::SkillsChangedNotification {},
            ))
            .await;
        Ok(SkillsExtraRootsSetResponse {})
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
        finish_hooks_list_phase(auth_span, "completed");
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
                finish_hooks_list_phase(config_span, if config.is_ok() { "ok" } else { "error" });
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
                    &config,
                    auth.as_ref(),
                    Some(&self.workspace_settings_cache),
                )
                .await;
                finish_hooks_list_phase(
                    workspace_span,
                    if workspace_allows_plugins { "allowed" } else { "denied" },
                );
                let plugin_hooks = if workspace_allows_plugins {
                    let plugins_span = phase("hooks_list_plugins");
                    let plugins_input = config.plugins_config_input();
                    let plugin_outcome = plugins_manager.plugins_for_config(&plugins_input).await;
                    let hook_outcome = codex_core_plugins::PluginHookLoadOutcome {
                        hook_sources: plugin_outcome.effective_plugin_hook_sources(),
                        hook_load_warnings: plugin_outcome.effective_plugin_hook_warnings(),
                    };
                    finish_hooks_list_phase(plugins_span, "completed");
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
                    finish_hooks_list_phase(
                        discovery_span,
                        if hooks.is_some() { "completed" } else { "cancelled" },
                    );
                    hooks
                });
                let (hooks, outcome) = match tokio::time::timeout_at(deadline, discovery).await {
                    Ok(Ok(Some(hooks))) => (Ok(hooks), "ok"),
                    Ok(Err(err)) => (Err(format!("hook discovery task failed: {err}")), "join_error"),
                    Ok(Ok(None)) | Err(_) => (Err("hook discovery timed out".to_owned()), "timed_out"),
                };
                finish_hooks_list_phase(discovery_wait_span, outcome);
                let hooks = match hooks {
                    Ok(hooks) => hooks,
                    Err(message) => {
                        return codex_app_server_protocol_types::HooksListEntry {
                            errors: vec![codex_app_server_protocol_types::HookErrorInfo {
                                path: cwd.clone(),
                                message,
                            }],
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
                    errors: Vec::new(),
                }
            }
        });
        let data = collect_hook_entries(jobs).await;
        finish_hooks_list_phase(request_span, "assembled");
        Ok(HooksListResponse { data })
    }

    async fn skills_config_write_response_inner(
        &self,
        params: SkillsConfigWriteParams,
    ) -> Result<SkillsConfigWriteResponse, JSONRPCErrorError> {
        let SkillsConfigWriteParams {
            path,
            name,
            enabled,
        } = params;
        let selected_name = name.as_deref().map(str::trim);
        let edit = match (path.as_ref(), selected_name) {
            (Some(path), None) => ConfigEdit::SetSkillConfig {
                path: path.to_path_buf(),
                enabled,
            },
            (None, Some(name)) if !name.is_empty() => ConfigEdit::SetSkillConfigByName {
                name: name.to_owned(),
                enabled,
            },
            _ => {
                return Err(invalid_params(
                    "skills/config/write requires exactly one of path or name",
                ));
            }
        };
        let edits = vec![edit];
        ConfigEditsBuilder::for_config(&self.config)
            .with_edits(edits)
            .apply()
            .await
            .map_err(|err| internal_error(format!("failed to update skill settings: {err}")))?;
        // Writing a lower-precedence setting does not establish effective policy.
        self.config_manager.invalidate_load_cache();
        self.thread_manager.plugins_manager().clear_cache();
        self.thread_manager.skills_service().clear_cache();
        let canonical_path = match path.clone() {
            // Keep AbsolutePathBuf's platform-specific canonicalization and
            // fall back to the original path if resolution fails.
            Some(path) => tokio::task::spawn_blocking(move || path.canonicalize().ok())
                .await
                .ok()
                .flatten(),
            None => None,
        };
        // A path can identify a project outside the server cwd; a name alone cannot.
        let cwd = path
            .as_ref()
            .and_then(skill_project_cwd)
            .or_else(|| canonical_path.as_ref().and_then(skill_project_cwd));
        let cwds = match cwd {
            Some(cwd) if cwd != self.config.cwd => {
                vec![self.config.cwd.to_path_buf(), cwd.into_path_buf()]
            }
            _ => Vec::new(),
        };
        let reloaded = self
            .skills_list_response(
                SkillsListParams {
                    cwds,
                    force_reload: false,
                },
                |skill| {
                    path.as_ref() == Some(&skill.path_to_skills_md)
                        || canonical_path.as_ref() == Some(&skill.path_to_skills_md)
                        || selected_name.is_some_and(|name| skill.name == name)
                },
            )
            .await
            .map_err(|mut error| {
                let data = error.data.get_or_insert_with(|| serde_json::json!({}));
                if let Some(object) = data.as_object_mut() {
                    object.insert("configurationCommitted".to_string(), serde_json::json!(true));
                }
                error
            })?;
        let mut matching = reloaded.data.iter().flat_map(|entry| &entry.skills);
        let partial_error = || {
            let mut error = internal_error("skill setting saved, but its effective state is unavailable or differs across sources");
            error.data = Some(serde_json::json!({"reason": "effectiveSkillStateUnavailable", "configurationCommitted": true}));
            error
        };
        let effective_enabled = matching.next().ok_or_else(partial_error)?.enabled;
        if matching.any(|skill| skill.enabled != effective_enabled) {
            return Err(partial_error());
        }
        Ok(SkillsConfigWriteResponse { effective_enabled })
    }
}

// Use the directory that owns the skill root, not the skill's own directory.
fn skill_project_cwd(path: &AbsolutePathBuf) -> Option<AbsolutePathBuf> {
    let matches = |name: &std::ffi::OsStr, expected: &str| {
        if cfg!(windows) {
            name.eq_ignore_ascii_case(expected)
        } else {
            name == expected
        }
    };
    path.ancestors().skip(1).find_map(|ancestor| {
        if !matches(ancestor.file_name()?, "skills") {
            return None;
        }
        let root_owner = ancestor.parent()?;
        let name = root_owner.file_name()?;
        if matches(name, ".agents") || matches(name, ".codex") {
            root_owner.parent()
        } else {
            None
        }
    })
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

fn finish_hooks_list_phase(span: Option<observations::Span>, outcome: &str) {
    if let Some(span) = span {
        span.finish(outcome, serde_json::Value::Null);
    }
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
        while pending.len() < SKILLS_LIST_CWD_CONCURRENCY {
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
