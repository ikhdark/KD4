//! The effective Config value and its projections for other subsystems.

use codex_config::ConfigLayerStack;
use codex_config::ResidencyRequirement;
use codex_config::config_toml::DEFAULT_PROJECT_DOC_MAX_BYTES;
use codex_config::config_toml::ProjectConfig;
use codex_config::types::McpServerConfig;
use codex_core_plugins::PluginsConfigInput;
use codex_login::AuthManagerConfig;
use codex_models_manager::ModelsManagerConfig;
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::config_types::Personality;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::config_types::Verbosity;
use codex_protocol::config_types::WebSearchConfig;
use codex_protocol::openai_models::ReasoningEffort;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

mod loading;
mod managed_features;
mod mcp;
mod multi_agent_v2;
mod otel;
mod permission_profile_catalog;
mod permissions;
mod resolution;
pub use resolution::validate_runtime_settings;
mod permission_profile_state;
mod runtime_permissions;
mod sqlite_home;
mod session_rebuild;
mod permission_selection;
pub use permission_selection::validate_default_permissions;
mod permission_admission;
mod approval_policy;
mod active_project;
pub use codex_config::ConfigLoadOptions;
pub use codex_config::Constrained;
pub use codex_config::ConstraintError;
pub use codex_config::ConstraintResult;
pub use codex_config::LoaderOverrides;
pub use loading::ConfigBuilder;
pub use loading::ConfigOverrides;
pub use loading::deserialize_config_toml_with_base;
pub use loading::load_bootstrap_config_toml;
pub use managed_features::ManagedFeatures;
pub use managed_features::resolve_configured_features;
pub use managed_features::validate_feature_requirements_for_config_toml;
pub use multi_agent_v2::MultiAgentV2Config;
pub use permission_profile_catalog::PermissionProfileCatalogEntry;
pub use permission_profile_catalog::permission_profile_catalog;
pub use permission_profile_state::PermissionProfileSnapshot;
pub use permission_profile_state::PermissionProfileState;
pub use runtime_permissions::Permissions;

/// Maximum number of source bytes retained across project documentation files.
/// Model-visible separators, provenance labels, and notices receive a separate
/// fixed 4 KiB allowance, so the rendered project-doc payload is bounded by
/// this source budget plus 4 KiB.
///
/// Any truncated document retained in the model-visible output must include an
/// explicit notice containing the source path, original byte count, retained
/// byte count, and omitted byte count. Once individual notices cannot fit the
/// rendered allowance, a compact aggregate notice reports the remaining
/// omitted documents and bytes.
/// When multiple instruction files apply, preserve the complete nearest-scope
/// instructions before allocating remaining capacity to broader scopes.
pub const AGENTS_MD_MAX_BYTES: usize = DEFAULT_PROJECT_DOC_MAX_BYTES; // 32 KiB

pub use codex_config::CONFIG_TOML_FILE;
use sqlite_home::resolve_sqlite_home_env;

