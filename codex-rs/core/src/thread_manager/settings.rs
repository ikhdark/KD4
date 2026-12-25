//! Applying a thread's saved settings to a new runtime.

use super::*;
use crate::session::session::SessionConfiguration;
use codex_config::types::WindowsSandboxModeToml;
use codex_protocol::config_types::WindowsSandboxLevel;
use codex_protocol::persisted_thread_settings::reduce_persisted_thread_settings;
use crate::session::session::SessionSettingsUpdate;

impl ThreadSettingsReconstruction {
    /// Apply the selected prefix once, retaining the same masked settings for
    /// runtime-only restoration and the fork's authoritative snapshot.
    pub(super) async fn apply_to(
        self,
        mut config: Config,
        history: &InitialHistory,
        models_manager: &SharedModelsManager,
    ) -> CodexResult<(Config, PersistedThreadSettings)> {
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
            Ok((config, settings))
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
        config.workspace_roots = workspace_roots.clone();
        config.permissions.set_workspace_roots(workspace_roots);
    }

    if let Some(approval_policy) = settings.approval_policy {
        config
            .permissions
            .approval_policy
            .set(approval_policy)
            .map_err(invalid_reconstructed_setting)?;
    }

    if let Some(permission_profile) = settings.permission_profile.as_ref() {
        // Missing provenance in an older snapshot is not evidence that the
        // current process's active profile or profile roots belonged to the
        // historical thread. Apply such records as legacy permission state.
        let snapshot = SessionConfiguration::permission_profile_snapshot(
            permission_profile.clone(),
            settings.active_permission_profile.clone().flatten(),
            settings.profile_workspace_roots.clone(),
        );
        config
            .permissions
            .set_permission_profile_from_session_snapshot(snapshot)
            .map_err(invalid_reconstructed_setting)?;
    }

    if let Some(windows_sandbox_level) = settings.windows_sandbox_level {
        let windows_sandbox_mode = match windows_sandbox_level {
            WindowsSandboxLevel::Disabled => None,
            WindowsSandboxLevel::RestrictedToken => Some(WindowsSandboxModeToml::Unelevated),
            WindowsSandboxLevel::Elevated => Some(WindowsSandboxModeToml::Elevated),
        };
        config
            .config_layer_stack
            .requirements()
            .windows_sandbox_mode
            .can_set(&windows_sandbox_mode)
            .map_err(invalid_reconstructed_setting)?;
    }

    Ok(())
}

impl ThreadManagerState {
    pub(in crate::thread_manager) async fn restore_reconstructed_runtime_settings(
        &self,
        new_thread: &NewThread,
        settings: &PersistedThreadSettings,
        persist_snapshot: bool,
    ) -> CodexResult<()> {
        if settings.windows_sandbox_level.is_some() {
            new_thread
                .thread
                .codex
                .session
                .update_settings(SessionSettingsUpdate {
                    windows_sandbox_level: settings.windows_sandbox_level,
                    ..Default::default()
                })
                .await
                .map_err(invalid_reconstructed_setting)?;
        }
        if persist_snapshot {
            new_thread
                .thread
                .codex
                .session
                .persist_thread_settings_snapshot()
                .await?;
        }
        Ok(())
    }
}
