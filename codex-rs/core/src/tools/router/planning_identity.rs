//! Owns whether a planned router may be reused for a turn.

use std::sync::Arc;

use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use super::ToolRouter;

/// Retain the resolved inputs used by the canonical planner, not just the
/// requested model slug. Catalog refreshes can change either under equal config.
pub(super) struct ResolvedToolPlanningIdentity {
    config: Arc<crate::config::Config>,
    model_info: codex_protocol::openai_models::ModelInfo,
    available_models: Arc<Vec<codex_protocol::openai_models::ModelPreset>>,
}

impl ToolRouter {
    pub(crate) fn with_planning_context(mut self, turn: &TurnContext) -> Self {
        self.resolved_planning_identity = Some(ResolvedToolPlanningIdentity {
            config: Arc::clone(&turn.config),
            model_info: turn.model_info.clone(),
            available_models: Arc::clone(&turn.available_models),
        });
        self
    }

    pub(crate) fn matches_planning_context(&self, turn: &TurnContext) -> bool {
        self.resolved_planning_identity
            .as_ref()
            .is_some_and(|identity| {
                (Arc::ptr_eq(&identity.config, &turn.config)
                    || identity.config.as_ref() == turn.config.as_ref())
                    && identity.model_info == turn.model_info
                    && (Arc::ptr_eq(&identity.available_models, &turn.available_models)
                        || identity.available_models.as_ref() == turn.available_models.as_ref())
            })
    }

    /// Reuse the registered search handler only under its original discovery scope.
    pub(crate) fn matches_tool_search_context(&self, step_context: &StepContext) -> bool {
        self.tool_search_handler.as_ref().is_none_or(|handler| {
            handler.matches_cache_context(&super::super::spec_plan::tool_search_cache_context(
                step_context,
                &self.exposure_identity,
            ))
        })
    }
}
