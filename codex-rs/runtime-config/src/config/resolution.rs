use codex_config::ConfigLayerStack;
use codex_config::ConfigRequirements;
use codex_config::ConstrainedWithSource;
use codex_config::DEFAULT_CHATGPT_BASE_URL;
use codex_config::canonicalize_chatgpt_base_url;
use codex_config::config_toml::ConfigToml;
use codex_config::config_toml::ProjectConfig;
use codex_config::types::UriBasedFileOpener;
use codex_config::validate_openai_base_url;
use codex_exec_server::ExecutorFileSystem;
use codex_features::DEFAULT_MAX_BACKGROUND_TERMINAL_TIMEOUT_MS;
use codex_features::Feature;
use codex_features::MIN_EMPTY_YIELD_TIME_MS;
use codex_git_utils::resolve_root_git_project_for_trust;
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::config_types::Personality;
use codex_protocol::config_types::SERVICE_TIER_DEFAULT_REQUEST_VALUE;
use codex_protocol::config_types::ServiceTier;
use codex_protocol::config_types::WebSearchConfig;
use codex_protocol::models::ActivePermissionProfile;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::normalize_for_native_workdir;
use codex_utils_path_uri::PathUri;
use std::io::ErrorKind;
use std::sync::Arc;

use super::AGENTS_MD_MAX_BYTES;
use super::Config;
use super::ConfigOverrides;
use super::ManagedFeatures;
use super::PermissionProfileSnapshot;
use super::PermissionProfileState;
use super::Permissions;
use super::TerminalResizeReflowConfig;
use super::TerminalResizeReflowMaxRows;
use super::dedupe_absolute_paths;
use super::is_builtin_permission_profile_name;
use super::mcp::constrain_mcp_servers;
use super::multi_agent_v2::resolve_multi_agent_v2_config;
use super::otel;
use super::permission_profile_catalog::permission_profile_catalog_from_permissions;
use super::permissions::BUILT_IN_DANGER_FULL_ACCESS_PROFILE;
use super::permissions::compile_permission_profile_selection;
use super::permissions::validate_user_permission_profile_names;
use super::resolve_sqlite_home_env;
use super::resolve_tool_suggest_config;
use super::runtime_permissions::merge_managed_permission_profiles;
use super::runtime_permissions::resolve_default_permissions;

fn apply_requirement_constrained_value<T>(
    field_name: &'static str,
    configured_value: T,
    constrained_value: &mut ConstrainedWithSource<T>,
    startup_warnings: &mut Vec<String>,
) -> std::io::Result<bool>
where
    T: Clone + std::fmt::Debug + Send + Sync,
{
    if let Err(err) = constrained_value.set(configured_value) {
        let fallback_value = constrained_value.get().clone();
        tracing::warn!(target: "codex_core::config",
            error = %err,
            ?fallback_value,
            requirement_source = ?constrained_value.source,
            "configured value is disallowed by requirements; falling back to required value for {field_name}"
        );
        let message = format!(
            "Configured value for `{field_name}` is disallowed by requirements; falling back to required value {fallback_value:?}. Details: {err}"
        );
        startup_warnings.push(message);

        constrained_value.set(fallback_value).map_err(|fallback_err| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "configured value for `{field_name}` is disallowed by requirements ({err}); fallback to a requirement-compliant value also failed ({fallback_err})"
                ),
            )
        })?;
        return Ok(true);
    }

    Ok(false)
}

/// Pure checks shared by config loading and pre-commit validation.
pub fn validate_runtime_settings(
    cfg: &ConfigToml,
) -> std::io::Result<(super::MultiAgentV2Config, Option<String>)> {
    let multi_agent_v2 = resolve_multi_agent_v2_config(cfg);
    let openai_base_url = cfg.openai_base_url.as_deref()
        .map(validate_openai_base_url)
        .transpose()
        .map_err(|message| std::io::Error::new(std::io::ErrorKind::InvalidData, message))?;
    multi_agent_v2.validate()?;
    Ok((multi_agent_v2, openai_base_url))
}

fn resolve_web_search_config(config_toml: &ConfigToml) -> Option<WebSearchConfig> {
    config_toml
        .tools
        .as_ref()
        .and_then(|tools| tools.web_search.as_ref())
        .cloned()
        .map(Into::into)
}

