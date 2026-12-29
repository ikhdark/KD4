use codex_config::ConfigLayerStack;
use codex_config::ConfigRequirements;
use codex_config::ConstrainedWithSource;
use codex_config::DEFAULT_CHATGPT_BASE_URL;
use codex_config::canonicalize_chatgpt_base_url;
use codex_config::config_toml::ConfigToml;
use codex_config::config_toml::DEFAULT_ALLOW_LOGIN_SHELL;
use codex_config::config_toml::DEFAULT_HIDE_AGENT_REASONING;
use codex_config::config_toml::DEFAULT_SHOW_RAW_AGENT_REASONING;
use codex_config::validate_openai_base_url;
use codex_exec_server::ExecutorFileSystem;
use codex_features::Feature;
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::config_types::Personality;
use codex_protocol::config_types::SERVICE_TIER_DEFAULT_REQUEST_VALUE;
use codex_protocol::config_types::ServiceTier;
use codex_protocol::config_types::WebSearchConfig;
use codex_protocol::models::ActivePermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::io::ErrorKind;
use std::sync::Arc;

use super::AGENTS_MD_MAX_BYTES;
use super::Config;
use super::ConfigOverrides;
use super::ManagedFeatures;
use super::PermissionProfileSnapshot;
use super::PermissionProfileState;
use super::Permissions;
use super::dedupe_absolute_paths;
use super::mcp::constrain_mcp_servers;
use super::multi_agent_v2::resolve_multi_agent_v2_config;
use super::otel;
use super::resolve_sqlite_home_env;
use crate::config::permission_admission::refuse_defined_profiles;
use crate::config::permission_selection::DefaultPermissions;
use crate::config::permission_selection::resolve_default_permissions;
use crate::config::active_project::locate_active_project;
use crate::config::approval_policy::decide_approval_policy;

fn apply_required_approval_policy(
    configured_value: AskForApproval,
    constrained_value: &mut ConstrainedWithSource<AskForApproval>,
    startup_warnings: &mut Vec<String>,
) -> std::io::Result<()> {
    if let Err(err) = constrained_value.set(configured_value) {
        let fallback_value = constrained_value.value();
        tracing::warn!(target: "codex_core::config",
            error = %err,
            ?fallback_value,
            requirement_source = ?constrained_value.source,
            "configured value is disallowed by requirements; falling back to required value for approval_policy"
        );
        let message = format!(
            "Configured value for `approval_policy` is disallowed by requirements; falling back to required value {fallback_value:?}. Details: {err}"
        );
        startup_warnings.push(message);

        constrained_value.set(fallback_value).map_err(|fallback_err| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "configured value for `approval_policy` is disallowed by requirements ({err}); fallback to a requirement-compliant value also failed ({fallback_err})"
                ),
            )
        })?;
    }

    Ok(())
}

