//! Applying a thread's saved settings to a new runtime.

use super::*;
use crate::config::PermissionProfileSnapshot;
use crate::session::session::SessionConfiguration;
use codex_protocol::persisted_thread_settings::reduce_persisted_thread_settings;

impl ThreadSettingsReconstruction {
    /// Applies what the selected prefix saved, except settings the caller chose.
    pub(super) async fn apply_to(
        self,
        mut config: Config,
        history: &InitialHistory,
        models_manager: &SharedModelsManager,
    ) -> CodexResult<Config> {
        let mut settings = self.precomputed.unwrap_or_else(|| {
            reduce_persisted_thread_settings(history.get_rollout_items(), self.fallback)
        });
        let mask = self.explicit_overrides;
        if !mask.reasoning_effort {
            // An absent saved effort falls back to config, unlike a saved clear.
            // In that case compare the target with the config's original model,
            // not the previous thread model (which may already be the target).
            let inherited = match &settings.reasoning_effort {
                Some(Some(effort)) if mask.model && settings.model != config.model => {
                    config.model.as_deref().map(|model| (model, effort))
                }
                Some(_) => None,
                None => {
                    let model = if mask.model {
                        config.model.as_deref()
                    } else {
                        settings.model.as_deref().or(config.model.as_deref())
                    };
                    model.zip(config.model_reasoning_effort.as_ref())
                        .filter(|(model, _)| config.inherits_reasoning_effort_for_model(model))
                }
            };
            if let Some((model, effort)) = inherited {
                // Preserve a clear so projection cannot revive an incompatible config default.
                settings.reasoning_effort = Some(SessionConfiguration::inherited_effort_for_model(
                    models_manager, &config, model, effort,
                ).await?);
            }
        }
        if mask.cwd
            && !mask.workspace_roots
            && let Some(cwd) = &settings.cwd
            && let Some(roots) = &mut settings.workspace_roots
        {
            SessionConfiguration::retarget_workspace_roots(roots, cwd, &config.cwd);
        }
        settings.remove_explicit_overrides(&mask);
        tokio::task::spawn_blocking(move || {
            apply_reconstructed_settings_to_config(&mut config, &settings)?;
            Ok(config)
        })
        .await
        .map_err(|error| {
            CodexErr::Fatal(format!("thread settings projection worker failed: {error}"))
        })?
    }
}

pub(super) fn invalid_reconstructed_setting(error: impl std::fmt::Display) -> CodexErr {
    CodexErr::InvalidRequest(format!(
        "persisted thread settings are no longer allowed by the active configuration: {error}"
    ))
}

fn apply_reconstructed_settings_to_config(
    config: &mut Config,
    settings: &PersistedThreadSettings,
) -> CodexResult<()> {
    if let Some(model) = settings.model.as_ref() {
        config.model = Some(model.clone());
    }
    if let Some(service_tier) = settings.service_tier.as_ref() {
        config.service_tier = service_tier.clone();
    }
    if let Some(developer_instructions) = settings.developer_instructions.as_ref() {
        config.developer_instructions = developer_instructions.clone();
    }
    if let Some(reasoning_effort) = settings.reasoning_effort.as_ref() {
        config.model_reasoning_effort = reasoning_effort.clone();
    }
    if let Some(reasoning_summary) = settings.reasoning_summary {
        config.model_reasoning_summary = reasoning_summary;
    }
    if let Some(personality) = settings.personality {
        config.personality = personality;
    }

    let previous_cwd = config.cwd.clone();
    if let Some(cwd) = settings.cwd.as_ref() {
        config.cwd = cwd.clone();
    }

    let workspace_roots = if let Some(workspace_roots) = settings.workspace_roots.as_ref() {
        Some(workspace_roots.clone())
    } else if config.cwd != previous_cwd && config.workspace_roots.contains(&previous_cwd) {
        let mut roots = config.workspace_roots.clone();
        SessionConfiguration::retarget_workspace_roots(&mut roots, &previous_cwd, &config.cwd);
        Some(roots)
    } else {
        None
    };
    if let Some(workspace_roots) = workspace_roots {
        config.workspace_roots = workspace_roots;
    }

    if let Some(approval_policy) = settings.approval_policy {
        config
            .permissions
            .approval_policy
            .set(approval_policy)
            .map_err(invalid_reconstructed_setting)?;
    }

    if let Some(permission_profile) = settings.permission_profile.as_ref() {
        // A record without a profile name is not evidence that this process's
        // active profile belonged to the thread. Apply the profile without a name.
        let snapshot = PermissionProfileSnapshot {
            permission_profile: permission_profile.clone(),
            active_permission_profile: settings.active_permission_profile.clone().flatten(),
        };
        config
            .permissions
            .set_permission_profile_snapshot(snapshot)
            .map_err(invalid_reconstructed_setting)?;
    }

    Ok(())
}