fn resolve_terminal_resize_reflow_config(config_toml: &ConfigToml) -> TerminalResizeReflowConfig {
    let Some(tui) = config_toml.tui.as_ref() else {
        return TerminalResizeReflowConfig::default();
    };

    TerminalResizeReflowConfig {
        max_rows: match tui.terminal_resize_reflow_max_rows {
            Some(0) => TerminalResizeReflowMaxRows::Disabled,
            Some(rows) => TerminalResizeReflowMaxRows::Limit(rows),
            None => TerminalResizeReflowMaxRows::Auto,
        },
    }
}

impl Config {

    pub(crate) async fn load_config_with_layer_stack(
        fs: &dyn ExecutorFileSystem,
        cfg: ConfigToml,
        overrides: ConfigOverrides,
        persisted_permission_profile: Option<PermissionProfileSnapshot>,
        codex_home: AbsolutePathBuf,
        config_layer_stack: ConfigLayerStack,
        ignore_project_config: bool,
    ) -> std::io::Result<Self> {
        // Keep the large config-construction future off small caller stacks.
        Box::pin(async move {
        // Ensure that every field of ConfigRequirements is applied to the final
        // Config.
        let ConfigRequirements {
            approval_policy: mut constrained_approval_policy,
            permission_profile: constrained_permission_profile,
            windows_sandbox_mode: _,
            allow_managed_hooks_only: _,
            allow_appshots: _,
            allow_remote_control: _,
            allow_chatgpt_login: _,
            computer_use: _,
            feature_requirements,
            managed_hooks: _,
            mcp_servers,
            plugins: _,
            marketplaces: _,
            exec_policy: _,
            enforce_residency,
            network: _,
            filesystem: _,
        } = config_layer_stack.requirements().clone();

        let mut startup_warnings = config_layer_stack
            .startup_warnings()
            .unwrap_or_default()
            .to_vec();

        let session_config_overrides = Arc::new(overrides.clone());
        // Destructure ConfigOverrides fully to ensure all overrides are applied.
        let ConfigOverrides {
            model,
            review_model: override_review_model,
            cwd,
            approval_policy: approval_policy_override,
            headless_approval_policy,
            default_permissions: default_permissions_override,
            service_tier: service_tier_override,
            codex_self_exe,
            base_instructions,
            developer_instructions,
            personality,
            show_raw_agent_reasoning,
            bypass_hook_trust,
            additional_writable_roots,
            workspace_roots: workspace_roots_override,
        } = overrides;
        let bypass_hook_trust = bypass_hook_trust.unwrap_or_default();

        if bypass_hook_trust {
            startup_warnings.push(
                "`--dangerously-bypass-hook-trust` is enabled. Enabled hooks may run without review for this invocation."
                    .to_string(),
            );
        }

        let tool_suggest = resolve_tool_suggest_config(&cfg, &config_layer_stack);
        let features = ManagedFeatures::from_config_toml(&cfg, feature_requirements)?;
        let resolved_cwd = AbsolutePathBuf::try_from(normalize_for_native_workdir({
            use std::env;

            match cwd {
                None => {
                    tracing::info!(target: "codex_core::config", "cwd not set, using current dir");
                    env::current_dir()?
                }
                Some(p) if p.is_absolute() => p,
                Some(p) => {
                    // Resolve relative path against the current working directory.
                    tracing::info!(target: "codex_core::config", "cwd is relative, resolving against current dir");
                    let mut current = env::current_dir()?;
                    current.push(p);
                    current
                }
            }
        }))?;
        let requested_additional_writable_roots: Vec<AbsolutePathBuf> = additional_writable_roots
            .into_iter()
            .map(|path| AbsolutePathBuf::resolve_path_against_base(path, resolved_cwd.as_path()))
            .collect();
        let project_discovery = if ignore_project_config {
            None
        } else {
            config_layer_stack
                .project_discovery()
                .filter(|discovery| discovery.matches(&resolved_cwd, fs))
        };
        let repo_root = if ignore_project_config {
            None
        } else if let Some(discovery) = project_discovery {
            discovery.git_trust_root().cloned()
        } else {
            resolve_root_git_project_for_trust(fs, &resolved_cwd).await
        };
        let active_project = if let Some(lookup_keys) =
            project_discovery.and_then(|discovery| discovery.active_project_lookup_keys())
        {
            cfg.get_active_project_for_lookup_keys(lookup_keys)
                .unwrap_or(ProjectConfig { trust_level: None })
        } else {
            cfg.get_active_project(
                resolved_cwd.as_path(),
                repo_root.as_ref().map(AbsolutePathBuf::as_path),
            )
            .unwrap_or(ProjectConfig { trust_level: None })
        };
        let requirements_toml = config_layer_stack.requirements_toml();
        let profiles = merge_managed_permission_profiles(cfg.permissions.as_ref(), requirements_toml)?;
        validate_user_permission_profile_names(profiles.as_ref())?;
        let mut workspace_roots = workspace_roots_override.unwrap_or_else(|| {
            let mut workspace_roots = vec![resolved_cwd.clone()];
            workspace_roots.extend(requested_additional_writable_roots);
            workspace_roots
        });
        dedupe_absolute_paths(&mut workspace_roots);
        if persisted_permission_profile.is_some() && default_permissions_override.is_some() {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                "a persisted permission profile conflicts with an explicit default_permissions override",
            ));
        }
        let (selection, validated_profile_id, explicit_permissions_trust_project) =
            if let Some(snapshot) = persisted_permission_profile.as_ref() {
                // A persisted policy is not a new grant of project trust and its
                // name may no longer resolve to the same definition on disk.
                (snapshot.clone(), None, false)
            } else {
                let selected_profile_id = resolve_default_permissions(
                    profiles.as_ref(),
                    default_permissions_override.as_deref(),
                    cfg.default_permissions.as_deref(),
                    requirements_toml,
                    &mut startup_warnings,
                )?;
                let profile_id = selected_profile_id.unwrap_or(BUILT_IN_DANGER_FULL_ACCESS_PROFILE);
                let warnings_start = startup_warnings.len();
                let compiled = compile_permission_profile_selection(
                        profiles.as_ref(),
                        profile_id,
                        resolved_cwd.as_path(),
                        &mut startup_warnings,
                    );
                for message in &startup_warnings[warnings_start..] {
                    tracing::warn!(target: "codex_core::config::permissions", "{message}");
                }
                let (permission_profile, mut profile_workspace_roots) = compiled?;
                dedupe_absolute_paths(&mut profile_workspace_roots);
                if codex_sandboxing::is_retrieval_profile(profile_id) {
                    if workspace_roots.as_slice() != std::slice::from_ref(&resolved_cwd)
                        || profile_workspace_roots.as_slice() != std::slice::from_ref(&resolved_cwd)
                    {
                        return Err(std::io::Error::new(
                            ErrorKind::PermissionDenied, "retrieval requires exactly the fixture workspace",
                        ));
                    }
                    codex_sandboxing::bind_retrieval_fixture(
                        profile_id, &permission_profile, resolved_cwd.as_path(), codex_home.as_path(),
                    )?;
                }
                let trusts_project = selected_profile_id.is_some()
                    && default_permissions_override
                        .as_deref()
                        .or(cfg.default_permissions.as_deref())
                        .is_none_or(|requested| requested == profile_id)
                    && match &permission_profile {
                        PermissionProfile::Disabled => true,
                        PermissionProfile::Managed { .. } => permission_profile
                            .clone()
                            .materialize_project_roots_with_workspace_roots(&workspace_roots)
                            .file_system_sandbox_policy()
                            .can_write_path_with_cwd(resolved_cwd.as_path(), resolved_cwd.as_path()),
                        PermissionProfile::External { .. } => false,
                    };
                let active = ActivePermissionProfile {
                    id: profile_id.to_string(),
                    extends: profiles
                        .as_ref()
                        .and_then(|profiles| profiles.entries.get(profile_id))
                        .and_then(|profile| profile.extends.clone()),
                };
                (
                    PermissionProfileSnapshot::active_with_profile_workspace_roots(
                        permission_profile,
                        active,
                        profile_workspace_roots,
                    ),
                    Some(profile_id),
                    trusts_project,
                )
            };
        let permission_profile_state = PermissionProfileState::from_config_selection(
            constrained_permission_profile.value,
            selection,
            requirements_toml.allowed_permission_profiles.clone(),
        )?;
        let custom_permission_profiles = permission_profile_catalog_from_permissions(
            &config_layer_stack,
            profiles.as_ref(),
            resolved_cwd.as_path(),
            validated_profile_id.map(|id| (id, permission_profile_state.permission_profile())),
        )?
        .into_iter()
        .filter(|profile| !is_builtin_permission_profile_name(&profile.id))
        .collect();
        let effective_approval_policy_override = approval_policy_override.or(headless_approval_policy);
        let approval_policy_was_explicit =
            effective_approval_policy_override.is_some() || cfg.approval_policy.is_some();
        let mut approval_policy = effective_approval_policy_override
            .or(cfg.approval_policy)
            .unwrap_or_else(|| {
                if active_project.is_trusted() {
                    AskForApproval::OnRequest
                } else if active_project.is_untrusted() {
                    AskForApproval::UnlessTrusted
                } else {
                    AskForApproval::default()
                }
            });
        if !approval_policy_was_explicit
            && let Err(err) = constrained_approval_policy.can_set(&approval_policy)
        {
            tracing::warn!(target: "codex_core::config",
                error = %err,
                "default approval policy is disallowed by requirements; falling back to required default"
            );
            approval_policy = constrained_approval_policy.value();
        }
        let web_search_config = resolve_web_search_config(&cfg);
        let (multi_agent_v2, openai_base_url) = validate_runtime_settings(&cfg)?;
        let terminal_resize_reflow = resolve_terminal_resize_reflow_config(&cfg);

        let base_instructions = match base_instructions {
            Some(instructions) => Some(instructions),
            None => Self::try_read_non_empty_file(
                fs,
                cfg.model_instructions_file.as_ref(),
                "model instructions file",
            )
            .await?
            .or_else(|| cfg.instructions.clone()),
        };

        let shell_environment_policy = cfg.shell_environment_policy.into();
        let allow_login_shell = cfg.allow_login_shell.unwrap_or(true);

        let history = cfg.history.unwrap_or_default();

        let agent_interrupt_message_enabled = cfg
            .agents
            .as_ref()
            .and_then(|agents| agents.interrupt_message)
            .unwrap_or(true);
        let background_terminal_max_timeout = cfg
            .background_terminal_max_timeout
            .unwrap_or(DEFAULT_MAX_BACKGROUND_TERMINAL_TIMEOUT_MS)
            .max(MIN_EMPTY_YIELD_TIME_MS);

        let forced_chatgpt_workspace_id = cfg
            .forced_chatgpt_workspace_id
            .clone()
            .map(codex_config::config_toml::ForcedChatgptWorkspaceIds::into_vec)
            .map(|values| {
                values
                    .into_iter()
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
                    .collect::<Vec<_>>()
            })
            .filter(|values| !values.is_empty());

        let model = model.or(cfg.model);
        let notices = cfg.notice.unwrap_or_default();
        let service_tier = match service_tier_override {
            Some(Some(service_tier)) => Some(service_tier),
            Some(None) => Some(SERVICE_TIER_DEFAULT_REQUEST_VALUE.to_string()),
            None => cfg.service_tier,
        };
        // Keep the requested preference so the session can explain why it is
        // omitted. Dropping Fast here loses that information before warnings.
        let service_tier = service_tier.map(|service_tier| {
            ServiceTier::from_request_value(&service_tier)
                .map_or(service_tier, |tier| tier.request_value().to_string())
        });

        let developer_instructions = developer_instructions.or(cfg.developer_instructions);
        let include_permissions_instructions = cfg.include_permissions_instructions.unwrap_or(true);
        let include_environment_context = cfg.include_environment_context.unwrap_or(true);
        let personality = personality
            .or(cfg.personality)
            .or_else(|| {
                features
                    .enabled(Feature::Personality)
                    .then_some(Personality::Pragmatic)
            });

        let review_model = override_review_model.or(cfg.review_model);

        let log_dir = cfg
            .log_dir
            .as_ref()
            .map(AbsolutePathBuf::to_path_buf)
            .unwrap_or_else(|| codex_home.join("log").to_path_buf());
        let sqlite_home = cfg
            .sqlite_home
            .as_ref()
            .map(AbsolutePathBuf::to_path_buf)
            .or_else(|| resolve_sqlite_home_env(&resolved_cwd))
            .unwrap_or_else(|| codex_home.to_path_buf());
        if let Some(fixture) = codex_sandboxing::retrieval_fixture()
            && (fixture.root() != resolved_cwd.as_path()
                || workspace_roots.as_slice() != std::slice::from_ref(&resolved_cwd)
                || sqlite_home != codex_home.as_path().join("sqlite")
                || fixture.root().parent() != codex_home.as_path().parent()
                || codex_home.as_path().file_name() != Some("home".as_ref()))
        {
            return Err(std::io::Error::new(
                ErrorKind::PermissionDenied, "retrieval workspace or private home changed",
            ));
        }
        apply_requirement_constrained_value(
            "approval_policy",
            approval_policy,
            &mut constrained_approval_policy,
            &mut startup_warnings,
        )?;
        let mcp_servers = constrain_mcp_servers(cfg.mcp_servers.clone(), mcp_servers.as_ref())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("{e}")))?;

        let otel = otel::resolve_config(cfg.otel.unwrap_or_default(), &mut startup_warnings);
        let config = Self {
            model,
            service_tier,
            review_model,
            model_auto_compact_token_limit_scope: cfg
                .model_auto_compact_token_limit_scope
                .unwrap_or(AutoCompactTokenLimitScope::BodyAfterPrefix),
            cwd: resolved_cwd,
            workspace_roots: workspace_roots.clone(),
            startup_warnings,
            permissions: Permissions {
                approval_policy: constrained_approval_policy.value,
                permission_profile_state,
                workspace_roots,
                allow_login_shell,
                shell_environment_policy,
            },
            explicit_permissions_trust_project,
            custom_permission_profiles,
            enforce_residency: enforce_residency.value,
            base_instructions,
            personality,
            developer_instructions,
            include_permissions_instructions,
            include_skill_instructions: true,
            include_environment_context,

            mcp_servers,
            project_doc_max_bytes: cfg.project_doc_max_bytes.unwrap_or(AGENTS_MD_MAX_BYTES),
            project_doc_fallback_filenames: cfg
                .project_doc_fallback_filenames
                .unwrap_or_default()
                .into_iter()
                .filter_map(|name| {
                    let trimmed = name.trim();
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_string())
                    }
                })
                .collect(),
            tool_output_token_limit: cfg.tool_output_token_limit,
            validation_mode: cfg.validation_mode.unwrap_or_default(),
            completed_tool_history_projection: true,
            pressure_reasoning_retirement: true,
            agent_interrupt_message_enabled,
            codex_home,
            sqlite_home,
            log_dir,
            config_lock_export_dir: cfg
                .debug
                .as_ref()
                .and_then(|debug| debug.config_lockfile.as_ref())
                .and_then(|config_lock| config_lock.export_dir.clone()),
            config_lock_allow_codex_version_mismatch: cfg
                .debug
                .as_ref()
                .and_then(|debug| debug.config_lockfile.as_ref())
                .and_then(|config_lock| config_lock.allow_codex_version_mismatch)
                .unwrap_or(false),
            config_lock_save_fields_resolved_from_model_catalog: cfg
                .debug
                .as_ref()
                .and_then(|debug| debug.config_lockfile.as_ref())
                .and_then(|config_lock| config_lock.save_fields_resolved_from_model_catalog)
                .unwrap_or(true),
            config_lock_toml: None,
            config_lock_user_config_file: None,
            config_layer_stack: Arc::new(config_layer_stack),
            session_config_overrides,
            persisted_permission_profile,
            history,
            extra_config: None,
            bypass_hook_trust,
            file_opener: cfg.file_opener.unwrap_or(UriBasedFileOpener::VsCode),
            codex_self_exe,

            hide_agent_reasoning: cfg.hide_agent_reasoning.unwrap_or(false),
            show_raw_agent_reasoning: show_raw_agent_reasoning
                .or(cfg.show_raw_agent_reasoning)
                .unwrap_or(true),
            model_reasoning_effort: cfg.model_reasoning_effort,
            model_reasoning_summary: cfg.model_reasoning_summary,
            model_verbosity: cfg.model_verbosity,
            chatgpt_base_url: canonicalize_chatgpt_base_url(
                cfg.chatgpt_base_url
                    .as_deref()
                    .unwrap_or(DEFAULT_CHATGPT_BASE_URL),
            ),
            openai_base_url,
            experimental_thread_config_endpoint: cfg.experimental_thread_config_endpoint,
            forced_chatgpt_workspace_id,
            web_search_config,
            background_terminal_max_timeout,
            multi_agent_v2,
            features,
            suppress_unstable_features_warning: cfg
                .suppress_unstable_features_warning
                .unwrap_or(false),
            active_project,
            notices,
            disable_paste_burst: cfg.disable_paste_burst.unwrap_or(false),
            analytics_enabled: cfg.analytics.as_ref().and_then(|a| a.enabled),
            feedback_enabled: cfg
                .feedback
                .as_ref()
                .and_then(|feedback| feedback.enabled)
                .unwrap_or(true),
            tool_suggest,
            tui_notifications: cfg
                .tui
                .as_ref()
                .map(|t| t.notification_settings.clone())
                .unwrap_or_default(),
            animations: cfg.tui.as_ref().map(|t| t.animations).unwrap_or(true),
            show_tooltips: cfg.tui.as_ref().map(|t| t.show_tooltips).unwrap_or(true),
            model_availability_nux: cfg
                .tui
                .as_ref()
                .map(|t| t.model_availability_nux.clone())
                .unwrap_or_default(),
            tui_vim_mode_default: cfg
                .tui
                .as_ref()
                .map(|t| t.vim_mode_default)
                .unwrap_or(false),
            tui_raw_output_mode: cfg
                .tui
                .as_ref()
                .map(|t| t.raw_output_mode)
                .unwrap_or(false),
            tui_alternate_screen: cfg
                .tui
                .as_ref()
                .map(|t| t.alternate_screen)
                .unwrap_or_default(),
            tui_status_line: cfg.tui.as_ref().and_then(|t| t.status_line.clone()),
            tui_status_line_use_colors: cfg
                .tui
                .as_ref()
                .map(|t| t.status_line_use_colors)
                .unwrap_or(true),
            tui_terminal_title: cfg.tui.as_ref().and_then(|t| t.terminal_title.clone()),
            tui_theme: cfg.tui.as_ref().and_then(|t| t.theme.clone()),
            tui_pet: cfg.tui.as_ref().and_then(|t| t.pet.clone()),
            tui_pet_anchor: cfg
                .tui
                .as_ref()
                .map(|t| t.pet_anchor)
                .unwrap_or_default(),
            tui_session_picker_view: cfg
                .tui
                .as_ref()
                .and_then(|t| t.session_picker_view)
                .unwrap_or_default(),
            terminal_resize_reflow,
            tui_keymap: cfg
                .tui
                .as_ref()
                .map(|t| t.keymap.clone())
                .unwrap_or_default(),
            otel,
        };
        Ok(config)
        })
        .await
    }

    /// If `path` is `Some`, attempts to read the file at the given path and
    /// returns its contents as a trimmed `String`. If the file is empty, or
    /// is `Some` but cannot be read, returns an `Err`.
    async fn try_read_non_empty_file(
        fs: &dyn ExecutorFileSystem,
        path: Option<&AbsolutePathBuf>,
        context: &str,
    ) -> std::io::Result<Option<String>> {
        let Some(path) = path else {
            return Ok(None);
        };

        let path_uri = PathUri::from_abs_path(path);
        let contents = fs
            .read_file_text(&path_uri, /*sandbox*/ None)
            .await
            .map_err(|e| {
                std::io::Error::new(
                    e.kind(),
                    format!("failed to read {context} {}: {e}", path.display()),
                )
            })?;

        let s = contents.trim().to_string();
        if s.is_empty() {
            Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("{context} is empty: {}", path.display()),
            ))
        } else {
            Ok(Some(s))
        }
    }
}