/// Pure checks shared by config loading and pre-commit validation.
pub fn validate_runtime_settings(
    cfg: &ConfigToml,
) -> std::io::Result<(super::MultiAgentV2Config, Option<String>)> {
    refuse_defined_profiles(cfg.permissions.as_ref())?;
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
        } = config_layer_stack.requirements().clone();

        let mut startup_warnings = config_layer_stack
            .startup_warnings()
            .to_vec();

        let session_config_overrides = Arc::new(overrides.clone());
        // Destructure ConfigOverrides fully to ensure all overrides are applied.
        let ConfigOverrides {
            model,
            cwd,
            approval_policy: approval_policy_override,
            headless_approval_policy,
            default_permissions: default_permissions_override,
            service_tier: service_tier_override,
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

        let features = ManagedFeatures::from_config_toml(&cfg, feature_requirements)?;
        let (resolved_cwd, requested_additional_writable_roots, active_project) =
            locate_active_project(
                fs,
                &cfg,
                &config_layer_stack,
                ignore_project_config,
                cwd,
                additional_writable_roots,
            )
            .await?;
        let requirements_toml = config_layer_stack.requirements_toml();
        let (multi_agent_v2, openai_base_url) = validate_runtime_settings(&cfg)?;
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
        let (selection, explicit_permissions_trust_project) =
            if let Some(snapshot) = persisted_permission_profile.as_ref() {
                // A persisted policy is not a new grant of project trust.
                (snapshot.clone(), false)
            } else {
                let DefaultPermissions { profile_id, permission_profile, selected } =
                    resolve_default_permissions(
                        default_permissions_override.as_deref(),
                        cfg.default_permissions.as_deref(),
                        requirements_toml,
                        &mut startup_warnings,
                    )?;
                let trusts_project = selected
                    && default_permissions_override
                        .as_deref()
                        .or(cfg.default_permissions.as_deref())
                        .is_none_or(|requested| requested == profile_id);
                (
                    PermissionProfileSnapshot {
                        permission_profile,
                        active_permission_profile: Some(ActivePermissionProfile::new(profile_id)),
                    },
                    trusts_project,
                )
            };
        let permission_profile_state = PermissionProfileState::from_config_selection(
            selection,
            requirements_toml.allowed_permission_profiles.clone(),
        )?;
        let approval_policy = decide_approval_policy(
            &cfg,
            &constrained_approval_policy,
            approval_policy_override,
            headless_approval_policy,
            &active_project,
        );
        let web_search_config = resolve_web_search_config(&cfg);

        let base_instructions = base_instructions.or(cfg.instructions);

        let shell_environment_policy = cfg.shell_environment_policy.into();
        let allow_login_shell = cfg.allow_login_shell.unwrap_or(DEFAULT_ALLOW_LOGIN_SHELL);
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

        let sqlite_home = cfg
            .sqlite_home
            .as_ref()
            .map(AbsolutePathBuf::to_path_buf)
            .or_else(|| resolve_sqlite_home_env(&resolved_cwd))
            .unwrap_or_else(|| codex_home.to_path_buf());
        apply_required_approval_policy(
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
            model_auto_compact_token_limit_scope: cfg
                .model_auto_compact_token_limit_scope
                .unwrap_or(AutoCompactTokenLimitScope::BodyAfterPrefix),
            cwd: resolved_cwd,
            workspace_roots,
            startup_warnings,
            permissions: Permissions {
                approval_policy: constrained_approval_policy.value,
                permission_profile_state,
                allow_login_shell,
                shell_environment_policy,
            },
            explicit_permissions_trust_project,
            enforce_residency: enforce_residency.value,
            base_instructions,
            personality,
            developer_instructions,
            include_permissions_instructions,
            include_environment_context,

            mcp_servers,
            project_doc_max_bytes: cfg.project_doc_max_bytes.unwrap_or(AGENTS_MD_MAX_BYTES),
            completed_tool_history_projection: true,
            pressure_reasoning_retirement: true,
            codex_home,
            sqlite_home,
            config_layer_stack: Arc::new(config_layer_stack),
            session_config_overrides,
            persisted_permission_profile,
            bypass_hook_trust,

            hide_agent_reasoning: cfg
                .hide_agent_reasoning
                .unwrap_or(DEFAULT_HIDE_AGENT_REASONING),
            show_raw_agent_reasoning: show_raw_agent_reasoning
                .or(cfg.show_raw_agent_reasoning)
                .unwrap_or(DEFAULT_SHOW_RAW_AGENT_REASONING),
            model_reasoning_effort: cfg.model_reasoning_effort,
            model_reasoning_summary: cfg.model_reasoning_summary,
            model_verbosity: cfg.model_verbosity,
            chatgpt_base_url: canonicalize_chatgpt_base_url(
                cfg.chatgpt_base_url
                    .as_deref()
                    .unwrap_or(DEFAULT_CHATGPT_BASE_URL),
            ),
            openai_base_url,
            forced_chatgpt_workspace_id,
            web_search_config,
            multi_agent_v2,
            features,
            active_project,
            analytics_enabled: cfg.analytics.as_ref().and_then(|a| a.enabled),
            otel,
        };
        Ok(config)
        })
        .await
    }
}
