//! Owns deriving a turn's Config from the session settings.

use crate::session::turn_context::*;

/// Only fields below are rewritten by [`Session::build_per_turn_config`].
/// Comparing this projection is sufficient to decide whether its clone still
/// represents the base config, without walking unrelated config maps and layer
/// data. The layer-stack identity guards the same projection when it is used to
/// reuse the prior turn's effective config after a config reload.
pub(super) fn same_turn_config_projection(left: &Config, right: &Config) -> bool {
    Arc::ptr_eq(&left.config_layer_stack, &right.config_layer_stack)
        && left.cwd == right.cwd
        && left.model == right.model
        && left.workspace_roots == right.workspace_roots
        && left.permissions == right.permissions
        && left.model_reasoning_effort == right.model_reasoning_effort
        && left.model_reasoning_summary == right.model_reasoning_summary
        && left.service_tier == right.service_tier
        && left.validation_mode == right.validation_mode
        && left.personality == right.personality
        && left.features == right.features
}

impl Session {
    /// Don't expand the number of mutated arguments on config. We are in the process of getting rid of it.
    pub(crate) fn build_per_turn_config(
        session_configuration: &SessionConfiguration,
        cwd: AbsolutePathBuf,
    ) -> Arc<Config> {
        Self::build_per_turn_config_with_reuse(session_configuration, cwd, None)
    }

    pub(super) fn build_per_turn_config_with_reuse(
        session_configuration: &SessionConfiguration,
        cwd: AbsolutePathBuf,
        previous: Option<&(std::sync::Weak<Config>, Arc<Config>)>,
    ) -> Arc<Config> {
        let config = session_configuration.original_config_do_not_use.clone();
        let mut permissions = config.permissions.clone();
        permissions.set_workspace_roots(session_configuration.workspace_roots.clone());
        session_configuration.apply_permission_profile_to_permissions(&mut permissions);
        // Startup already resolved the search preference against managed requirements.
        let matches_projection = |candidate: &Config| {
            Arc::ptr_eq(&candidate.config_layer_stack, &config.config_layer_stack)
                && candidate.cwd == cwd
                && candidate.model.as_deref() == Some(session_configuration.model.as_str())
                && candidate.workspace_roots == session_configuration.workspace_roots
                && candidate.permissions == permissions
                && candidate.model_reasoning_effort == session_configuration.model_reasoning_effort.clone()
                && candidate.model_reasoning_summary == session_configuration.model_reasoning_summary
                && candidate.service_tier == session_configuration.service_tier
                && candidate.validation_mode == session_configuration.validation_mode
                && candidate.personality == session_configuration.personality
                && candidate.features == config.features
        };
        if matches_projection(&config) {
            return config;
        }
        if let Some((_, previous)) = previous.filter(|(base, previous)| {
            std::sync::Weak::ptr_eq(base, &Arc::downgrade(&config)) && matches_projection(previous)
        }) {
            return Arc::clone(previous);
        }
        let mut per_turn_config = (*config).clone();
        per_turn_config.cwd = cwd;
        per_turn_config.model = Some(session_configuration.model.clone());
        per_turn_config.workspace_roots = session_configuration.workspace_roots.clone();
        per_turn_config.permissions = permissions;
        per_turn_config.model_reasoning_effort = session_configuration.model_reasoning_effort.clone();
        per_turn_config.model_reasoning_summary = session_configuration.model_reasoning_summary;
        per_turn_config.service_tier = session_configuration.service_tier.clone();
        per_turn_config.validation_mode = session_configuration.validation_mode;
        per_turn_config.personality = session_configuration.personality;
        Arc::new(per_turn_config)
    }

    pub(crate) fn build_effective_session_config(
        session_configuration: &SessionConfiguration,
    ) -> Config {
        let mut config = (*Self::build_per_turn_config(
            session_configuration,
            session_configuration.cwd().clone(),
        ))
        .clone();
        config.permissions.approval_policy = session_configuration.approval_policy.clone();
        config.workspace_roots = session_configuration.workspace_roots.clone();
        config
            .permissions
            .set_workspace_roots(session_configuration.workspace_roots.clone());
        config
    }
}
