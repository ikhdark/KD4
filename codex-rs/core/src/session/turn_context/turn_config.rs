//! Owns deriving a turn's Config from the session settings.

use codex_config::ConfigLayerStack;
use codex_protocol::validation::ValidationMode;

use crate::config::Permissions;
use crate::session::turn_context::*;

/// Only fields below are rewritten by [`Session::build_per_turn_config`].
/// Comparing this projection is sufficient to decide whether its clone still
/// represents the base config, without walking unrelated config maps and layer
/// data. The layer-stack identity guards the same projection when it is used to
/// reuse the prior turn's effective config after a config reload.
#[derive(PartialEq)]
struct TurnConfigProjection<'a> {
    /// Compared by identity.
    config_layer_stack: *const ConfigLayerStack,
    cwd: &'a AbsolutePathBuf,
    model: Option<&'a str>,
    workspace_roots: &'a [AbsolutePathBuf],
    permissions: &'a Permissions,
    model_reasoning_effort: &'a Option<ReasoningEffortConfig>,
    model_reasoning_summary: Option<ReasoningSummaryConfig>,
    service_tier: &'a Option<String>,
    validation_mode: ValidationMode,
    personality: Option<Personality>,
    features: &'a ManagedFeatures,
}

impl<'a> TurnConfigProjection<'a> {
    fn of_config(config: &'a Config) -> Self {
        Self {
            config_layer_stack: Arc::as_ptr(&config.config_layer_stack),
            cwd: &config.cwd,
            model: config.model.as_deref(),
            workspace_roots: &config.workspace_roots,
            permissions: &config.permissions,
            model_reasoning_effort: &config.model_reasoning_effort,
            model_reasoning_summary: config.model_reasoning_summary,
            service_tier: &config.service_tier,
            validation_mode: config.validation_mode,
            personality: config.personality,
            features: &config.features,
        }
    }

    /// What the settings make of `base`, which supplies the rest.
    fn of_settings(
        settings: &'a SessionConfiguration,
        base: &'a Config,
        cwd: &'a AbsolutePathBuf,
        permissions: &'a Permissions,
    ) -> Self {
        Self {
            config_layer_stack: Arc::as_ptr(&base.config_layer_stack),
            cwd,
            model: Some(settings.model.as_str()),
            workspace_roots: &settings.workspace_roots,
            permissions,
            model_reasoning_effort: &settings.model_reasoning_effort,
            model_reasoning_summary: settings.model_reasoning_summary,
            service_tier: &settings.service_tier,
            validation_mode: settings.validation_mode,
            personality: settings.personality,
            features: &base.features,
        }
    }

    /// `config` is a clone of the base this projection was made from.
    fn write_to(self, config: &mut Config) {
        let Self {
            // Both come from the base itself.
            config_layer_stack: _,
            features: _,
            cwd,
            model,
            workspace_roots,
            permissions,
            model_reasoning_effort,
            model_reasoning_summary,
            service_tier,
            validation_mode,
            personality,
        } = self;
        config.cwd = cwd.clone();
        config.model = model.map(str::to_owned);
        config.workspace_roots = workspace_roots.to_vec();
        config.permissions = permissions.clone();
        config.model_reasoning_effort = model_reasoning_effort.clone();
        config.model_reasoning_summary = model_reasoning_summary;
        config.service_tier = service_tier.clone();
        config.validation_mode = validation_mode;
        config.personality = personality;
    }
}

pub(super) fn same_turn_config_projection(left: &Config, right: &Config) -> bool {
    TurnConfigProjection::of_config(left) == TurnConfigProjection::of_config(right)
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
        let wanted = TurnConfigProjection::of_settings(
            session_configuration, &config, &cwd, &permissions,
        );
        if TurnConfigProjection::of_config(&config) == wanted {
            return Arc::clone(&config);
        }
        if let Some((_, previous)) = previous.filter(|(base, previous)| {
            std::sync::Weak::ptr_eq(base, &Arc::downgrade(&config))
                && TurnConfigProjection::of_config(previous) == wanted
        }) {
            return Arc::clone(previous);
        }
        let mut per_turn_config = (*config).clone();
        wanted.write_to(&mut per_turn_config);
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
