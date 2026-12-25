//! Owns which deferred tools a turn has activated.

use super::TurnContext;
use super::super::*;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DeferredToolActivation {
    pub(crate) root_task_epoch: String,
    pub(crate) provenance: String,
    pub(crate) capability_revision: String,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct DeferredToolActivationState {
    pub(crate) model_visible_schemas: Option<Arc<crate::client_common::ToolSchemaArtifact>>,
    revision: u64,
    capability_revisions: Arc<HashMap<codex_tools::ToolName, String>>,
    activations: HashMap<codex_tools::ToolName, DeferredToolActivation>,
}

impl TurnContext {
    pub(crate) fn activate_deferred_tools(
        &self,
        tools: impl IntoIterator<Item = codex_tools::ToolName>,
    ) {
        let mut state = self
            .deferred_tool_activations
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut changed = false;
        for tool_name in tools {
            let Some(capability_revision) = state.capability_revisions.get(&tool_name).cloned()
            else {
                continue;
            };
            let activation = DeferredToolActivation {
                root_task_epoch: self.sub_id.clone(),
                provenance: tool_name.to_string(),
                capability_revision,
            };
            changed |= state.activations.get(&tool_name) != Some(&activation);
            state.activations.insert(tool_name, activation);
        }
        if changed {
            state.revision = state.revision.saturating_add(1);
        }
    }

    pub(crate) fn deferred_tool_is_activated(&self, tool_name: &codex_tools::ToolName) -> bool {
        let state = self
            .deferred_tool_activations
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(activation) = state.activations.get(tool_name) else {
            return false;
        };
        activation.root_task_epoch == self.sub_id
            && activation.provenance == tool_name.to_string()
            && state.capability_revisions.get(tool_name) == Some(&activation.capability_revision)
    }

    pub(crate) fn deferred_tool_activation_revision(&self) -> u64 {
        self.deferred_tool_activations
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .revision
    }

    pub(crate) fn deferred_tool_activation_snapshot(
        &self,
    ) -> (u64, HashSet<codex_tools::ToolName>) {
        let state = self
            .deferred_tool_activations
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let activated = state
            .activations
            .iter()
            .filter(|(tool_name, activation)| {
                activation.root_task_epoch == self.sub_id
                    && activation.provenance == tool_name.to_string()
                    && state.capability_revisions.get(*tool_name)
                        == Some(&activation.capability_revision)
            })
            .map(|(tool_name, _)| tool_name)
            .cloned()
            .collect();
        (state.revision, activated)
    }

    pub(crate) fn refresh_deferred_tool_capabilities(
        &self,
        capability_revisions: Arc<HashMap<codex_tools::ToolName, String>>,
    ) {
        let mut state = self
            .deferred_tool_activations
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let capability_changed =
            state.capability_revisions.as_ref() != capability_revisions.as_ref();
        state.capability_revisions = capability_revisions;
        let current_epoch = self.sub_id.as_str();
        let current_revisions = Arc::clone(&state.capability_revisions);
        let before = state.activations.len();
        // Only a changed revision is stale. A capability absent from this
        // registry (for example a timed-out MCP capture) stays dormant: the
        // snapshot and activation checks above never advertise an absent tool,
        // and the same revision becomes visible again once it is re-registered.
        state.activations.retain(|tool_name, activation| {
            activation.root_task_epoch == current_epoch
                && activation.provenance == tool_name.to_string()
                && current_revisions
                    .get(tool_name)
                    .is_none_or(|revision| revision == &activation.capability_revision)
        });
        if capability_changed || state.activations.len() != before {
            state.revision = state.revision.saturating_add(1);
        }
    }
}
