//! Accepting, previewing and publishing changes to a session's settings.

mod runtime_refresh;

use super::*;
use codex_protocol::protocol::ThreadSettingsAppliedEvent;
use codex_protocol::protocol::ThreadSettingsSnapshot;
use std::fmt::Debug;
use tracing::warn;

const CONFIGURATION_UPDATE_GATE_OPEN: &str = "configuration update semaphore is never closed";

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
                unreachable!("{CONFIGURATION_UPDATE_GATE_OPEN}");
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

    /// The effort a turn with these settings uses, which is the default of the model when none
    /// is configured. The configured one when the model catalog is not at hand.
    pub(crate) async fn selected_reasoning_effort(
        &self,
        settings: &ThreadConfigSnapshot,
    ) -> Option<ReasoningEffortConfig> {
        let configured = settings.reasoning_effort.as_ref();
        match self.services.models_manager.installed_model_info(&settings.model).await {
            Some(info) => SessionConfiguration::selected_effort(&info, configured),
            None => configured.cloned(),
        }
    }

    pub(crate) async fn user_instructions(&self) -> Option<codex_extension_api::UserInstructions> {
        self.services.agents_md_manager.user_instructions()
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

}

#[derive(Debug, thiserror::Error)]
pub enum ThreadSettingsUpdateError {
    #[error("invalid thread settings override: {0}")]
    Invalid(#[from] codex_config::ConstraintError),
    #[error("failed to persist thread settings override: {0}")]
    Persistence(#[from] std::io::Error),
}
