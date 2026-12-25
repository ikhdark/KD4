use super::ThreadRequestProcessor;
use super::request_phase_observation;
use codex_core::config::PermissionProfileSnapshot;
use codex_protocol::persisted_thread_settings::PersistedThreadSettings;
use codex_protocol::persisted_thread_settings::PersistedThreadSettingsOverrideMask;
use crate::request_processors::AbsolutePathBuf;
use crate::request_processors::Config;
use crate::request_processors::ConfigOverrides;
use crate::request_processors::HashMap;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::PathBuf;
use crate::request_processors::Result;
use crate::request_processors::StoredThread;
use crate::request_processors::config_errors::ConfigLoadResultExt;
use crate::request_processors::outcome::PhaseOutcome;
use crate::request_processors::outcome::finish_phase;

pub(super) fn persisted_settings_fallback(stored_thread: &StoredThread) -> PersistedThreadSettings {
    PersistedThreadSettings {
        model: stored_thread.model.clone(),
        approval_policy: Some(stored_thread.approval_mode),
        permission_profile: Some(stored_thread.permission_profile.clone()),
        cwd: AbsolutePathBuf::from_absolute_path(&stored_thread.cwd).ok(),
        reasoning_effort: stored_thread.reasoning_effort.clone().map(Some),
        ..Default::default()
    }
}

fn raw_override_contains(
    overrides: Option<&HashMap<String, serde_json::Value>>,
    cli_overrides: &[(String, codex_config::TomlValue)],
    key: &str,
) -> bool {
    let key = key.split('.').collect::<Vec<_>>();
    let matching_path = |candidate: &str| {
        codex_config::parse_override_key(candidate).ok().filter(|candidate| {
            candidate.iter().map(String::as_str).zip(&key)
                .all(|(candidate, key)| candidate == *key)
        })
    };
    overrides.into_iter().flat_map(|overrides| overrides.iter()).any(|(candidate, value)| {
        let Some(path) = matching_path(candidate) else { return false; };
        path.len() >= key.len()
            || key[path.len()..].iter().try_fold(value, |value, key| value.get(*key)).is_some()
    }) || cli_overrides.iter().any(|(candidate, value)| {
        let Some(path) = matching_path(candidate) else { return false; };
        path.len() >= key.len()
            || key[path.len()..].iter().try_fold(value, |value, key| value.get(*key)).is_some()
    })
}

fn persisted_settings_override_mask(
    request_overrides: Option<&HashMap<String, serde_json::Value>>,
    typesafe_overrides: &ConfigOverrides,
    cli_overrides: &[(String, codex_config::TomlValue)],
) -> PersistedThreadSettingsOverrideMask {
    // Startup -c values are explicit too. Replaying a saved backend or effort
    // must not override settings already selected by the current invocation.
    let has_override = |key| raw_override_contains(request_overrides, cli_overrides, key);
    let permission_override = typesafe_overrides.default_permissions.is_some()
        || has_override("default_permissions")
        || has_override("permissions");
    PersistedThreadSettingsOverrideMask {
        model: typesafe_overrides.model.is_some() || has_override("model"),
        service_tier: typesafe_overrides.service_tier.is_some() || has_override("service_tier"),
        developer_instructions: typesafe_overrides.developer_instructions.is_some()
            || has_override("developer_instructions"),
        approval_policy: typesafe_overrides.approval_policy.is_some()
            || has_override("approval_policy"),
        permission_profile: permission_override,
        active_permission_profile: permission_override,
        cwd: typesafe_overrides.cwd.is_some() || has_override("cwd"),
        workspace_roots: typesafe_overrides.workspace_roots.is_some()
            || has_override("workspace_roots"),
        profile_workspace_roots: permission_override,
        windows_sandbox_level: has_override("windows.sandbox") || has_override("windows"),
        reasoning_effort: has_override("model_reasoning_effort"),
        reasoning_summary: has_override("model_reasoning_summary"),
        personality: typesafe_overrides.personality.is_some() || has_override("personality"),
    }
}

/// Config loading validates approval requirements before reconstruction. Seed it
/// from saved state only when the current invocation did not override approval.
fn seed_persisted_approval_policy(
    typesafe_overrides: &mut ConfigOverrides,
    settings: &PersistedThreadSettings,
    explicit_overrides: &PersistedThreadSettingsOverrideMask,
) {
    if !explicit_overrides.approval_policy
        && let Some(approval_policy) = settings.approval_policy
    {
        typesafe_overrides.approval_policy = Some(approval_policy);
    }
}

/// Load config with the previously resolved policy unless the current
/// invocation selected permissions explicitly. The persisted name and its
/// policy were captured together; do not resolve the name against today's
/// config. Session reconstruction still applies the complete saved state.
fn persisted_permission_profile_for_config(
    settings: &PersistedThreadSettings,
    explicit_overrides: &PersistedThreadSettingsOverrideMask,
) -> Option<PermissionProfileSnapshot> {
    if explicit_overrides.permission_profile {
        return None;
    }
    let permission_profile = settings.permission_profile.clone()?;
    Some(match settings.active_permission_profile.clone().flatten() {
        Some(active_permission_profile) => {
            PermissionProfileSnapshot::active_with_profile_workspace_roots(
                permission_profile,
                active_permission_profile,
                settings.profile_workspace_roots.clone().unwrap_or_default(),
            )
        }
        None => PermissionProfileSnapshot::legacy(permission_profile),
    })
}

pub(super) struct ReconstructedConfig {
    pub(super) config: Config,
    /// The policy the config was loaded under; validate it before and after activation.
    pub(super) policy_generation: u64,
    pub(super) explicit_overrides: PersistedThreadSettingsOverrideMask,
}

impl ThreadRequestProcessor {
    /// Only a resume passes `diagnostic_operation`; a fork does not time this phase.
    pub(super) async fn load_reconstructed_config(
        &self,
        request_overrides: Option<HashMap<String, serde_json::Value>>,
        mut typesafe_overrides: ConfigOverrides,
        reduced_settings: &PersistedThreadSettings,
        history_cwd: Option<PathBuf>,
        diagnostic_operation: Option<&str>,
    ) -> Result<ReconstructedConfig, JSONRPCErrorError> {
        let explicit_overrides = persisted_settings_override_mask(
            request_overrides.as_ref(),
            &typesafe_overrides,
            &self.config_manager.current_cli_overrides(),
        );
        seed_persisted_approval_policy(
            &mut typesafe_overrides,
            reduced_settings,
            &explicit_overrides,
        );

        // Derive a Config using the same logic as new conversation, honoring overrides if provided.
        let config_phase = request_phase_observation(diagnostic_operation, "thread_resume_config_resolution");
        let policy_generation = self.config_manager.policy_generation();
        let config = self
            .config_manager
            .load_for_cwd_with_persisted_permissions(
                request_overrides,
                typesafe_overrides,
                history_cwd,
                persisted_permission_profile_for_config(reduced_settings, &explicit_overrides),
            )
            .await
            .map_config_load_error();
        finish_phase(config_phase, PhaseOutcome::Loaded.for_result(&config));
        let config = config?;
        Ok(ReconstructedConfig {
            config,
            policy_generation,
            explicit_overrides,
        })
    }
}
