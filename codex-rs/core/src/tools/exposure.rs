use serde::Serialize;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AgentSurfaceStage {
    Prohibited,
    SpawnOnly,
    Lifecycle,
    TypedAdministration,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GoalSurfaceState {
    Disabled,
    Inactive,
    Active,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct DirectMcpToolEntrypoint {
    pub(crate) server_name: String,
    pub(crate) tool_name: String,
}

/// Coarse inputs that can change which schemas are model-visible.
///
/// Runtime authorization and fine-grained subsystem state deliberately do not belong here.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct ToolExposureIdentity {
    pub(crate) selected_skill_direct_mcp_entrypoints: Vec<DirectMcpToolEntrypoint>,
    pub(crate) agent_surface_stage: AgentSurfaceStage,
    pub(crate) goal_surface_state: GoalSurfaceState,
    pub(crate) extension_tool_surface_revision: u64,
    pub(crate) mcp_tool_catalog_revision: u64,
    pub(crate) mcp_resources_available: bool,
    pub(crate) tool_search_available: bool,
    pub(crate) request_user_input_eligible: bool,
    pub(crate) environment_starting: bool,
    pub(crate) environment_ready: bool,
    /// `spec_plan::shell_approval_surface`: the approval policy decides which
    /// approval parameters the shell tools advertise.
    pub(crate) shell_approval_surface: bool,
    /// False narrows only the advertisement of apply_patch for an unbound or
    /// read-only (empty write scope) worker; authorization is unchanged.
    pub(crate) worker_patch_exposed: bool,
    pub(crate) scoped_read_only_assignment: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DynamicToolExposureIdentity {
    pub(crate) agent_surface_stage: AgentSurfaceStage,
    pub(crate) extension_tool_surface_revision: u64,
    pub(crate) mcp_tool_catalog_revision: u64,
    pub(crate) mcp_resources_available: bool,
    pub(crate) request_user_input_eligible: bool,
    pub(crate) environment_starting: bool,
    pub(crate) environment_ready: bool,
    pub(crate) shell_approval_surface: bool,
    pub(crate) worker_patch_exposed: bool,
    pub(crate) scoped_read_only_assignment: bool,
}

impl ToolExposureIdentity {
    pub(crate) fn dynamic_identity(&self) -> DynamicToolExposureIdentity {
        DynamicToolExposureIdentity {
            agent_surface_stage: self.agent_surface_stage,
            extension_tool_surface_revision: self.extension_tool_surface_revision,
            mcp_tool_catalog_revision: self.mcp_tool_catalog_revision,
            mcp_resources_available: self.mcp_resources_available,
            request_user_input_eligible: self.request_user_input_eligible,
            environment_starting: self.environment_starting,
            environment_ready: self.environment_ready,
            shell_approval_surface: self.shell_approval_surface,
            worker_patch_exposed: self.worker_patch_exposed,
            scoped_read_only_assignment: self.scoped_read_only_assignment,
        }
    }
}

impl Default for ToolExposureIdentity {
    fn default() -> Self {
        // Callers without session state retain the historical surface.
        Self {
            selected_skill_direct_mcp_entrypoints: Vec::new(),
            agent_surface_stage: AgentSurfaceStage::TypedAdministration,
            goal_surface_state: GoalSurfaceState::Active,
            extension_tool_surface_revision: 0,
            mcp_tool_catalog_revision: 0,
            mcp_resources_available: true,
            tool_search_available: false,
            request_user_input_eligible: true,
            environment_starting: false,
            environment_ready: true,
            shell_approval_surface: false,
            worker_patch_exposed: true,
            scoped_read_only_assignment: false,
        }
    }
}

