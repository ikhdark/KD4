//! Owns the list of stable context slots with their fixed properties.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum StableContextKind {
    BaseModel,
    Repository,
    DesktopApp,
    AppContext,
    Plugins,
    RecommendedPlugins,
    Environment,
    EnvironmentPermissions,
    ModelSwitch,
    Personality,
    DeveloperInstructions,
    RootCoordinator,
    MultiAgent,
    MultiAgentUsageHint,
    ToolSchemas,
    RequestUserInput,
    Wait,
    TurnContribution,
    DynamicHistory,
    TaskState,
    RepositoryObservation,
}

impl StableContextKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BaseModel => "base_model",
            Self::Repository => "repository",
            Self::DesktopApp => "desktop_app",
            Self::AppContext => "app_context",
            Self::Plugins => "plugins",
            Self::RecommendedPlugins => "recommended_plugins",
            Self::Environment => "environment",
            Self::EnvironmentPermissions => "environment_permissions",
            Self::ModelSwitch => "model_switch",
            Self::Personality => "personality",
            Self::DeveloperInstructions => "developer_instructions",
            Self::RootCoordinator => "root_coordinator",
            Self::MultiAgent => "multi_agent",
            Self::MultiAgentUsageHint => "multi_agent_usage_hint",
            Self::ToolSchemas => "tool_schemas",
            Self::RequestUserInput => "request_user_input",
            Self::Wait => "wait",
            Self::TurnContribution => "turn_contribution",
            Self::DynamicHistory => "dynamic_history",
            Self::TaskState => "task_state",
            Self::RepositoryObservation => "repository_observation",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum StableContextSlot {
    TurnContribution(usize),
    Repository,
    Apps,
    AppContext,
    Plugins,
    RecommendedPlugins,
    Environment,
    EnvironmentTime,
    Subagents,
    Permissions,
    ModelSwitch,
    Personality,
    DeveloperInstructions,
    MultiAgent,
    MultiAgentUsageHint,
    RootCoordinator,
    TaskState,
    RepositoryObservation,
}

impl StableContextSlot {
    pub(super) fn kind(self) -> StableContextKind {
        match self {
            Self::TurnContribution(_) => StableContextKind::TurnContribution,
            Self::Repository => StableContextKind::Repository,
            Self::Apps => StableContextKind::DesktopApp,
            Self::AppContext => StableContextKind::AppContext,
            Self::Plugins => StableContextKind::Plugins,
            Self::RecommendedPlugins => StableContextKind::RecommendedPlugins,
            Self::Environment | Self::EnvironmentTime | Self::Subagents => {
                StableContextKind::Environment
            }
            Self::Permissions => StableContextKind::EnvironmentPermissions,
            Self::ModelSwitch => StableContextKind::ModelSwitch,
            Self::Personality => StableContextKind::Personality,
            Self::DeveloperInstructions => StableContextKind::DeveloperInstructions,
            Self::MultiAgent => StableContextKind::MultiAgent,
            Self::MultiAgentUsageHint => StableContextKind::MultiAgentUsageHint,
            Self::RootCoordinator => StableContextKind::RootCoordinator,
            Self::TaskState => StableContextKind::TaskState,
            Self::RepositoryObservation => StableContextKind::RepositoryObservation,
        }
    }

    pub(super) fn semantic_key(self) -> std::borrow::Cow<'static, str> {
        match self {
            Self::TurnContribution(index) => format!("turn_contribution:{index}").into(),
            Self::Apps => "apps".into(),
            Self::EnvironmentTime => "environment_time".into(),
            Self::Subagents => "subagents".into(),
            Self::Repository
            | Self::AppContext
            | Self::Plugins
            | Self::RecommendedPlugins
            | Self::Environment
            | Self::Permissions
            | Self::ModelSwitch
            | Self::Personality
            | Self::DeveloperInstructions
            | Self::MultiAgent
            | Self::MultiAgentUsageHint
            | Self::RootCoordinator
            | Self::TaskState
            | Self::RepositoryObservation => self.kind().as_str().into(),
        }
    }

    /// Canonical ordering for the reusable model-visible prefix. Keep this
    /// independent from producer registration order so concurrent contributors
    /// and reconstructed histories yield the same prompt layout.
    pub(super) fn canonical_order(self) -> u8 {
        match self {
            Self::TurnContribution(_) => 22,
            Self::Repository => 0,
            Self::DeveloperInstructions => 1,
            Self::RootCoordinator => 3,
            Self::MultiAgent => 4,
            Self::MultiAgentUsageHint => 5,
            Self::Permissions => 8,
            Self::Apps => 14,
            Self::Plugins => 15,
            Self::Personality => 16,
            Self::AppContext => 18,
            Self::ModelSwitch => 19,
            Self::Environment => 20,
            Self::RecommendedPlugins => 21,
            Self::Subagents => 23,
            Self::TaskState => 24,
            Self::RepositoryObservation => 25,
            Self::EnvironmentTime => 26,
        }
    }

    /// Turn-scoped manifests and runtime observations remain attached to the
    /// turn that introduced them. This preserves an unchanged request prefix
    /// across turns while a replacement still appears immediately before its
    /// corresponding user input.
    pub(super) fn is_volatile(self) -> bool {
        self.keeps_only_latest_value() || matches!(
            self,
            Self::TaskState
                | Self::RepositoryObservation
                | Self::RecommendedPlugins
        )
    }

    /// Volatile slots whose sampling projection keeps only the latest value,
    /// with no turn or order gate and no snapshot history. An identical
    /// earlier occurrence already carries that value.
    pub(super) fn keeps_only_latest_value(self) -> bool {
        matches!(
            self,
            Self::AppContext
                | Self::ModelSwitch
                | Self::Environment
                | Self::EnvironmentTime
                | Self::Subagents
        )
    }
}
