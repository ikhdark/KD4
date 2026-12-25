//! Owns the list of prompt context categories.

use crate::stable_context::StableContextKind;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum PromptContextCategory {
    BaseSystem,
    ToolSchemas,
    DiscoveredToolSchemas,
    Repository,
    AgentRole,
    Plugins,
    PluginCatalog,
    AppDesktop,
    EnvironmentPermissions,
    TaskInput,
    History,
    /// Client-executed tool results returned to the model (command output,
    /// file bodies, MCP results). Their calls and other items stay `History`.
    ToolOutputs,
    OtherInjected,
}

impl PromptContextCategory {
    pub const ALL: [Self; 13] = [
        Self::BaseSystem,
        Self::ToolSchemas,
        Self::DiscoveredToolSchemas,
        Self::Repository,
        Self::AgentRole,
        Self::Plugins,
        Self::PluginCatalog,
        Self::AppDesktop,
        Self::EnvironmentPermissions,
        Self::TaskInput,
        Self::History,
        Self::ToolOutputs,
        Self::OtherInjected,
    ];

    pub const FIXED_PREFIX: [Self; 9] = [
        Self::BaseSystem,
        Self::ToolSchemas,
        Self::Repository,
        Self::AgentRole,
        Self::Plugins,
        Self::PluginCatalog,
        Self::AppDesktop,
        Self::EnvironmentPermissions,
        Self::OtherInjected,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BaseSystem => "base_system",
            Self::ToolSchemas => "tool_schemas",
            Self::DiscoveredToolSchemas => "discovered_tool_schemas",
            Self::Repository => "repository",
            Self::AgentRole => "agent_role",
            Self::Plugins => "plugins",
            Self::PluginCatalog => "plugin_catalog",
            Self::AppDesktop => "app_desktop",
            Self::EnvironmentPermissions => "environment_permissions",
            Self::TaskInput => "task_input",
            Self::History => "history",
            Self::ToolOutputs => "tool_outputs",
            Self::OtherInjected => "other_injected",
        }
    }

    /// Context deliberately selected by the harness for the current request.
    /// This is an operational proxy, not a claim about model attention.
    /// Catalogs, generic extension text, and merely available tool schemas are
    /// excluded; schemas selected by the model are accounted for after the
    /// response completes.
    pub const fn is_producer_selected_context(self) -> bool {
        matches!(
            self,
            Self::BaseSystem
                | Self::Repository
                | Self::AgentRole
                | Self::Plugins
                | Self::AppDesktop
                | Self::EnvironmentPermissions
                | Self::TaskInput
                | Self::History
                | Self::ToolOutputs
        )
    }
}

pub(super) fn category_for_stable_kind(kind: StableContextKind) -> PromptContextCategory {
    match kind {
        StableContextKind::BaseModel => PromptContextCategory::BaseSystem,
        StableContextKind::ToolSchemas => PromptContextCategory::ToolSchemas,
        StableContextKind::Repository | StableContextKind::RepositoryObservation => {
            PromptContextCategory::Repository
        }
        StableContextKind::DesktopApp | StableContextKind::AppContext => {
            PromptContextCategory::AppDesktop
        }
        StableContextKind::Plugins => PromptContextCategory::Plugins,
        StableContextKind::RecommendedPlugins => PromptContextCategory::PluginCatalog,
        StableContextKind::Environment | StableContextKind::EnvironmentPermissions => {
            PromptContextCategory::EnvironmentPermissions
        }
        StableContextKind::RootCoordinator
        | StableContextKind::MultiAgent
        | StableContextKind::MultiAgentUsageHint => PromptContextCategory::AgentRole,
        StableContextKind::RequestUserInput
        | StableContextKind::Wait
        | StableContextKind::TurnContribution
        | StableContextKind::DynamicHistory
        | StableContextKind::TaskState
        | StableContextKind::ModelSwitch
        | StableContextKind::Personality
        | StableContextKind::DeveloperInstructions => PromptContextCategory::OtherInjected,
    }
}