/// Application configuration loaded from disk and merged with overrides.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// Provenance for how this [`Config`] was derived (merged layers + enforced
    /// requirements).
    pub config_layer_stack: Arc<ConfigLayerStack>,

    /// Explicit session inputs to reapply over refreshed layers, not a snapshot of resolved values.
    session_config_overrides: Arc<ConfigOverrides>,
    /// Trusted persisted session state, kept separate from user-selectable overrides.
    persisted_permission_profile: Option<PermissionProfileSnapshot>,

    /// Warnings collected during config load that should be shown on startup.
    pub startup_warnings: Vec<String>,

    /// Optional override of model selection.
    pub model: Option<String>,

    /// Requested service tier id preference for new turns. Feature and model
    /// capability gates are applied at turn/request time, with rejection warnings.
    /// `default` means the user explicitly selected standard routing.
    pub service_tier: Option<String>,

    /// Controls whether the model's auto-compaction limit applies to the full
    /// active context or only tokens after the carried compaction-window prefix.
    pub model_auto_compact_token_limit_scope: AutoCompactTokenLimitScope,

    /// Optionally specify the personality of the model
    pub personality: Option<Personality>,

    /// Effective permission configuration for shell tool execution.
    pub permissions: Permissions,

    /// Original explicit permission selection's project-trust intent. Full
    /// access is unconditional and must not itself opt an implicit/read-only
    /// request into trusting project-local configuration.
    pub explicit_permissions_trust_project: bool,

    /// enforce_residency means web traffic cannot be routed outside of a
    /// particular geography. HTTP clients should direct their requests
    /// using backend-specific headers or URLs to enforce this.
    pub enforce_residency: Constrained<Option<ResidencyRequirement>>,

    /// When `true`, `AgentReasoning` events emitted by the backend will be
    /// suppressed from the frontend output. This can reduce visual noise when
    /// users are only interested in the final agent responses.
    pub hide_agent_reasoning: bool,

    /// When set to `true`, `AgentReasoningRawContentEvent` events will be shown in the UI/output.
    /// Defaults to `true`.
    pub show_raw_agent_reasoning: bool,

    /// Base instructions override.
    pub base_instructions: Option<String>,

    /// Developer instructions override injected as a separate message.
    pub developer_instructions: Option<String>,

    /// Whether to inject the `<permissions instructions>` developer block.
    pub include_permissions_instructions: bool,



    /// Whether to inject the `<environment_context>` user block.
    pub include_environment_context: bool,

    /// The absolute directory that should be treated as the current working
    /// directory for the session. All relative paths inside the business-logic
    /// layer are resolved against this path.
    pub cwd: AbsolutePathBuf,

    /// Absolute runtime workspace roots for the session.
    pub workspace_roots: Vec<AbsolutePathBuf>,


    /// Definition for MCP servers that Codex can reach out to for tool calls.
    pub mcp_servers: Constrained<HashMap<String, McpServerConfig>>,

    /// Maximum combined source bytes to retain from AGENTS.md project docs.
    /// Generated provenance and truncation notices do not consume this budget.
    pub project_doc_max_bytes: usize,

    /// Project consumed completed textual tool outputs into retrievable receipts
    /// for manually managed history. Canonical rollout items are never changed.
    pub completed_tool_history_projection: bool,

    /// A context-pressure retirement also leaves reasoning older than
    /// its kept generations out of sampling requests. Stored history is
    /// unchanged. The runtime policy always enables this behavior.
    pub pressure_reasoning_retirement: bool,

    /// Directory containing all Codex state (defaults to `~/.codex` but can be
    /// overridden by the `CODEX_HOME` environment variable).
    pub codex_home: AbsolutePathBuf,

    /// Directory where Codex stores the SQLite state DB.
    pub sqlite_home: PathBuf,

    /// Whether enabled hooks should run without requiring persisted hook trust for this session.
    ///
    /// This is a runtime-only knob populated from invocation overrides, not from config files.
    pub bypass_hook_trust: bool,

    /// Value to use for `reasoning.effort` when making a request using the
    /// Responses API.
    pub model_reasoning_effort: Option<ReasoningEffort>,

    /// Optional value to use for `reasoning.summary` when making a request
    /// using the Responses API. When unset, the model catalog default is used.
    pub model_reasoning_summary: Option<ReasoningSummary>,

    /// Optional verbosity control for GPT-5 models (Responses API `text.verbosity`).
    pub model_verbosity: Option<Verbosity>,

    /// Base URL for ChatGPT backend services other than model inference.
    pub chatgpt_base_url: String,

    /// Validated loopback endpoint that serves the Codex Responses contract in
    /// place of ChatGPT, if configured.
    pub openai_base_url: Option<String>,

    /// When set, restricts ChatGPT login to one or more workspace identifiers.
    pub forced_chatgpt_workspace_id: Option<Vec<String>>,

    /// Additional parameters for the standalone web search tool.
    pub web_search_config: Option<WebSearchConfig>,

    /// Settings specific to the task-path-based multi-agent tool surface.
    pub multi_agent_v2: MultiAgentV2Config,

    /// Centralized feature flags; source of truth for feature gating.
    pub features: ManagedFeatures,

    /// The currently active project config, resolved by checking if cwd:
    /// is (1) part of a git repo, (2) a git worktree, or (3) just using the cwd
    pub active_project: ProjectConfig,

    /// When `false`, disables analytics across Codex product surfaces in this machine.
    /// Voluntarily left as Optional because the default value might depend on the client.
    pub analytics_enabled: Option<bool>,

    /// OTEL configuration (exporter type, endpoint, headers, etc.).
    pub otel: codex_config::types::OtelConfig,
}

impl AuthManagerConfig for Config {
    fn codex_home(&self) -> PathBuf {
        self.codex_home.to_path_buf()
    }

    fn forced_chatgpt_workspace_id(&self) -> Option<Vec<String>> {
        self.forced_chatgpt_workspace_id.clone()
    }

    fn allow_chatgpt_login(&self) -> bool {
        self.config_layer_stack
            .requirements()
            .allow_chatgpt_login
            .as_ref()
            .is_none_or(|requirement| requirement.value)
    }

    fn openai_base_url(&self) -> Option<String> {
        self.openai_base_url.clone()
    }
}

impl Config {
    /// Directory where Codex writes log files.
    pub fn log_dir(&self) -> AbsolutePathBuf {
        self.codex_home.join("log")
    }

    pub fn effective_workspace_roots(&self) -> Vec<AbsolutePathBuf> {
        let mut workspace_roots = self.workspace_roots.clone();
        dedupe_absolute_paths(&mut workspace_roots);
        workspace_roots
    }

    pub fn to_models_manager_config(&self) -> ModelsManagerConfig {
        ModelsManagerConfig {
            base_instructions: self.base_instructions.clone(),
        }
    }

    /// Build the plugin-manager input from the effective config.
    pub fn plugins_config_input(&self) -> PluginsConfigInput {
        PluginsConfigInput::new(
            self.config_layer_stack.clone(),
            self.chatgpt_base_url.clone(),
        )
    }
}

fn dedupe_absolute_paths(paths: &mut Vec<AbsolutePathBuf>) {
    let mut seen = HashSet::new();
    paths.retain(|path| seen.insert(path.clone()));
}

/// Returns the path to the Codex configuration directory, which can be
/// specified by the `CODEX_HOME` environment variable. If not set, defaults to
/// `~/.codex`.
///
/// - If `CODEX_HOME` is set, the value must exist and be a directory. The
///   value will be canonicalized and this function will Err otherwise.
/// - If `CODEX_HOME` is not set, this function does not verify that the
///   directory exists.
pub fn find_codex_home() -> std::io::Result<AbsolutePathBuf> {
    codex_utils_home_dir::find_codex_home()
}

/// Resolve the configuration directory without blocking an async runtime worker.
pub async fn find_codex_home_async() -> std::io::Result<AbsolutePathBuf> {
    tokio::task::spawn_blocking(find_codex_home)
        .await
        .map_err(std::io::Error::other)?
}
