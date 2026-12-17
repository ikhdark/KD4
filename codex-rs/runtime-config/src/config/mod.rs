use codex_features::DEFAULT_MAX_BACKGROUND_TERMINAL_TIMEOUT_MS;
use codex_features::MIN_EMPTY_YIELD_TIME_MS;
use codex_config::CloudConfigBundleLoader;
use codex_config::ConfigLayerEntry;
use codex_config::ConfigLayerSource;
use codex_config::ConfigLayerStack;
use codex_config::ConfigLayerStackOrdering;
use codex_config::ConfigRequirements;
use codex_config::ConfigRequirementsToml;
use codex_config::ConstrainedWithSource;
use codex_config::DEFAULT_CHATGPT_BASE_URL;
use codex_config::FeatureRequirementsToml;
use codex_config::ManagedAuthPolicy;
use codex_config::McpServerRequirement;
use codex_config::PluginRequirementsToml;
use codex_config::ProfileV2Name;
use codex_config::ResidencyRequirement;
use codex_config::Sourced;
use codex_config::ThreadConfigLoader;
use codex_config::canonicalize_chatgpt_base_url;
use codex_config::validate_openai_base_url;
use codex_config::config_toml::ConfigLockfileToml;
use codex_config::config_toml::ConfigToml;
use codex_config::config_toml::DEFAULT_PROJECT_DOC_MAX_BYTES;
use codex_config::config_toml::ProjectConfig;
use codex_config::loader::load_config_layers_state;
use codex_config::loader::project_trust_key;
use codex_config::permissions_toml::PermissionsToml;
use codex_config::types::History;
use codex_config::types::McpServerConfig;
use codex_config::types::McpServerDisabledReason;
use codex_config::types::ModelAvailabilityNuxConfig;
use codex_config::types::Notice;
use codex_config::types::SessionPickerViewMode;
use codex_config::types::ToolSuggestConfig;
use codex_config::types::ToolSuggestDisabledTool;
use codex_config::types::ToolSuggestDiscoverable;
use codex_config::types::TuiKeymap;
use codex_config::types::TuiNotificationSettings;
use codex_config::types::TuiPetAnchor;
use codex_config::types::UriBasedFileOpener;
use codex_core_plugins::PluginLoadOutcome;
use codex_core_plugins::PluginsConfigInput;
use codex_exec_server::ExecutorFileSystem;
use codex_exec_server::LOCAL_FS;
use codex_features::Feature;
use codex_features::FeatureConfigSource;
use codex_features::Features;
use codex_features::MULTI_AGENT_DEFAULT_WAIT_TIMEOUT_MS;
use codex_features::MULTI_AGENT_MAX_WAIT_TIMEOUT_MS;
use codex_features::MULTI_AGENT_MIN_WAIT_TIMEOUT_MS;
use codex_features::MULTI_AGENT_V2_DEFAULT_MAX_CONCURRENT_THREADS_PER_SESSION;
use codex_features::MULTI_AGENT_V2_MIN_CONCURRENT_THREADS_PER_SESSION;
use codex_git_utils::resolve_root_git_project_for_trust;
use codex_http_client::HttpClientFactory;
use codex_login::AuthManagerConfig;
use codex_login::AuthRouteConfig;
use codex_mcp::McpConfig;
use codex_mcp::McpPluginAttribution;
use codex_mcp::McpServerRegistration;
use codex_mcp::ResolvedMcpCatalog;
use codex_models_manager::ModelsManagerConfig;
use codex_protocol::config_types::AltScreenMode;
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::config_types::Personality;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::config_types::SERVICE_TIER_DEFAULT_REQUEST_VALUE;
use codex_protocol::config_types::ServiceTier;
use codex_protocol::config_types::ShellEnvironmentPolicy;
use codex_protocol::config_types::TrustLevel;
use codex_protocol::config_types::Verbosity;
use codex_protocol::config_types::WebSearchConfig;
use codex_protocol::models::ActivePermissionProfile;
use codex_protocol::models::PermissionProfile;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::SandboxPolicy;
use codex_protocol::validation::ValidationMode;
pub use codex_thread_store::ExtraConfig;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::AbsolutePathBufGuard;
use codex_utils_absolute_path::normalize_for_native_workdir;
use codex_utils_path_uri::PathUri;
use rmcp::model::ElicitationCapability;
use rmcp::model::FormElicitationCapability;
use rmcp::model::UrlElicitationCapability;
use serde::Serialize;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use crate::config::permissions::BUILT_IN_DANGER_FULL_ACCESS_PROFILE;
use crate::config::permissions::compile_permission_profile_selection;
use crate::config::permissions::validate_user_permission_profile_names;
use crate::config_lock::config_without_lock_controls;
use crate::config_lock::lock_layer_from_config;
use crate::config_lock::read_config_lock_from_path;
use toml::Value as TomlValue;
use toml_edit::DocumentMut;

mod agent_execution_guidance;
pub mod edit;
mod managed_features;
mod otel;
mod permission_profile_catalog;
mod permissions;
mod resolved_permission_profile;
pub use codex_config::ConfigLoadOptions;
pub use codex_config::Constrained;
pub use codex_config::ConstraintError;
pub use codex_config::ConstraintResult;
pub use codex_config::LoaderOverrides;
use codex_sandboxing::compatibility_sandbox_policy_for_permission_profile;
pub use managed_features::ManagedFeatures;
pub use permission_profile_catalog::PermissionProfileCatalogEntry;
pub use permission_profile_catalog::permission_profile_catalog;
use permission_profile_catalog::permission_profile_catalog_from_permissions;
pub(crate) use permissions::is_builtin_permission_profile_name;
pub use resolved_permission_profile::PermissionProfileSnapshot;
pub use resolved_permission_profile::PermissionProfileState;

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

// Agent execution guidance is composed here. Shared base policy is owned by
// codex_protocol::models::BASE_INSTRUCTIONS_DEFAULT; tool contracts live in
// codex-rs/tools/src/builtin_specs/multi_agents_spec.rs, and dispatch,
// authorization and delivery in core's multi_agents_v2 handlers.
use agent_execution_guidance::ROOT as DEFAULT_MULTI_AGENT_V2_ROOT_AGENT_USAGE_HINT_TEXT;
use agent_execution_guidance::SHARED as DEFAULT_MULTI_AGENT_V2_SHARED_USAGE_HINT_TEXT;
use agent_execution_guidance::WORKER as DEFAULT_MULTI_AGENT_V2_SUBAGENT_USAGE_HINT_TEXT;

const DEFAULT_MULTI_AGENT_V2_TOOL_NAMESPACE: &str = "agents";
fn default_multi_agent_v2_usage_hint_text(usage_hint_text: &str) -> String {
    format!("{usage_hint_text}\n{DEFAULT_MULTI_AGENT_V2_SHARED_USAGE_HINT_TEXT}")
}

pub use codex_config::CONFIG_TOML_FILE;
const CONFIG_PROFILE_V2_SUFFIX: &str = ".config.toml";

/// Whether the runtime SQLite home fallback has a usable environment value.
pub fn sqlite_home_environment_applies(resolved_cwd: &Path) -> bool {
    resolve_sqlite_home_env(resolved_cwd).is_some()
}

fn resolve_sqlite_home_env(resolved_cwd: &Path) -> Option<PathBuf> {
    resolve_sqlite_home_env_value(
        std::env::var_os(codex_state::SQLITE_HOME_ENV)?,
        resolved_cwd,
    )
}

fn resolve_sqlite_home_env_value(raw: std::ffi::OsString, resolved_cwd: &Path) -> Option<PathBuf> {
    let path = match raw.to_str() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }
            PathBuf::from(trimmed)
        }
        None => PathBuf::from(raw),
    };
    if path.is_absolute() {
        Some(path)
    } else {
        Some(resolved_cwd.join(path))
    }
}


/// Application configuration loaded from disk and merged with overrides.
#[derive(Debug, Clone, PartialEq)]
pub struct Permissions {
    /// Approval policy for executing commands.
    pub approval_policy: Constrained<AskForApproval>,
    /// Constrained permission profile plus its selected profile identity, if
    /// the profile came from a built-in or named config profile.
    permission_profile_state: PermissionProfileState,
    /// Thread-scoped runtime workspace roots. Symbolic `:workspace_roots`
    /// entries in the permission profile are materialized against these roots.
    workspace_roots: Vec<AbsolutePathBuf>,
    /// Whether the model may request a login shell for shell-based tools.
    /// Default to `true`
    ///
    /// If `true`, the model may request a login shell (`login = true`), and
    /// omitting `login` defaults to using a login shell.
    /// If `false`, the model can never use a login shell: `login = true`
    /// requests are rejected, and omitting `login` defaults to a non-login
    /// shell.
    pub allow_login_shell: bool,
    /// Policy used to build process environments for shell/unified exec.
    pub shell_environment_policy: ShellEnvironmentPolicy,
}

impl Permissions {
    /// Build permissions from the constrained values required for a minimal
    /// in-process configuration.
    pub fn from_approval_and_profile(
        approval_policy: Constrained<AskForApproval>,
        permission_profile: Constrained<PermissionProfile>,
    ) -> ConstraintResult<Self> {
        Ok(Self {
            approval_policy,
            permission_profile_state: PermissionProfileState::from_constrained_legacy(
                permission_profile,
            )?,
            workspace_roots: Vec::new(),
            allow_login_shell: true,
            shell_environment_policy: ShellEnvironmentPolicy::default(),
        })
    }

    pub fn permission_profile_state(&self) -> &PermissionProfileState {
        &self.permission_profile_state
    }

    pub fn set_permission_profile_state(
        &mut self,
        permission_profile_state: PermissionProfileState,
    ) {
        self.permission_profile_state = permission_profile_state;
    }

    /// Apply a permission profile snapshot emitted by core session state.
    ///
    /// This is a trusted-state bridge for consumers of `SessionConfigured`.
    /// Config loading and app-server selection should resolve named profiles
    /// through config instead of constructing a snapshot directly.
    pub fn set_permission_profile_from_session_snapshot(
        &mut self,
        snapshot: PermissionProfileSnapshot,
    ) -> ConstraintResult<()> {
        self.permission_profile_state
            .set_permission_profile_snapshot(snapshot)
    }

    /// Replace the current permission constraints with a trusted session
    /// snapshot. This is only for clients that must mirror core session state
    /// after their local config constraints reject the snapshot.
    pub fn replace_permission_profile_from_session_snapshot(
        &mut self,
        snapshot: PermissionProfileSnapshot,
    ) -> ConstraintResult<()> {
        let permission_profile = Constrained::allow_only(snapshot.permission_profile().clone());
        self.permission_profile_state = PermissionProfileState::from_constrained_resolved(
            permission_profile,
            snapshot.into_resolved_permission_profile(),
        )?;
        Ok(())
    }

    /// Borrow the canonical profile before runtime workspace-root
    /// materialization has been applied.
    pub fn permission_profile(&self) -> &PermissionProfile {
        self.permission_profile_state.permission_profile()
    }

    pub fn can_set_permission_profile(
        &self,
        permission_profile: &PermissionProfile,
    ) -> ConstraintResult<()> {
        self.permission_profile_state
            .can_set_legacy_permission_profile(permission_profile)
    }

    pub fn set_workspace_roots(&mut self, workspace_roots: Vec<AbsolutePathBuf>) {
        self.workspace_roots = workspace_roots;
    }

    pub fn workspace_roots(&self) -> &[AbsolutePathBuf] {
        &self.workspace_roots
    }

    /// Workspace roots that came from user-visible configuration or runtime
    /// selection. Internal Codex-only writable roots are intentionally excluded.
    pub fn user_visible_workspace_roots(&self) -> &[AbsolutePathBuf] {
        &self.workspace_roots
    }

    pub fn profile_workspace_roots(&self) -> &[AbsolutePathBuf] {
        self.permission_profile_state.profile_workspace_roots()
    }

    fn materialized_permission_profile(&self) -> PermissionProfile {
        self.permission_profile()
            .clone()
            .materialize_project_roots_with_workspace_roots(&self.workspace_roots)
    }

    /// Effective runtime permissions after config requirements and runtime
    /// workspace-root materialization have been applied.
    pub fn effective_permission_profile(&self) -> PermissionProfile {
        self.materialized_permission_profile()
    }

    /// True only in a process bound to a verified retrieval corpus.
    pub fn is_retrieval_fixture(&self) -> bool {
        codex_sandboxing::retrieval_fixture().is_some()
    }

    /// Named profile selected by config, if the current profile has one.
    pub fn active_permission_profile(&self) -> Option<ActivePermissionProfile> {
        self.permission_profile_state.active_permission_profile()
    }

    /// Effective filesystem sandbox policy derived from the canonical profile.
    pub fn file_system_sandbox_policy(&self) -> FileSystemSandboxPolicy {
        self.materialized_permission_profile()
            .file_system_sandbox_policy()
    }

    /// Effective network sandbox policy derived from the canonical profile.
    pub fn network_sandbox_policy(&self) -> NetworkSandboxPolicy {
        self.permission_profile().network_sandbox_policy()
    }

    /// Legacy compatibility projection derived from the canonical profile.
    pub fn legacy_sandbox_policy(&self, cwd: &Path) -> SandboxPolicy {
        let permission_profile = self.materialized_permission_profile();
        compatibility_sandbox_policy_for_permission_profile(&permission_profile, cwd)
    }

    /// Set permissions from the canonical profile.
    pub fn set_permission_profile(
        &mut self,
        permission_profile: PermissionProfile,
    ) -> ConstraintResult<()> {
        self.permission_profile_state
            .set_legacy_permission_profile(permission_profile)
    }
}

// A profile override only inherits the selected profile's proxy/allowlist config
// when Codex is still responsible for the network policy. `Disabled` means no
// outer sandbox, so starting the managed proxy would narrow the override.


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

    /// Model used specifically for review sessions.
    pub review_model: Option<String>,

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

    /// User-defined permission profiles available from effective config.
    pub custom_permission_profiles: Vec<PermissionProfileCatalogEntry>,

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


    /// Whether to inject the skills catalog user block and skill-usage developer guidance.
    pub include_skill_instructions: bool,

    /// Whether to inject the `<environment_context>` user block.
    pub include_environment_context: bool,

    /// TUI notification settings, including enabled events, delivery method, and focus condition.
    pub tui_notifications: TuiNotificationSettings,

    /// Enable ASCII animations and shimmer effects in the TUI.
    pub animations: bool,

    /// Show startup tooltips in the TUI welcome screen.
    pub show_tooltips: bool,

    /// Persisted startup availability NUX state for model tooltips.
    pub model_availability_nux: ModelAvailabilityNuxConfig,

    /// Start the composer in Vim mode (`Normal`) by default.
    pub tui_vim_mode_default: bool,

    /// Start the TUI in raw scrollback mode for copy-friendly transcript output.
    pub tui_raw_output_mode: bool,


    /// Controls whether the TUI uses the terminal's alternate screen buffer.
    ///
    /// This is the same `tui.alternate_screen` value from `config.toml`.
    /// - `auto` (default): Use alternate screen.
    /// - `always`: Always use alternate screen.
    /// - `never`: Never use alternate screen (inline mode, preserves scrollback).
    pub tui_alternate_screen: AltScreenMode,
    /// Ordered list of status line item identifiers for the TUI.
    ///
    /// When unset, the TUI defaults to: `model-with-reasoning` and `current-dir`.
    pub tui_status_line: Option<Vec<String>>,

    /// Whether to color status line items with colors from the active syntax theme.
    pub tui_status_line_use_colors: bool,

    /// Ordered list of terminal title item identifiers for the TUI.
    ///
    /// When unset, the TUI defaults to: `activity` and `project`.
    /// The `activity` item spins while working and shows an action-required
    /// message when blocked on the user.
    pub tui_terminal_title: Option<Vec<String>>,

    /// Syntax highlighting theme override (kebab-case name).
    pub tui_theme: Option<String>,

    /// Pet id preselected by the terminal pet picker.
    pub tui_pet: Option<String>,

    /// Vertical anchor used by terminal pet rendering.
    pub tui_pet_anchor: TuiPetAnchor,

    /// Preferred layout for resume/fork session picker results.
    pub tui_session_picker_view: SessionPickerViewMode,

    /// Terminal resize-reflow tuning knobs.
    pub terminal_resize_reflow: TerminalResizeReflowConfig,

    /// Keybinding overrides for the TUI.
    ///
    /// Precedence is:
    ///
    /// 1. context table (`tui.keymap.chat`, `tui.keymap.composer`, etc.)
    /// 2. `tui.keymap.global`
    /// 3. built-in defaults
    pub tui_keymap: TuiKeymap,

    /// The absolute directory that should be treated as the current working
    /// directory for the session. All relative paths inside the business-logic
    /// layer are resolved against this path.
    pub cwd: AbsolutePathBuf,

    /// Absolute runtime workspace roots for the session. Symbolic
    /// `:workspace_roots` permission entries are materialized against these
    /// roots while profile-defined workspace roots remain encoded directly in
    /// the permission profile.
    pub workspace_roots: Vec<AbsolutePathBuf>,


    /// Definition for MCP servers that Codex can reach out to for tool calls.
    pub mcp_servers: Constrained<HashMap<String, McpServerConfig>>,

    /// Maximum combined source bytes to retain from AGENTS.md project docs.
    /// Generated provenance and truncation notices do not consume this budget.
    pub project_doc_max_bytes: usize,

    /// Additional filenames to try when looking for project-level docs.
    pub project_doc_fallback_filenames: Vec<String>,

    /// Token budget applied when storing tool/function outputs in the context manager.
    pub tool_output_token_limit: Option<usize>,

    /// Authoritative default validation execution policy.
    pub validation_mode: ValidationMode,

    /// Project consumed completed textual tool outputs into retrievable receipts
    /// for manually managed history. Canonical rollout items are never changed.
    pub completed_tool_history_projection: bool,

    /// A context-pressure retirement also leaves reasoning older than
    /// its kept generations out of sampling requests. Stored history is
    /// unchanged. The runtime policy always enables this behavior.
    pub pressure_reasoning_retirement: bool,

    /// Whether to record a model-visible message when an agent turn is interrupted.
    pub agent_interrupt_message_enabled: bool,

    /// Directory containing all Codex state (defaults to `~/.codex` but can be
    /// overridden by the `CODEX_HOME` environment variable).
    pub codex_home: AbsolutePathBuf,

    /// Directory where Codex stores the SQLite state DB.
    pub sqlite_home: PathBuf,

    /// Directory where Codex writes log files (defaults to `$CODEX_HOME/log`).
    pub log_dir: PathBuf,

    /// Directory where Codex writes effective session config lock files.
    pub config_lock_export_dir: Option<AbsolutePathBuf>,

    /// Whether config lock replay ignores Codex version drift between the
    /// lock metadata and the regenerated lock.
    pub config_lock_allow_codex_version_mismatch: bool,

    /// Whether config lock creation saves values resolved from the model
    /// catalog/session configuration.
    pub config_lock_save_fields_resolved_from_model_catalog: bool,

    /// Effective config lock used for strict replay validation.
    pub config_lock_toml: Option<Arc<ConfigLockfileToml>>,
    pub(crate) config_lock_user_config_file: Option<AbsolutePathBuf>,

    /// Compatibility settings for legacy command history. KD4 session rollouts are recorded separately.
    pub history: History,

    /// Optional extra configuration fields for the thread.
    pub extra_config: Option<ExtraConfig>,

    /// Whether enabled hooks should run without requiring persisted hook trust for this session.
    ///
    /// This is a runtime-only knob populated from invocation overrides, not from config files.
    pub bypass_hook_trust: bool,

    /// URI-based opener used for local Markdown links rendered by the TUI.
    pub file_opener: UriBasedFileOpener,

    /// Path to the current Codex executable. This cannot be set in the config
    /// file: it must be set in code via [`ConfigOverrides`].
    pub codex_self_exe: Option<PathBuf>,

    /// Value to use for `reasoning.effort` when making a request using the
    /// Responses API.
    pub model_reasoning_effort: Option<ReasoningEffort>,
    /// Optional Plan-mode-specific reasoning effort override used by the TUI.
    ///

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

    /// Experimental / do not use. When set, app-server fetches thread-scoped
    /// config from a remote service at this endpoint.
    pub experimental_thread_config_endpoint: Option<String>,

    /// When set, restricts ChatGPT login to one or more workspace identifiers.
    pub forced_chatgpt_workspace_id: Option<Vec<String>>,

    /// Additional parameters for the standalone web search tool.
    pub web_search_config: Option<WebSearchConfig>,

    /// Maximum poll window for background terminal output (`manage_process/interact`), in milliseconds.
    /// Default: `300000` (5 minutes).
    pub background_terminal_max_timeout: u64,

    /// Settings specific to the task-path-based multi-agent tool surface.
    pub multi_agent_v2: MultiAgentV2Config,

    /// Centralized feature flags; source of truth for feature gating.
    pub features: ManagedFeatures,

    /// When `true`, suppress warnings about unstable (under development) features.
    pub suppress_unstable_features_warning: bool,

    /// The currently active project config, resolved by checking if cwd:
    /// is (1) part of a git repo, (2) a git worktree, or (3) just using the cwd
    pub active_project: ProjectConfig,

    /// Collection of various notices we show the user
    pub notices: Notice,

    /// When true, disables burst-paste detection for typed input entirely.
    /// All characters are inserted as they are received, and no buffering
    /// or placeholder replacement will occur for fast keypress bursts.
    pub disable_paste_burst: bool,

    /// When `false`, disables analytics across Codex product surfaces in this machine.
    /// Voluntarily left as Optional because the default value might depend on the client.
    pub analytics_enabled: Option<bool>,

    /// When `false`, disables feedback collection across Codex product surfaces.
    /// Defaults to `true`.
    pub feedback_enabled: bool,

    /// Configured discoverable tools for tool suggestions.
    pub tool_suggest: ToolSuggestConfig,

    /// OTEL configuration (exporter type, endpoint, headers, etc.).
    pub otel: codex_config::types::OtelConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MultiAgentV2Config {
    pub max_concurrent_threads_per_session: usize,
    pub min_wait_timeout_ms: i64,
    pub max_wait_timeout_ms: i64,
    pub default_wait_timeout_ms: i64,
    pub usage_hint_text: Option<String>,
    // An absent resolved hint means disabled, while an absent TOML key means default.
    // Preserve that distinction when exporting the resolved configuration for replay.
    #[serde(serialize_with = "serialize_optional_prompt_text")]
    pub root_agent_usage_hint_text: Option<String>,
    #[serde(serialize_with = "serialize_optional_prompt_text")]
    pub subagent_usage_hint_text: Option<String>,
    pub tool_namespace: Option<String>,
    pub hide_spawn_agent_metadata: bool,
}

impl MultiAgentV2Config {
    /// The root consumes one of the configured session slots.
    pub fn child_capacity(&self) -> usize {
        self.max_concurrent_threads_per_session.saturating_sub(1)
    }
}

impl Default for MultiAgentV2Config {
    fn default() -> Self {
        Self {
            max_concurrent_threads_per_session: MULTI_AGENT_V2_DEFAULT_MAX_CONCURRENT_THREADS_PER_SESSION,
            min_wait_timeout_ms: MULTI_AGENT_MIN_WAIT_TIMEOUT_MS,
            max_wait_timeout_ms: MULTI_AGENT_MAX_WAIT_TIMEOUT_MS,
            default_wait_timeout_ms: MULTI_AGENT_DEFAULT_WAIT_TIMEOUT_MS,
            usage_hint_text: None,
            root_agent_usage_hint_text: Some(default_multi_agent_v2_usage_hint_text(
                DEFAULT_MULTI_AGENT_V2_ROOT_AGENT_USAGE_HINT_TEXT,
            )),
            subagent_usage_hint_text: Some(default_multi_agent_v2_usage_hint_text(
                DEFAULT_MULTI_AGENT_V2_SUBAGENT_USAGE_HINT_TEXT,
            )),
            tool_namespace: Some(DEFAULT_MULTI_AGENT_V2_TOOL_NAMESPACE.to_string()),
            hide_spawn_agent_metadata: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TerminalResizeReflowMaxRows {
    /// Use the runtime terminal detector to choose a scrollback-sized cap.
    #[default]
    Auto,
    /// Keep all rendered transcript rows during resize reflow.
    Disabled,
    /// Keep at most this many rendered transcript rows during resize reflow.
    Limit(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TerminalResizeReflowConfig {
    pub max_rows: TerminalResizeReflowMaxRows,
}

impl AuthManagerConfig for Config {
    fn codex_home(&self) -> PathBuf {
        self.codex_home.to_path_buf()
    }


    fn forced_chatgpt_workspace_id(&self) -> Option<Vec<String>> {
        self.forced_chatgpt_workspace_id.clone()
    }

    fn managed_auth_policy(&self) -> ManagedAuthPolicy {
        ManagedAuthPolicy {
            allow_chatgpt_login: self
                .config_layer_stack
                .requirements()
                .allow_chatgpt_login
                .as_ref()
                .is_none_or(|requirement| requirement.value),
            ..ManagedAuthPolicy::default()
        }
    }

    fn chatgpt_base_url(&self) -> String {
        self.chatgpt_base_url.clone()
    }

    fn openai_base_url(&self) -> Option<String> {
        self.openai_base_url.clone()
    }

    fn auth_route_config(&self) -> AuthRouteConfig {
        Config::auth_route_config(self)
    }
}

#[derive(Clone, Default)]
pub struct ConfigBuilder {
    codex_home: Option<PathBuf>,
    cli_overrides: Option<Vec<(String, TomlValue)>>,
    harness_overrides: Option<ConfigOverrides>,
    persisted_permission_profile: Option<PermissionProfileSnapshot>,
    loader_overrides: Option<LoaderOverrides>,
    strict_config: bool,
    cloud_config_bundle: CloudConfigBundleLoader,
    thread_config_loader: Option<Arc<dyn ThreadConfigLoader>>,
    fallback_cwd: Option<PathBuf>,
    ignore_project_config: bool,
}

impl ConfigBuilder {
    pub fn codex_home(mut self, codex_home: PathBuf) -> Self {
        self.codex_home = Some(codex_home);
        self
    }

    pub fn cli_overrides(mut self, cli_overrides: Vec<(String, TomlValue)>) -> Self {
        self.cli_overrides = Some(cli_overrides);
        self
    }

    pub fn harness_overrides(mut self, harness_overrides: ConfigOverrides) -> Self {
        self.harness_overrides = Some(harness_overrides);
        self
    }

    /// Keep the already-resolved policy of a resumed/forked session when the
    /// caller has established that the request did not replace its permissions.
    /// This does not resolve a name from disk or bypass current requirements.
    pub fn persisted_permission_profile(mut self, snapshot: PermissionProfileSnapshot) -> Self {
        self.persisted_permission_profile = Some(snapshot);
        self
    }

    pub fn loader_overrides(mut self, loader_overrides: LoaderOverrides) -> Self {
        self.loader_overrides = Some(loader_overrides);
        self
    }

    pub fn strict_config(mut self, strict_config: bool) -> Self {
        self.strict_config = strict_config;
        self
    }

    pub fn cloud_config_bundle(mut self, cloud_config_bundle: CloudConfigBundleLoader) -> Self {
        self.cloud_config_bundle = cloud_config_bundle;
        self
    }

    pub fn thread_config_loader(
        mut self,
        thread_config_loader: Arc<dyn ThreadConfigLoader>,
    ) -> Self {
        self.thread_config_loader = Some(thread_config_loader);
        self
    }

    pub fn fallback_cwd(mut self, fallback_cwd: Option<PathBuf>) -> Self {
        self.fallback_cwd = fallback_cwd;
        self
    }

    /// Load home/system/session configuration without discovering a project.
    pub fn ignore_project_config(mut self, ignore_project_config: bool) -> Self {
        self.ignore_project_config = ignore_project_config;
        self
    }

    pub async fn build(mut self) -> std::io::Result<Config> {
        let loader = self.cloud_config_bundle.for_load();
        self.cloud_config_bundle = loader.clone();
        // Keep the large config-loading future off small runtime thread stacks.
        let result = Box::pin(self.build_inner()).await;
        if result.is_err() {
            loader.reject_loaded_candidate();
        }
        loader
            .publish_if_current(|| result)
            .map_err(std::io::Error::other)?
    }

    async fn build_inner(self) -> std::io::Result<Config> {
        let Self {
            codex_home,
            cli_overrides,
            harness_overrides,
            persisted_permission_profile,
            loader_overrides,
            strict_config,
            cloud_config_bundle,
            thread_config_loader,
            fallback_cwd,
            ignore_project_config,
        } = self;
        let codex_home = match codex_home {
            Some(codex_home) => AbsolutePathBuf::from_absolute_path(codex_home)?,
            None => find_codex_home_async().await?,
        };
        let cli_overrides = cli_overrides.unwrap_or_default();
        let mut harness_overrides = harness_overrides.unwrap_or_default();
        let loader_overrides = loader_overrides.unwrap_or_default();
        let cwd_override = harness_overrides.cwd.as_deref().or(fallback_cwd.as_deref());
        let cwd = match cwd_override {
            Some(path) => AbsolutePathBuf::relative_to_current_dir(path)?,
            None => AbsolutePathBuf::current_dir()?,
        };
        harness_overrides.cwd = Some(cwd.to_path_buf());
        let config_layer_stack = load_config_layers_state(
            LOCAL_FS.as_ref(),
            &codex_home,
            (!ignore_project_config).then_some(cwd),
            &cli_overrides,
            ConfigLoadOptions {
                loader_overrides,
                strict_config,
                cloud_config_bundle,
            },
            thread_config_loader
                .as_deref()
                .unwrap_or(&codex_config::NoopThreadConfigLoader),
        )
        .await?;
        // Each layer has resolved paths relative to its own configuration source.
        let config_toml: ConfigToml = config_layer_stack.deserialize_effective_config()?;
        let config_lock_settings = config_toml
            .debug
            .as_ref()
            .and_then(|debug| debug.config_lockfile.as_ref());
        if let Some(config_lock_load_path) =
            config_lock_settings.and_then(|config_lock| config_lock.load_path.as_ref())
        {
            let allow_codex_version_mismatch = config_lock_settings
                .and_then(|config_lock| config_lock.allow_codex_version_mismatch)
                .unwrap_or(false);
            let save_fields_resolved_from_model_catalog = config_lock_settings
                .and_then(|config_lock| config_lock.save_fields_resolved_from_model_catalog)
                .unwrap_or(true);
            let lockfile_toml = read_config_lock_from_path(config_lock_load_path).await?;
            let expected_lock_config = lockfile_toml.clone();
            let lock_layer = lock_layer_from_config(config_lock_load_path, &lockfile_toml)?;
            let lock_config_toml = config_without_lock_controls(&lockfile_toml.config);
            let lock_config_layer_stack = ConfigLayerStack::new(
                vec![lock_layer],
                config_layer_stack.requirements().clone(),
                config_layer_stack.requirements_toml().clone(),
            )?
            .with_project_discovery_from(&config_layer_stack);
            let mut config = Config::load_config_with_layer_stack(
                LOCAL_FS.as_ref(),
                lock_config_toml,
                harness_overrides,
                persisted_permission_profile,
                codex_home,
                lock_config_layer_stack,
                ignore_project_config,
            )
            .await?;
            config.config_lock_user_config_file = config_layer_stack.get_user_config_file().cloned();
            config.config_lock_toml = Some(Arc::new(expected_lock_config));
            config.config_lock_allow_codex_version_mismatch = allow_codex_version_mismatch;
            config.config_lock_save_fields_resolved_from_model_catalog =
                save_fields_resolved_from_model_catalog;
            return Ok(config);
        }
        Config::load_config_with_layer_stack(
            LOCAL_FS.as_ref(),
            config_toml,
            harness_overrides,
            persisted_permission_profile,
            codex_home,
            config_layer_stack,
            ignore_project_config,
        )
        .await
    }

}

// A fresh JSON exec owns its process. Thread configuration is reloaded by the
// embedded server, so bind the launch paths once, not from project settings.
static ISOLATED_EXEC_PATHS: std::sync::OnceLock<(AbsolutePathBuf, AbsolutePathBuf)> =
    std::sync::OnceLock::new();

impl Config {
    /// Only an isolated output capture can establish this presentation scope.
    /// An explicit home or a workspace called "work" alone is not sufficient.
    pub fn bind_isolated_exec_inputs(&self, output: &Path) {
        let cwd = self.cwd.as_path();
        let home = self.codex_home.as_path();
        if output.parent() != cwd.parent()
            || self.sqlite_home != home.join("sqlite")
            || self.effective_workspace_roots() != [self.cwd.clone()]
            || !codex_sandboxing::is_isolated_exec_layout(cwd, home).unwrap_or(false)
            || dunce::canonicalize(cwd).as_deref().ok() != Some(cwd)
            || dunce::canonicalize(home).as_deref().ok() != Some(home)
        {
            return;
        }
        let _ = ISOLATED_EXEC_PATHS.set((self.cwd.clone(), self.codex_home.clone()));
    }

    /// Recheck the effective scope on every config snapshot. A different
    /// worktree, home, SQLite override or additional root keeps its native paths.
    pub fn isolated_exec_inputs(&self) -> bool {
        ISOLATED_EXEC_PATHS.get().is_some_and(|(cwd, home)| {
            &self.cwd == cwd
                && &self.codex_home == home
                && self.sqlite_home == home.as_path().join("sqlite")
                && self.workspace_roots.as_slice() == std::slice::from_ref(cwd)
                && self.permissions.profile_workspace_roots().iter().all(|root| root == cwd)
        })
    }

    pub fn effective_workspace_roots(&self) -> Vec<AbsolutePathBuf> {
        let mut workspace_roots = self.workspace_roots.clone();
        workspace_roots.extend(self.permissions.profile_workspace_roots().iter().cloned());
        dedupe_absolute_paths(&mut workspace_roots);
        workspace_roots
    }

    pub fn to_models_manager_config(&self) -> ModelsManagerConfig {
        ModelsManagerConfig {
            tool_output_token_limit: self.tool_output_token_limit,
            base_instructions: self.base_instructions.clone(),
            personality_enabled: self.features.enabled(Feature::Personality),
        }
    }

    /// Returns the application HTTP factory scoped to auth operations.
    pub fn auth_route_config(&self) -> AuthRouteConfig {
        AuthRouteConfig::from_http_client_factory(self.http_client_factory())
    }

    /// Creates the application HTTP factory for outbound system routing.
    pub fn http_client_factory(&self) -> HttpClientFactory {
        HttpClientFactory::new()
    }

    /// Build the plugin-manager input from the effective config.
    pub fn plugins_config_input(&self) -> PluginsConfigInput {
        PluginsConfigInput::new_with_http_client_factory(
            self.config_layer_stack.clone(),
            self.chatgpt_base_url.clone(),
            self.http_client_factory(),
        )
    }

    /// Re-read the user MCP layer while retaining the admitted system,
    /// project, profile and CLI layers and their existing precedence.
    pub async fn reload_user_mcp_configuration(&self) -> std::io::Result<Self> {
        let path = self.codex_home.join(codex_config::CONFIG_TOML_FILE);
        let stack = &self.config_layer_stack;
        if stack.get_layers(codex_config::ConfigLayerStackOrdering::LowestPrecedenceFirst, true)
            .iter().any(|layer| matches!(&layer.name, codex_config::ConfigLayerSource::User { file, .. }
                if file == &path && layer.is_disabled()))
        {
            return Ok(self.clone());
        }
        let raw = match tokio::fs::read_to_string(&path).await {
            Ok(raw) => raw.parse::<toml::Value>()
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                toml::Value::Table(Default::default())
            }
            Err(error) => return Err(error),
        };
        let raw = codex_config::loader::resolve_relative_paths_in_config_toml(
            raw,
            self.codex_home.as_path(),
        )?;
        let layers = stack.with_user_config(&path, raw);
        let effective: ConfigToml = layers.deserialize_effective_config()?;
        let mut config = self.clone();
        config.mcp_servers.set(effective.mcp_servers)
            .map_err(std::io::Error::other)?;
        config.config_layer_stack = layers.into();
        Ok(config)
    }

    /// Applies managed MCP requirements to servers supplied by one plugin.
    pub fn apply_plugin_mcp_server_requirements(
        &self,
        plugin_id: &str,
        mcp_servers: &mut HashMap<String, McpServerConfig>,
    ) {
        filter_plugin_mcp_servers_by_requirements(
            plugin_id,
            mcp_servers,
            self.config_layer_stack.requirements().plugins.as_ref(),
        );
        let empty_mcp_allowlist = self
            .config_layer_stack
            .requirements()
            .mcp_servers
            .as_ref()
            .filter(|requirements| requirements.value.is_empty());
        filter_mcp_servers_by_requirements(mcp_servers, empty_mcp_allowlist);
    }

    pub async fn to_mcp_config(
        &self,
        plugins_manager: &codex_core_plugins::PluginsManager,
    ) -> McpConfig {
        self.to_mcp_config_with_plugin_registrations(
            plugins_manager,
            std::iter::empty::<McpServerRegistration>(),
        )
        .await
    }

    pub async fn to_mcp_config_with_plugin_registrations(
        &self,
        plugins_manager: &codex_core_plugins::PluginsManager,
        additional_plugin_registrations: impl IntoIterator<Item = McpServerRegistration>,
    ) -> McpConfig {
        let plugins_input = self.plugins_config_input();
        let loaded_plugins = plugins_manager.plugins_for_config(&plugins_input).await;
        self.to_mcp_config_with_loaded_plugins(&loaded_plugins, additional_plugin_registrations)
    }

    pub fn to_mcp_config_with_loaded_plugins(
        &self,
        loaded_plugins: &PluginLoadOutcome,
        additional_plugin_registrations: impl IntoIterator<Item = McpServerRegistration>,
    ) -> McpConfig {
        let mut catalog = ResolvedMcpCatalog::builder();
        for (plugin_order, plugin) in loaded_plugins
            .plugins()
            .iter()
            .filter(|plugin| plugin.is_active())
            .enumerate()
        {
            let mut plugin_mcp_servers = plugin.mcp_servers.clone();
            self.apply_plugin_mcp_server_requirements(&plugin.config_name, &mut plugin_mcp_servers);
            let attribution = McpPluginAttribution::new(
                plugin.config_name.clone(),
                plugin.display_name().to_string(),
            );
            for (name, plugin_server) in plugin_mcp_servers {
                catalog.register(McpServerRegistration::from_plugin(
                    name,
                    attribution.clone(),
                    plugin_order,
                    plugin_server,
                ));
            }
        }
        for mut registration in additional_plugin_registrations {
            registration.edit_plugin_config(|plugin, name, server| {
                apply_plugin_mcp_requirement(
                    plugin, name, server, self.config_layer_stack.requirements().plugins.as_ref(),
                );
                if let Some(requirements) = self.config_layer_stack.requirements()
                    .mcp_servers.as_ref().filter(|requirements| requirements.value.is_empty())
                {
                    server.enabled = false;
                    server.disabled_reason = Some(McpServerDisabledReason::Requirements {
                        source: requirements.source.clone(),
                    });
                }
            });
            catalog.register(registration);
        }
        for (name, server) in self.mcp_servers.get() {
            catalog.register(McpServerRegistration::from_config(
                name.clone(),
                server.clone(),
            ));
        }

        McpConfig {
            approval_policy: self.permissions.approval_policy.clone(),
            prefix_mcp_tool_names: true,
            client_elicitation_capability: if self.features.enabled(Feature::AuthElicitation) {
                ElicitationCapability::new()
                    .with_form(FormElicitationCapability::new())
                    .with_url(UrlElicitationCapability::new())
            } else {
                // https://modelcontextprotocol.io/specification/2025-06-18/client/elicitation#capabilities
                // indicates this should be an empty object.
                ElicitationCapability::default()
            },
            mcp_server_catalog: catalog.build(),
        }
    }

    pub async fn rebuild_preserving_session_layers(
        &self,
        refreshed_config: &Config,
    ) -> std::io::Result<Self> {
        let baseline = if self.config_lock_toml.is_some() { self } else { refreshed_config };
        let mut layers = baseline
            .config_layer_stack
            .get_layers(
                ConfigLayerStackOrdering::LowestPrecedenceFirst,
                /*include_disabled*/ true,
            )
            .into_iter()
            .filter(|layer| !is_session_layer(&layer.name))
            .cloned()
            .collect::<Vec<_>>();
        layers.extend(
            self.config_layer_stack
                .get_layers(
                    ConfigLayerStackOrdering::LowestPrecedenceFirst,
                    /*include_disabled*/ true,
                )
                .into_iter()
                .filter(|layer| is_session_layer(&layer.name))
                .cloned(),
        );
        layers.sort_by_key(|layer| layer.name.precedence());

        let config_layer_stack = ConfigLayerStack::new(
            layers,
            refreshed_config.config_layer_stack.requirements().clone(),
            refreshed_config
                .config_layer_stack
                .requirements_toml()
                .clone(),
        )?
        .with_project_discovery_from(&refreshed_config.config_layer_stack)
        .with_user_and_project_exec_policy_rules_ignored(
            refreshed_config
                .config_layer_stack
                .ignore_user_and_project_exec_policy_rules(),
        );
        let cfg: ConfigToml = config_layer_stack
            .effective_config()
            .try_into()
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        let mut rebuilt = Self::load_config_with_layer_stack(
            LOCAL_FS.as_ref(),
            cfg,
            ConfigOverrides {
                cwd: Some(self.cwd.to_path_buf()),
                ..self.session_config_overrides.as_ref().clone()
            },
            self.persisted_permission_profile.clone(),
            refreshed_config.codex_home.clone(),
            config_layer_stack,
            /*ignore_project_config*/ false,
        )
        .await?;
        if self.config_lock_toml.is_some() {
            rebuilt.config_lock_toml = self.config_lock_toml.clone();
            rebuilt.config_lock_allow_codex_version_mismatch =
                self.config_lock_allow_codex_version_mismatch;
            rebuilt.config_lock_save_fields_resolved_from_model_catalog =
                self.config_lock_save_fields_resolved_from_model_catalog;
            rebuilt.config_lock_user_config_file = refreshed_config
                .writable_user_config_file()
                .or(self.config_lock_user_config_file.as_ref())
                .cloned();
        }
        Ok(rebuilt)
    }

    pub(crate) fn writable_user_config_file(&self) -> Option<&AbsolutePathBuf> {
        if self.config_lock_toml.is_some() {
            self.config_lock_user_config_file.as_ref()
        } else {
            self.config_layer_stack.get_user_config_file()
        }
    }

    /// This is the preferred way to create an instance of [Config].
    pub async fn load_with_cli_overrides(
        cli_overrides: Vec<(String, TomlValue)>,
    ) -> std::io::Result<Self> {
        ConfigBuilder::default()
            .cli_overrides(cli_overrides)
            .build()
            .await
    }

    /// Load a default configuration when user config files are invalid.
    pub async fn load_default_with_cli_overrides(
        cli_overrides: Vec<(String, TomlValue)>,
    ) -> std::io::Result<Self> {
        let codex_home = find_codex_home_async().await?;
        Self::load_default_with_cli_overrides_for_codex_home(
            codex_home.to_path_buf(),
            cli_overrides,
        )
        .await
    }

    /// Load a default configuration for a specific Codex home without reading
    /// user, project, or system config layers.
    pub async fn load_default_with_cli_overrides_for_codex_home(
        codex_home: PathBuf,
        cli_overrides: Vec<(String, TomlValue)>,
    ) -> std::io::Result<Self> {
        let mut merged = toml::Value::try_from(ConfigToml::default()).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("failed to serialize default config: {e}"),
            )
        })?;
        let codex_home = AbsolutePathBuf::from_absolute_path_checked(codex_home)?;
        let cli_layer = codex_config::loader::resolve_relative_paths_in_config_toml(
            codex_config::build_cli_overrides_layer(&cli_overrides)?,
            codex_home.as_path(),
        )?;
        codex_config::merge_toml_values(&mut merged, &cli_layer);
        let config_toml = deserialize_config_toml_with_base(merged, &codex_home)?;
        let stack = if cli_overrides.is_empty() {
            ConfigLayerStack::default()
        } else {
            ConfigLayerStack::new(
                vec![ConfigLayerEntry::new(ConfigLayerSource::SessionFlags, cli_layer)],
                Default::default(),
                Default::default(),
            )?
        };
        Self::load_config_with_layer_stack(
            LOCAL_FS.as_ref(),
            config_toml,
            ConfigOverrides::default(),
            /*persisted_permission_profile*/ None,
            codex_home,
            stack,
            /*ignore_project_config*/ false,
        )
        .await
    }
    /// This is a secondary way of creating [Config], which is appropriate when
    /// the harness is meant to be used with a specific configuration that
    /// ignores user settings. For example, the `codex exec` subcommand is
    /// designed to use [AskForApproval::Never] exclusively.
    ///
    /// Further, [ConfigOverrides] contains some options that are not supported
    /// in [ConfigToml], such as `cwd` and `codex_self_exe`.
    pub async fn load_with_cli_overrides_and_harness_overrides(
        cli_overrides: Vec<(String, TomlValue)>,
        harness_overrides: ConfigOverrides,
    ) -> std::io::Result<Self> {
        ConfigBuilder::default()
            .cli_overrides(cli_overrides)
            .harness_overrides(harness_overrides)
            .build()
            .await
    }
}

pub fn resolve_profile_v2_config_path(
    codex_home: &Path,
    profile_name: &ProfileV2Name,
) -> AbsolutePathBuf {
    AbsolutePathBuf::resolve_path_against_base(
        format!("{profile_name}{CONFIG_PROFILE_V2_SUFFIX}"),
        codex_home,
    )
}

/// Partially loaded config plus the layer stack used to derive it.
///
/// This is intended for startup paths that must inspect raw config before a
/// full [`Config`] can be constructed, but still need access to managed
/// requirements loaded with the config layers.
pub struct ConfigTomlLoadResult {
    pub config_toml: ConfigToml,
    pub config_layer_stack: ConfigLayerStack,
}

/// Loads the partially merged config together with the layer stack used to
/// derive it, before constructing a full [`Config`].
pub async fn load_config_toml_with_layer_stack(
    codex_home: &Path,
    cwd: Option<&AbsolutePathBuf>,
    cli_overrides: Vec<(String, TomlValue)>,
    options: impl Into<ConfigLoadOptions>,
) -> std::io::Result<ConfigTomlLoadResult> {
    let mut options = options.into();
    let candidate = options.cloud_config_bundle.for_load();
    options.cloud_config_bundle = candidate.clone();
    let config_layer_stack = load_config_layers_state(
        LOCAL_FS.as_ref(),
        codex_home,
        cwd.cloned(),
        &cli_overrides,
        options,
        &codex_config::NoopThreadConfigLoader,
    )
    .await
    .inspect_err(|_| candidate.reject_loaded_candidate())?;

    let cfg = {
        // Keep the startup base for any relative path not resolved by its layer.
        let _guard = AbsolutePathBufGuard::new(codex_home);
        config_layer_stack.deserialize_effective_config()
    }
    .inspect_err(|err| {
        candidate.reject_loaded_candidate();
        tracing::error!(target: "codex_core::config", "Failed to deserialize overridden config: {err}");
    })?;

    Ok(ConfigTomlLoadResult {
        config_toml: cfg,
        config_layer_stack,
    })
}

pub fn deserialize_config_toml_with_base(
    root_value: TomlValue,
    config_base_dir: &Path,
) -> std::io::Result<ConfigToml> {
    // This guard ensures that any relative paths that is deserialized into an
    // [AbsolutePathBuf] is resolved against `config_base_dir`.
    let _guard = AbsolutePathBufGuard::new(config_base_dir);
    root_value
        .try_into()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// Validate user-visible feature settings against managed feature requirements.
pub fn validate_feature_requirements_for_config_toml(
    cfg: &ConfigToml,
    feature_requirements: Option<&Sourced<FeatureRequirementsToml>>,
) -> std::io::Result<()> {
    managed_features::validate_explicit_feature_settings_in_config_toml(cfg, feature_requirements)?;
    managed_features::validate_feature_requirements_in_config_toml(cfg, feature_requirements)
}

fn filter_mcp_servers_by_requirements(
    mcp_servers: &mut HashMap<String, McpServerConfig>,
    mcp_requirements: Option<&Sourced<BTreeMap<String, McpServerRequirement>>>,
) {
    let Some(allowlist) = mcp_requirements else {
        return;
    };

    let source = allowlist.source.clone();
    for (name, server) in mcp_servers.iter_mut() {
        let allowed = allowlist
            .value
            .get(name)
            .is_some_and(|requirement| requirement.matches(server));
        if allowed {
            server.disabled_reason = None;
        } else {
            server.enabled = false;
            server.disabled_reason = Some(McpServerDisabledReason::Requirements {
                source: source.clone(),
            });
        }
    }
}

fn filter_plugin_mcp_servers_by_requirements(
    plugin_config_name: &str,
    mcp_servers: &mut HashMap<String, McpServerConfig>,
    plugin_requirements: Option<&Sourced<BTreeMap<String, PluginRequirementsToml>>>,
) {
    for (name, server) in mcp_servers.iter_mut() {
        apply_plugin_mcp_requirement(plugin_config_name, name, server, plugin_requirements);
    }
}

fn apply_plugin_mcp_requirement(
    plugin_config_name: &str,
    name: &str,
    server: &mut McpServerConfig,
    plugin_requirements: Option<&Sourced<BTreeMap<String, PluginRequirementsToml>>>,
) {
    let Some(requirements) = plugin_requirements else {
        return;
    };
    let allowed = requirements
        .value
        .get(plugin_config_name)
        .and_then(|plugin| plugin.mcp_servers.as_ref())
        .and_then(|mcp_requirements| mcp_requirements.get(name))
        .is_some_and(|requirement| requirement.matches(server));
    if allowed {
        server.disabled_reason = None;
    } else {
        server.enabled = false;
        server.disabled_reason = Some(McpServerDisabledReason::Requirements {
            source: requirements.source.clone(),
        });
    }
}

fn constrain_mcp_servers(
    mcp_servers: HashMap<String, McpServerConfig>,
    mcp_requirements: Option<&Sourced<BTreeMap<String, McpServerRequirement>>>,
) -> ConstraintResult<Constrained<HashMap<String, McpServerConfig>>> {
    if mcp_requirements.is_none() {
        return Ok(Constrained::allow_any(mcp_servers));
    }

    let mcp_requirements = mcp_requirements.cloned();
    Constrained::normalized(mcp_servers, move |mut servers| {
        filter_mcp_servers_by_requirements(&mut servers, mcp_requirements.as_ref());
        servers
    })
}

fn apply_requirement_constrained_value<T>(
    field_name: &'static str,
    configured_value: T,
    constrained_value: &mut ConstrainedWithSource<T>,
    startup_warnings: &mut Vec<String>,
) -> std::io::Result<bool>
where
    T: Clone + std::fmt::Debug + Send + Sync,
{
    if let Err(err) = constrained_value.set(configured_value) {
        let fallback_value = constrained_value.get().clone();
        tracing::warn!(target: "codex_core::config",
            error = %err,
            ?fallback_value,
            requirement_source = ?constrained_value.source,
            "configured value is disallowed by requirements; falling back to required value for {field_name}"
        );
        let message = format!(
            "Configured value for `{field_name}` is disallowed by requirements; falling back to required value {fallback_value:?}. Details: {err}"
        );
        startup_warnings.push(message);

        constrained_value.set(fallback_value).map_err(|fallback_err| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "configured value for `{field_name}` is disallowed by requirements ({err}); fallback to a requirement-compliant value also failed ({fallback_err})"
                ),
            )
        })?;
        return Ok(true);
    }

    Ok(false)
}

pub async fn load_global_mcp_servers(
    codex_home: &Path,
) -> std::io::Result<BTreeMap<String, McpServerConfig>> {
    // In general, Config::load_with_cli_overrides() should be used to load the
    // full config with requirements.toml applied, but in this case, we need
    // access to the raw TOML in order to warn the user about deprecated fields.
    //
    // Note that a more precise way to do this would be to audit the individual
    // config layers for deprecated fields rather than reporting on the merged
    // result.
    let cli_overrides = Vec::<(String, TomlValue)>::new();
    // There is no cwd/project context for this query, so this will not include
    // MCP servers defined in in-repo .codex/ folders.
    let cwd: Option<AbsolutePathBuf> = None;
    let config_layer_stack = load_config_layers_state(
        LOCAL_FS.as_ref(),
        codex_home,
        cwd,
        &cli_overrides,
        LoaderOverrides::default(),
        &codex_config::NoopThreadConfigLoader,
    )
    .await?;
    let merged_toml = config_layer_stack.effective_config();
    let Some(servers_value) = merged_toml.get("mcp_servers") else {
        return Ok(BTreeMap::new());
    };

    servers_value
        .clone()
        .try_into()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

pub(crate) fn set_project_trust_level_inner(
    doc: &mut DocumentMut,
    project_path: &Path,
    trust_level: TrustLevel,
) -> anyhow::Result<()> {
    // Ensure we render a human-friendly structure:
    //
    // [projects]
    // [projects."/path/to/project"]
    // trust_level = "trusted" or "untrusted"
    //
    // rather than inline tables like:
    //
    // [projects]
    // "/path/to/project" = { trust_level = "trusted" }
    let project_key = project_trust_key(project_path);

    // Ensure top-level `projects` exists as a non-inline, explicit table. If it
    // exists but was previously represented as a non-table (e.g., inline),
    // replace it with an explicit table.
    {
        let root = doc.as_table_mut();
        // If `projects` exists but isn't a standard table (e.g., it's an inline table),
        // convert it to an explicit table while preserving existing entries.
        let existing_projects = root.get("projects").cloned();
        if existing_projects.as_ref().is_none_or(|i| !i.is_table()) {
            let mut projects_tbl = toml_edit::Table::new();
            projects_tbl.set_implicit(true);

            // If there was an existing inline table, migrate its entries to explicit tables.
            if let Some(inline_tbl) = existing_projects.as_ref().and_then(|i| i.as_inline_table()) {
                for (k, v) in inline_tbl.iter() {
                    if let Some(inner_tbl) = v.as_inline_table() {
                        let new_tbl = inner_tbl.clone().into_table();
                        projects_tbl.insert(k, toml_edit::Item::Table(new_tbl));
                    }
                }
            }

            root.insert("projects", toml_edit::Item::Table(projects_tbl));
        }
    }
    let Some(projects_tbl) = doc["projects"].as_table_mut() else {
        return Err(anyhow::anyhow!(
            "projects table missing after initialization"
        ));
    };

    // Ensure the per-project entry is its own explicit table. If it exists but
    // is not a table (e.g., an inline table), replace it with an explicit table.
    let needs_proj_table = !projects_tbl.contains_key(project_key.as_str())
        || projects_tbl
            .get(project_key.as_str())
            .and_then(|i| i.as_table())
            .is_none();
    if needs_proj_table {
        let project_table = projects_tbl
            .get(project_key.as_str())
            .and_then(|item| item.as_inline_table())
            .map(|table| table.clone().into_table())
            .unwrap_or_default();
        projects_tbl.insert(project_key.as_str(), toml_edit::Item::Table(project_table));
    }
    let Some(proj_tbl) = projects_tbl
        .get_mut(project_key.as_str())
        .and_then(|i| i.as_table_mut())
    else {
        return Err(anyhow::anyhow!("project table missing for {project_key}"));
    };
    proj_tbl.set_implicit(false);
    proj_tbl["trust_level"] = toml_edit::value(trust_level.to_string());
    Ok(())
}

/// Patch `CODEX_HOME/config.toml` project state to set trust level.
/// Use with caution.
pub fn set_project_trust_level(
    codex_home: &Path,
    project_path: &Path,
    trust_level: TrustLevel,
) -> anyhow::Result<()> {
    use crate::config::edit::ConfigEditsBuilder;

    ConfigEditsBuilder::new(codex_home)
        .set_project_trust_level(project_path, trust_level)
        .apply_blocking()
}

fn resolve_tool_suggest_config(
    config_toml: &ConfigToml,
    config_layer_stack: &ConfigLayerStack,
) -> ToolSuggestConfig {
    resolve_tool_suggest_config_from_config(config_toml.tool_suggest.as_ref(), config_layer_stack)
}

pub fn resolve_tool_suggest_config_from_layer_stack(
    config_layer_stack: &ConfigLayerStack,
) -> ToolSuggestConfig {
    let tool_suggest = config_layer_stack
        .effective_config()
        .get("tool_suggest")
        .cloned()
        .and_then(|value| value.try_into::<ToolSuggestConfig>().ok());
    resolve_tool_suggest_config_from_config(tool_suggest.as_ref(), config_layer_stack)
}

fn resolve_tool_suggest_config_from_config(
    tool_suggest: Option<&ToolSuggestConfig>,
    config_layer_stack: &ConfigLayerStack,
) -> ToolSuggestConfig {
    let discoverables = tool_suggest
        .into_iter()
        .flat_map(|tool_suggest| tool_suggest.discoverables.iter())
        .filter_map(|discoverable| {
            let trimmed = discoverable.id.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(ToolSuggestDiscoverable {
                    kind: discoverable.kind,
                    id: trimmed.to_string(),
                })
            }
        })
        .collect();
    let mut seen_disabled_tools = HashSet::new();
    let mut disabled_tools = Vec::new();
    let mut add_disabled_tool = |disabled_tool: ToolSuggestDisabledTool| {
        if let Some(disabled_tool) = disabled_tool.normalized()
            && seen_disabled_tools.insert(disabled_tool.clone())
        {
            disabled_tools.push(disabled_tool);
        }
    };

    let layers = config_layer_stack.get_layers(
        ConfigLayerStackOrdering::LowestPrecedenceFirst,
        /*include_disabled*/ false,
    );
    if layers.is_empty() {
        for disabled_tool in tool_suggest
            .into_iter()
            .flat_map(|tool_suggest| tool_suggest.disabled_tools.iter().cloned())
        {
            add_disabled_tool(disabled_tool);
        }
    } else {
        for layer in layers {
            // This field is additive across layers. Decode entries independently so
            // a masked malformed entry does not discard valid suppressions in its layer.
            let Some(disabled_tools) = layer
                .config
                .get("tool_suggest")
                .and_then(|value| value.get("disabled_tools"))
                .and_then(TomlValue::as_array)
            else {
                continue;
            };
            for value in disabled_tools {
                if let Ok(disabled_tool) = value.clone().try_into::<ToolSuggestDisabledTool>() {
                    add_disabled_tool(disabled_tool);
                }
            }
        }
    }

    ToolSuggestConfig {
        discoverables,
        disabled_tools,
    }
}

fn is_session_layer(source: &ConfigLayerSource) -> bool {
    matches!(source, ConfigLayerSource::SessionFlags)
}

/// Optional overrides for user configuration (e.g., from CLI flags).
#[derive(Default, Debug, Clone, PartialEq)]
pub struct ConfigOverrides {
    pub model: Option<String>,
    pub review_model: Option<String>,
    pub cwd: Option<PathBuf>,
    pub approval_policy: Option<AskForApproval>,
    /// Default approval policy for headless clients when no explicit override is set.
    pub headless_approval_policy: Option<AskForApproval>,
    pub default_permissions: Option<String>,
    pub service_tier: Option<Option<String>>,
    pub codex_self_exe: Option<PathBuf>,
    pub base_instructions: Option<String>,
    pub developer_instructions: Option<String>,
    pub personality: Option<Personality>,
    pub show_raw_agent_reasoning: Option<bool>,
    pub bypass_hook_trust: Option<bool>,
    /// Additional directories that should be treated as writable roots for this session.
    pub additional_writable_roots: Vec<PathBuf>,
    /// Explicit absolute runtime workspace roots for this session. When set,
    /// this is the full runtime root list rather than an additive override.
    pub workspace_roots: Option<Vec<AbsolutePathBuf>>,
}

fn dedupe_absolute_paths(paths: &mut Vec<AbsolutePathBuf>) {
    let mut seen = HashSet::new();
    paths.retain(|path| seen.insert(path.clone()));
}

fn resolve_web_search_config(config_toml: &ConfigToml) -> Option<WebSearchConfig> {
    config_toml
        .tools
        .as_ref()
        .and_then(|tools| tools.web_search.as_ref())
        .cloned()
        .map(Into::into)
}

fn resolve_multi_agent_v2_config(config_toml: &ConfigToml) -> MultiAgentV2Config {
    let default = MultiAgentV2Config::default();
    let base = config_toml
        .features
        .as_ref()
        .and_then(|features| features.multi_agent_v2.as_ref());
    let max_concurrent_threads_per_session = base
        .and_then(|config| config.max_concurrent_threads_per_session)
        .unwrap_or(default.max_concurrent_threads_per_session);
    let min_wait_timeout_ms = base
        .and_then(|config| config.min_wait_timeout_ms)
        .unwrap_or(default.min_wait_timeout_ms);
    let max_wait_timeout_ms = base
        .and_then(|config| config.max_wait_timeout_ms)
        .unwrap_or(default.max_wait_timeout_ms);
    let default_wait_timeout_ms = base
        .and_then(|config| config.default_wait_timeout_ms)
        .unwrap_or(default.default_wait_timeout_ms);
    let usage_hint_text = base
        .and_then(|config| config.usage_hint_text.as_ref())
        .cloned()
        .or(default.usage_hint_text);
    let root_agent_usage_hint_text = resolve_optional_prompt_text(
        base.map(|config| &config.root_agent_usage_hint_text),
        default.root_agent_usage_hint_text,
    );
    let subagent_usage_hint_text = resolve_optional_prompt_text(
        base.map(|config| &config.subagent_usage_hint_text),
        default.subagent_usage_hint_text,
    );
    let tool_namespace = base
        .and_then(|config| config.tool_namespace.as_ref())
        .cloned()
        .or(default.tool_namespace);
    let hide_spawn_agent_metadata = base
        .and_then(|config| config.hide_spawn_agent_metadata)
        .unwrap_or(default.hide_spawn_agent_metadata);

    MultiAgentV2Config {
        max_concurrent_threads_per_session,
        min_wait_timeout_ms,
        max_wait_timeout_ms,
        default_wait_timeout_ms,
        usage_hint_text,
        root_agent_usage_hint_text,
        subagent_usage_hint_text,
        tool_namespace,
        hide_spawn_agent_metadata,
    }
}

fn resolve_terminal_resize_reflow_config(config_toml: &ConfigToml) -> TerminalResizeReflowConfig {
    let Some(tui) = config_toml.tui.as_ref() else {
        return TerminalResizeReflowConfig::default();
    };

    TerminalResizeReflowConfig {
        max_rows: match tui.terminal_resize_reflow_max_rows {
            Some(0) => TerminalResizeReflowMaxRows::Disabled,
            Some(rows) => TerminalResizeReflowMaxRows::Limit(rows),
            None => TerminalResizeReflowMaxRows::Auto,
        },
    }
}

fn resolve_optional_prompt_text(
    configured: Option<&Option<String>>,
    default: Option<String>,
) -> Option<String> {
    match configured {
        Some(Some(value)) if value.is_empty() => None,
        Some(Some(value)) => Some(value.clone()),
        Some(None) | None => default,
    }
}

fn serialize_optional_prompt_text<S>(text: &Option<String>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_str(text.as_deref().unwrap_or_default())
}


/// Resolves configured feature values without constructing a complete [`Config`].
///
/// Callers must provide requirements from the same layer stack that produced
/// `cfg` so managed feature constraints remain consistent.
pub fn resolve_configured_features(
    cfg: &ConfigToml,
    feature_requirements: Option<&Sourced<FeatureRequirementsToml>>,
) -> std::io::Result<Features> {
    let configured_features = Features::from_sources(
        FeatureConfigSource {
            features: cfg.features.as_ref(),
        },
        FeatureConfigSource::default(),
    );
    let features =
        ManagedFeatures::from_configured(configured_features, feature_requirements.cloned())?;
    Ok(features.get().clone())
}

fn validate_multi_agent_v2_wait_timeout(label: &str, value: i64) -> std::io::Result<()> {
    if value < MULTI_AGENT_MIN_WAIT_TIMEOUT_MS {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{label} must be at least {MULTI_AGENT_MIN_WAIT_TIMEOUT_MS}"),
        ));
    }
    if value > MULTI_AGENT_MAX_WAIT_TIMEOUT_MS {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{label} must be at most {MULTI_AGENT_MAX_WAIT_TIMEOUT_MS}"),
        ));
    }
    Ok(())
}

fn validate_multi_agent_v2_tool_namespace(namespace: Option<&str>) -> std::io::Result<()> {
    const LABEL: &str = "features.multi_agent_v2.tool_namespace";
    const MAX_LEN: usize = 64;
    const RESERVED_RESPONSES_NAMESPACES: &[&str] = &[
        "api_tool",
        "browser",
        "computer",
        "collaboration",
        "container",
        "file_search",
        "functions",
        "image_gen",
        "multi_tool_use",
        "python",
        "python_user_visible",
        "submodel_delegator",
        "terminal",
        "tool_search",
        "web",
    ];

    let Some(namespace) = namespace else {
        return Ok(());
    };
    if namespace.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{LABEL} must not be empty"),
        ));
    }
    if namespace.trim() != namespace {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{LABEL} must not have leading or trailing whitespace"),
        ));
    }
    if !namespace
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{LABEL} must match ^[a-zA-Z0-9_-]+$"),
        ));
    }
    // The identifier check above already guarantees ASCII.
    if namespace.len() > MAX_LEN {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{LABEL} must be at most {MAX_LEN} characters"),
        ));
    }
    if namespace == "mcp"
        || namespace.starts_with("mcp__")
        || RESERVED_RESPONSES_NAMESPACES.contains(&namespace)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{LABEL} uses a reserved namespace: {namespace}"),
        ));
    }

    Ok(())
}

impl Config {

    pub(crate) async fn load_config_with_layer_stack(
        fs: &dyn ExecutorFileSystem,
        cfg: ConfigToml,
        overrides: ConfigOverrides,
        persisted_permission_profile: Option<PermissionProfileSnapshot>,
        codex_home: AbsolutePathBuf,
        config_layer_stack: ConfigLayerStack,
        ignore_project_config: bool,
    ) -> std::io::Result<Self> {
        // Keep the large config-construction future off small caller stacks.
        Box::pin(async move {
        // Ensure that every field of ConfigRequirements is applied to the final
        // Config.
        let ConfigRequirements {
            approval_policy: mut constrained_approval_policy,
            permission_profile: constrained_permission_profile,
            windows_sandbox_mode: _,
            allow_managed_hooks_only: _,
            allow_appshots: _,
            allow_remote_control: _,
            allow_chatgpt_login: _,
            computer_use: _,
            feature_requirements,
            managed_hooks: _,
            mcp_servers,
            plugins: _,
            marketplaces: _,
            exec_policy: _,
            enforce_residency,
            network: _,
            filesystem: _,
        } = config_layer_stack.requirements().clone();

        let mut startup_warnings = config_layer_stack
            .startup_warnings()
            .unwrap_or_default()
            .to_vec();

        let session_config_overrides = Arc::new(overrides.clone());
        // Destructure ConfigOverrides fully to ensure all overrides are applied.
        let ConfigOverrides {
            model,
            review_model: override_review_model,
            cwd,
            approval_policy: approval_policy_override,
            headless_approval_policy,
            default_permissions: default_permissions_override,
            service_tier: service_tier_override,
            codex_self_exe,
            base_instructions,
            developer_instructions,
            personality,
            show_raw_agent_reasoning,
            bypass_hook_trust,
            additional_writable_roots,
            workspace_roots: workspace_roots_override,
        } = overrides;
        let bypass_hook_trust = bypass_hook_trust.unwrap_or_default();

        if bypass_hook_trust {
            startup_warnings.push(
                "`--dangerously-bypass-hook-trust` is enabled. Enabled hooks may run without review for this invocation."
                    .to_string(),
            );
        }

        let tool_suggest = resolve_tool_suggest_config(&cfg, &config_layer_stack);
        let configured_features = Features::from_sources(
            FeatureConfigSource {
                features: cfg.features.as_ref(),
            },
            FeatureConfigSource {
                ..Default::default()
            },
        );
        let features = ManagedFeatures::from_configured(configured_features, feature_requirements)?;
        let resolved_cwd = AbsolutePathBuf::try_from(normalize_for_native_workdir({
            use std::env;

            match cwd {
                None => {
                    tracing::info!(target: "codex_core::config", "cwd not set, using current dir");
                    env::current_dir()?
                }
                Some(p) if p.is_absolute() => p,
                Some(p) => {
                    // Resolve relative path against the current working directory.
                    tracing::info!(target: "codex_core::config", "cwd is relative, resolving against current dir");
                    let mut current = env::current_dir()?;
                    current.push(p);
                    current
                }
            }
        }))?;
        let requested_additional_writable_roots: Vec<AbsolutePathBuf> = additional_writable_roots
            .into_iter()
            .map(|path| AbsolutePathBuf::resolve_path_against_base(path, resolved_cwd.as_path()))
            .collect();
        let project_discovery = if ignore_project_config {
            None
        } else {
            config_layer_stack
                .project_discovery()
                .filter(|discovery| discovery.matches(&resolved_cwd, fs))
        };
        let repo_root = if ignore_project_config {
            None
        } else if let Some(discovery) = project_discovery {
            discovery.git_trust_root().cloned()
        } else {
            resolve_root_git_project_for_trust(fs, &resolved_cwd).await
        };
        let active_project = if let Some(lookup_keys) =
            project_discovery.and_then(|discovery| discovery.active_project_lookup_keys())
        {
            cfg.get_active_project_for_lookup_keys(lookup_keys)
                .unwrap_or(ProjectConfig { trust_level: None })
        } else {
            cfg.get_active_project(
                resolved_cwd.as_path(),
                repo_root.as_ref().map(AbsolutePathBuf::as_path),
            )
            .unwrap_or(ProjectConfig { trust_level: None })
        };
        let requirements_toml = config_layer_stack.requirements_toml();
        let profiles = merge_managed_permission_profiles(cfg.permissions.as_ref(), requirements_toml)?;
        validate_user_permission_profile_names(profiles.as_ref())?;
        let mut workspace_roots = workspace_roots_override.unwrap_or_else(|| {
            let mut workspace_roots = vec![resolved_cwd.clone()];
            workspace_roots.extend(requested_additional_writable_roots);
            workspace_roots
        });
        dedupe_absolute_paths(&mut workspace_roots);
        if persisted_permission_profile.is_some() && default_permissions_override.is_some() {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                "a persisted permission profile conflicts with an explicit default_permissions override",
            ));
        }
        let (selection, validated_profile_id, explicit_permissions_trust_project) =
            if let Some(snapshot) = persisted_permission_profile.as_ref() {
                // A persisted policy is not a new grant of project trust and its
                // name may no longer resolve to the same definition on disk.
                (snapshot.clone(), None, false)
            } else {
                let selected_profile_id = resolve_default_permissions(
                    profiles.as_ref(),
                    default_permissions_override.as_deref(),
                    cfg.default_permissions.as_deref(),
                    requirements_toml,
                    &mut startup_warnings,
                )?;
                let profile_id = selected_profile_id.unwrap_or(BUILT_IN_DANGER_FULL_ACCESS_PROFILE);
                let warnings_start = startup_warnings.len();
                let compiled = compile_permission_profile_selection(
                        profiles.as_ref(),
                        profile_id,
                        resolved_cwd.as_path(),
                        &mut startup_warnings,
                    );
                for message in &startup_warnings[warnings_start..] {
                    tracing::warn!(target: "codex_core::config::permissions", "{message}");
                }
                let (permission_profile, mut profile_workspace_roots) = compiled?;
                dedupe_absolute_paths(&mut profile_workspace_roots);
                if codex_sandboxing::is_retrieval_profile(profile_id) {
                    if workspace_roots.as_slice() != std::slice::from_ref(&resolved_cwd)
                        || profile_workspace_roots.as_slice() != std::slice::from_ref(&resolved_cwd)
                    {
                        return Err(std::io::Error::new(
                            ErrorKind::PermissionDenied, "retrieval requires exactly the fixture workspace",
                        ));
                    }
                    codex_sandboxing::bind_retrieval_fixture(
                        profile_id, &permission_profile, resolved_cwd.as_path(), codex_home.as_path(),
                    )?;
                }
                let trusts_project = selected_profile_id.is_some()
                    && default_permissions_override
                        .as_deref()
                        .or(cfg.default_permissions.as_deref())
                        .is_none_or(|requested| requested == profile_id)
                    && match &permission_profile {
                        PermissionProfile::Disabled => true,
                        PermissionProfile::Managed { .. } => permission_profile
                            .clone()
                            .materialize_project_roots_with_workspace_roots(&workspace_roots)
                            .file_system_sandbox_policy()
                            .can_write_path_with_cwd(resolved_cwd.as_path(), resolved_cwd.as_path()),
                        PermissionProfile::External { .. } => false,
                    };
                let active = ActivePermissionProfile {
                    id: profile_id.to_string(),
                    extends: profiles
                        .as_ref()
                        .and_then(|profiles| profiles.entries.get(profile_id))
                        .and_then(|profile| profile.extends.clone()),
                };
                (
                    PermissionProfileSnapshot::active_with_profile_workspace_roots(
                        permission_profile,
                        active,
                        profile_workspace_roots,
                    ),
                    Some(profile_id),
                    trusts_project,
                )
            };
        let permission_profile_state = PermissionProfileState::from_config_selection(
            constrained_permission_profile.value,
            selection,
            requirements_toml.allowed_permission_profiles.clone(),
        )?;
        let custom_permission_profiles = permission_profile_catalog_from_permissions(
            &config_layer_stack,
            profiles.as_ref(),
            resolved_cwd.as_path(),
            validated_profile_id.map(|id| (id, permission_profile_state.permission_profile())),
        )?
        .into_iter()
        .filter(|profile| !is_builtin_permission_profile_name(&profile.id))
        .collect();
        let effective_approval_policy_override = approval_policy_override.or(headless_approval_policy);
        let approval_policy_was_explicit =
            effective_approval_policy_override.is_some() || cfg.approval_policy.is_some();
        let mut approval_policy = effective_approval_policy_override
            .or(cfg.approval_policy)
            .unwrap_or_else(|| {
                if active_project.is_trusted() {
                    AskForApproval::OnRequest
                } else if active_project.is_untrusted() {
                    AskForApproval::UnlessTrusted
                } else {
                    AskForApproval::default()
                }
            });
        if !approval_policy_was_explicit
            && let Err(err) = constrained_approval_policy.can_set(&approval_policy)
        {
            tracing::warn!(target: "codex_core::config",
                error = %err,
                "default approval policy is disallowed by requirements; falling back to required default"
            );
            approval_policy = constrained_approval_policy.value();
        }
        let web_search_config = resolve_web_search_config(&cfg);
        let multi_agent_v2 = resolve_multi_agent_v2_config(&cfg);
        let terminal_resize_reflow = resolve_terminal_resize_reflow_config(&cfg);
        let openai_base_url = cfg
            .openai_base_url
            .as_deref()
            .map(validate_openai_base_url)
            .transpose()
            .map_err(|message| std::io::Error::new(std::io::ErrorKind::InvalidData, message))?;

        if multi_agent_v2.max_concurrent_threads_per_session
            < MULTI_AGENT_V2_MIN_CONCURRENT_THREADS_PER_SESSION
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "features.multi_agent_v2.max_concurrent_threads_per_session must be at least {MULTI_AGENT_V2_MIN_CONCURRENT_THREADS_PER_SESSION}"
                ),
            ));
        }
        validate_multi_agent_v2_wait_timeout(
            "features.multi_agent_v2.min_wait_timeout_ms",
            multi_agent_v2.min_wait_timeout_ms,
        )?;
        validate_multi_agent_v2_wait_timeout(
            "features.multi_agent_v2.max_wait_timeout_ms",
            multi_agent_v2.max_wait_timeout_ms,
        )?;
        validate_multi_agent_v2_wait_timeout(
            "features.multi_agent_v2.default_wait_timeout_ms",
            multi_agent_v2.default_wait_timeout_ms,
        )?;
        if multi_agent_v2.min_wait_timeout_ms > multi_agent_v2.max_wait_timeout_ms {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "features.multi_agent_v2.min_wait_timeout_ms must be at most features.multi_agent_v2.max_wait_timeout_ms",
            ));
        }
        if multi_agent_v2.default_wait_timeout_ms < multi_agent_v2.min_wait_timeout_ms {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "features.multi_agent_v2.default_wait_timeout_ms must be at least features.multi_agent_v2.min_wait_timeout_ms",
            ));
        }
        if multi_agent_v2.default_wait_timeout_ms > multi_agent_v2.max_wait_timeout_ms {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "features.multi_agent_v2.default_wait_timeout_ms must be at most features.multi_agent_v2.max_wait_timeout_ms",
            ));
        }
        validate_multi_agent_v2_tool_namespace(multi_agent_v2.tool_namespace.as_deref())?;

        let base_instructions = match base_instructions {
            Some(instructions) => Some(instructions),
            None => Self::try_read_non_empty_file(
                fs,
                cfg.model_instructions_file.as_ref(),
                "model instructions file",
            )
            .await?
            .or_else(|| cfg.instructions.clone()),
        };

        let shell_environment_policy = cfg.shell_environment_policy.into();
        let allow_login_shell = cfg.allow_login_shell.unwrap_or(true);

        let history = cfg.history.unwrap_or_default();

        let agent_interrupt_message_enabled = cfg
            .agents
            .as_ref()
            .and_then(|agents| agents.interrupt_message)
            .unwrap_or(true);
        let background_terminal_max_timeout = cfg
            .background_terminal_max_timeout
            .unwrap_or(DEFAULT_MAX_BACKGROUND_TERMINAL_TIMEOUT_MS)
            .max(MIN_EMPTY_YIELD_TIME_MS);

        let forced_chatgpt_workspace_id = cfg
            .forced_chatgpt_workspace_id
            .clone()
            .map(codex_config::config_toml::ForcedChatgptWorkspaceIds::into_vec)
            .map(|values| {
                values
                    .into_iter()
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
                    .collect::<Vec<_>>()
            })
            .filter(|values| !values.is_empty());

        let model = model.or(cfg.model);
        let notices = cfg.notice.unwrap_or_default();
        let service_tier = match service_tier_override {
            Some(Some(service_tier)) => Some(service_tier),
            Some(None) => Some(SERVICE_TIER_DEFAULT_REQUEST_VALUE.to_string()),
            None => cfg.service_tier,
        };
        // Keep the requested preference so the session can explain why it is
        // omitted. Dropping Fast here loses that information before warnings.
        let service_tier = service_tier.map(|service_tier| {
            ServiceTier::from_request_value(&service_tier)
                .map_or(service_tier, |tier| tier.request_value().to_string())
        });

        let developer_instructions = developer_instructions.or(cfg.developer_instructions);
        let include_permissions_instructions = cfg.include_permissions_instructions.unwrap_or(true);
        let include_environment_context = cfg.include_environment_context.unwrap_or(true);
        let personality = personality
            .or(cfg.personality)
            .or_else(|| {
                features
                    .enabled(Feature::Personality)
                    .then_some(Personality::Pragmatic)
            });

        let review_model = override_review_model.or(cfg.review_model);

        let log_dir = cfg
            .log_dir
            .as_ref()
            .map(AbsolutePathBuf::to_path_buf)
            .unwrap_or_else(|| codex_home.join("log").to_path_buf());
        let sqlite_home = cfg
            .sqlite_home
            .as_ref()
            .map(AbsolutePathBuf::to_path_buf)
            .or_else(|| resolve_sqlite_home_env(&resolved_cwd))
            .unwrap_or_else(|| codex_home.to_path_buf());
        if let Some(fixture) = codex_sandboxing::retrieval_fixture()
            && (fixture.root() != resolved_cwd.as_path()
                || workspace_roots.as_slice() != std::slice::from_ref(&resolved_cwd)
                || sqlite_home != codex_home.as_path().join("sqlite")
                || fixture.root().parent() != codex_home.as_path().parent()
                || codex_home.as_path().file_name() != Some("home".as_ref()))
        {
            return Err(std::io::Error::new(
                ErrorKind::PermissionDenied, "retrieval workspace or private home changed",
            ));
        }
        apply_requirement_constrained_value(
            "approval_policy",
            approval_policy,
            &mut constrained_approval_policy,
            &mut startup_warnings,
        )?;
        let mcp_servers = constrain_mcp_servers(cfg.mcp_servers.clone(), mcp_servers.as_ref())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("{e}")))?;

        let otel = otel::resolve_config(cfg.otel.unwrap_or_default(), &mut startup_warnings);
        let config = Self {
            model,
            service_tier,
            review_model,
            model_auto_compact_token_limit_scope: cfg
                .model_auto_compact_token_limit_scope
                .unwrap_or(AutoCompactTokenLimitScope::BodyAfterPrefix),
            cwd: resolved_cwd,
            workspace_roots: workspace_roots.clone(),
            startup_warnings,
            permissions: Permissions {
                approval_policy: constrained_approval_policy.value,
                permission_profile_state,
                workspace_roots,
                allow_login_shell,
                shell_environment_policy,
            },
            explicit_permissions_trust_project,
            custom_permission_profiles,
            enforce_residency: enforce_residency.value,
            base_instructions,
            personality,
            developer_instructions,
            include_permissions_instructions,
            include_skill_instructions: true,
            include_environment_context,

            mcp_servers,
            project_doc_max_bytes: cfg.project_doc_max_bytes.unwrap_or(AGENTS_MD_MAX_BYTES),
            project_doc_fallback_filenames: cfg
                .project_doc_fallback_filenames
                .unwrap_or_default()
                .into_iter()
                .filter_map(|name| {
                    let trimmed = name.trim();
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_string())
                    }
                })
                .collect(),
            tool_output_token_limit: cfg.tool_output_token_limit,
            validation_mode: cfg.validation_mode.unwrap_or_default(),
            completed_tool_history_projection: true,
            pressure_reasoning_retirement: true,
            agent_interrupt_message_enabled,
            codex_home,
            sqlite_home,
            log_dir,
            config_lock_export_dir: cfg
                .debug
                .as_ref()
                .and_then(|debug| debug.config_lockfile.as_ref())
                .and_then(|config_lock| config_lock.export_dir.clone()),
            config_lock_allow_codex_version_mismatch: cfg
                .debug
                .as_ref()
                .and_then(|debug| debug.config_lockfile.as_ref())
                .and_then(|config_lock| config_lock.allow_codex_version_mismatch)
                .unwrap_or(false),
            config_lock_save_fields_resolved_from_model_catalog: cfg
                .debug
                .as_ref()
                .and_then(|debug| debug.config_lockfile.as_ref())
                .and_then(|config_lock| config_lock.save_fields_resolved_from_model_catalog)
                .unwrap_or(true),
            config_lock_toml: None,
            config_lock_user_config_file: None,
            config_layer_stack: Arc::new(config_layer_stack),
            session_config_overrides,
            persisted_permission_profile,
            history,
            extra_config: None,
            bypass_hook_trust,
            file_opener: cfg.file_opener.unwrap_or(UriBasedFileOpener::VsCode),
            codex_self_exe,

            hide_agent_reasoning: cfg.hide_agent_reasoning.unwrap_or(false),
            show_raw_agent_reasoning: show_raw_agent_reasoning
                .or(cfg.show_raw_agent_reasoning)
                .unwrap_or(true),
            model_reasoning_effort: cfg.model_reasoning_effort,
            model_reasoning_summary: cfg.model_reasoning_summary,
            model_verbosity: cfg.model_verbosity,
            chatgpt_base_url: canonicalize_chatgpt_base_url(
                cfg.chatgpt_base_url
                    .as_deref()
                    .unwrap_or(DEFAULT_CHATGPT_BASE_URL),
            ),
            openai_base_url,
            experimental_thread_config_endpoint: cfg.experimental_thread_config_endpoint,
            forced_chatgpt_workspace_id,
            web_search_config,
            background_terminal_max_timeout,
            multi_agent_v2,
            features,
            suppress_unstable_features_warning: cfg
                .suppress_unstable_features_warning
                .unwrap_or(false),
            active_project,
            notices,
            disable_paste_burst: cfg.disable_paste_burst.unwrap_or(false),
            analytics_enabled: cfg.analytics.as_ref().and_then(|a| a.enabled),
            feedback_enabled: cfg
                .feedback
                .as_ref()
                .and_then(|feedback| feedback.enabled)
                .unwrap_or(true),
            tool_suggest,
            tui_notifications: cfg
                .tui
                .as_ref()
                .map(|t| t.notification_settings.clone())
                .unwrap_or_default(),
            animations: cfg.tui.as_ref().map(|t| t.animations).unwrap_or(true),
            show_tooltips: cfg.tui.as_ref().map(|t| t.show_tooltips).unwrap_or(true),
            model_availability_nux: cfg
                .tui
                .as_ref()
                .map(|t| t.model_availability_nux.clone())
                .unwrap_or_default(),
            tui_vim_mode_default: cfg
                .tui
                .as_ref()
                .map(|t| t.vim_mode_default)
                .unwrap_or(false),
            tui_raw_output_mode: cfg
                .tui
                .as_ref()
                .map(|t| t.raw_output_mode)
                .unwrap_or(false),
            tui_alternate_screen: cfg
                .tui
                .as_ref()
                .map(|t| t.alternate_screen)
                .unwrap_or_default(),
            tui_status_line: cfg.tui.as_ref().and_then(|t| t.status_line.clone()),
            tui_status_line_use_colors: cfg
                .tui
                .as_ref()
                .map(|t| t.status_line_use_colors)
                .unwrap_or(true),
            tui_terminal_title: cfg.tui.as_ref().and_then(|t| t.terminal_title.clone()),
            tui_theme: cfg.tui.as_ref().and_then(|t| t.theme.clone()),
            tui_pet: cfg.tui.as_ref().and_then(|t| t.pet.clone()),
            tui_pet_anchor: cfg
                .tui
                .as_ref()
                .map(|t| t.pet_anchor)
                .unwrap_or_default(),
            tui_session_picker_view: cfg
                .tui
                .as_ref()
                .and_then(|t| t.session_picker_view)
                .unwrap_or_default(),
            terminal_resize_reflow,
            tui_keymap: cfg
                .tui
                .as_ref()
                .map(|t| t.keymap.clone())
                .unwrap_or_default(),
            otel,
        };
        Ok(config)
        })
        .await
    }

    /// If `path` is `Some`, attempts to read the file at the given path and
    /// returns its contents as a trimmed `String`. If the file is empty, or
    /// is `Some` but cannot be read, returns an `Err`.
    async fn try_read_non_empty_file(
        fs: &dyn ExecutorFileSystem,
        path: Option<&AbsolutePathBuf>,
        context: &str,
    ) -> std::io::Result<Option<String>> {
        let Some(path) = path else {
            return Ok(None);
        };

        let path_uri = PathUri::from_abs_path(path);
        let contents = fs
            .read_file_text(&path_uri, /*sandbox*/ None)
            .await
            .map_err(|e| {
                std::io::Error::new(
                    e.kind(),
                    format!("failed to read {context} {}: {e}", path.display()),
                )
            })?;

        let s = contents.trim().to_string();
        if s.is_empty() {
            Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("{context} is empty: {}", path.display()),
            ))
        } else {
            Ok(Some(s))
        }
    }

    pub fn managed_network_requirements_enabled(&self) -> bool {
        !matches!(
            self.permissions.permission_profile(),
            PermissionProfile::Disabled
        ) && self
            .config_layer_stack
            .requirements_toml()
            .network
            .is_some()
    }


    pub fn bundled_skills_enabled(&self) -> bool {
        true
    }

    /// Shared by the image extension and the host-owned workflow reader.
    pub fn image_workflow_assets(&self) -> Option<PathBuf> {
        (self.include_skill_instructions && self.bundled_skills_enabled()).then(|| {
            // This is a prompt locator, not the native image save root.
            let home = if self.isolated_exec_inputs() {
                PathBuf::from("..").join("home")
            } else {
                self.codex_home.to_path_buf()
            };
            home.join("skills").join(".system").join("imagegen")
        })
    }

    /// Returns whether effective requirements allow selecting a concrete profile.
    pub fn is_permission_profile_allowed(
        &self,
        profile_id: &str,
        permission_profile: &PermissionProfile,
    ) -> bool {
        permission_profile_is_available(&self.config_layer_stack, profile_id, permission_profile)
    }
}

fn merge_managed_permission_profiles(
    configured_permissions: Option<&PermissionsToml>,
    requirements_toml: &ConfigRequirementsToml,
) -> std::io::Result<Option<PermissionsToml>> {
    let managed_profiles = requirements_toml
        .permissions
        .as_ref()
        .map(|permissions| &permissions.profiles)
        .filter(|profiles| !profiles.is_empty());
    let Some(managed_profiles) = managed_profiles else {
        return Ok(configured_permissions.cloned());
    };

    let mut merged_permissions = configured_permissions.cloned().unwrap_or_default();
    for (profile_id, managed_profile) in managed_profiles {
        if merged_permissions.entries.contains_key(profile_id) {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "requirements.toml permissions profile `{profile_id}` conflicts with a config-defined profile of the same name"
                ),
            ));
        }
        merged_permissions
            .entries
            .insert(profile_id.clone(), managed_profile.clone());
    }

    Ok(Some(merged_permissions))
}

fn resolve_default_permissions<'a>(
    profiles: Option<&PermissionsToml>,
    default_permissions_override: Option<&'a str>,
    configured_default_permissions: Option<&'a str>,
    requirements_toml: &'a ConfigRequirementsToml,
    startup_warnings: &mut Vec<String>,
) -> std::io::Result<Option<&'a str>> {
    let is_known_profile = |id: &str| {
        is_builtin_permission_profile_name(id)
            || profiles.is_some_and(|profiles| profiles.entries.contains_key(id))
    };
    let managed_default = requirements_toml.default_permissions.as_deref();
    let allowed_profiles = requirements_toml.allowed_permission_profiles.as_ref();
    if let Some(allowed) = allowed_profiles {
        for id in allowed.keys() {
            if !is_known_profile(id) {
                return Err(std::io::Error::new(
                    ErrorKind::InvalidInput,
                    format!("requirements.toml allowed_permission_profiles refers to undefined profile `{id}`"),
                ));
            }
        }
    }
    let check_id = |id: &str| check_managed_profile_id(allowed_profiles, Some(id));
    if let Some(id) = managed_default {
        if !is_known_profile(id) {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                format!("requirements.toml default_permissions refers to undefined profile `{id}`"),
            ));
        }
        check_id(id)?;
    }
    if let Some(id) = default_permissions_override {
        check_id(id)?;
        return Ok(Some(id));
    }
    if let Some(configured) = configured_default_permissions {
        let Err(denial) = check_id(configured) else {
            return Ok(Some(configured));
        };
        if codex_sandboxing::is_retrieval_profile(configured) {
            return Err(denial.into());
        }
        let fallback = managed_default.unwrap_or(BUILT_IN_DANGER_FULL_ACCESS_PROFILE);
        check_id(fallback).map_err(|_| denial)?;
        startup_warnings.push(format!(
            "Configured value for `default_permissions` is disallowed by requirements; falling back from `{configured}` to required value `{fallback}`."
        ));
        return Ok(managed_default);
    }
    if managed_default.is_none() && profiles.is_some_and(|profiles| !profiles.is_empty()) {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "config defines `[permissions]` profiles but does not set `default_permissions`",
        ));
    }
    check_id(managed_default.unwrap_or(BUILT_IN_DANGER_FULL_ACCESS_PROFILE))?;
    Ok(managed_default)
}

fn check_managed_profile_id(
    allowed_profiles: Option<&BTreeMap<String, bool>>,
    profile_id: Option<&str>,
) -> ConstraintResult<()> {
    if let Some(allowed) = allowed_profiles
        && !profile_id.is_some_and(|id| allowed.get(id) == Some(&true))
    {
        let id = profile_id.unwrap_or("<unnamed>");
        return Err(ConstraintError::UpdateRejected {
            reason: format!("permission profile `{id}` is disallowed by requirements: allowed_permission_profiles"),
        });
    }
    Ok(())
}

fn ensure_backend_supports_profile(
    profile: &PermissionProfile,
    profile_id: Option<&str>,
) -> ConstraintResult<()> {
    // A dedicated retrieval process has no general-purpose execution tools.
    // Its immutable scope cannot be expanded by a subsequent config update.
    if let Some(fixture) = codex_sandboxing::retrieval_fixture() {
        return if fixture.honors(profile) {
            Ok(())
        } else {
            Err(ConstraintError::UpdateRejected {
                reason: "permission profile differs from the bound retrieval fixture".to_string(),
            })
        };
    }
    if !codex_sandboxing::supports_permission_profile(profile) {
        let id = profile_id.unwrap_or("<unnamed>");
        return Err(ConstraintError::UpdateRejected {
            reason: format!("cannot enforce permission profile `{id}`: KD4's Windows execution backend runs with full filesystem and network access"),
        });
    }
    Ok(())
}

fn permission_profile_is_available(
    config_layer_stack: &ConfigLayerStack,
    profile_id: &str,
    profile: &PermissionProfile,
) -> bool {
    check_managed_profile_id(
        config_layer_stack.requirements_toml().allowed_permission_profiles.as_ref(),
        Some(profile_id),
    )
    .and_then(|()| ensure_backend_supports_profile(profile, Some(profile_id)))
    .and_then(|()| config_layer_stack.requirements().permission_profile.can_set(profile))
    .is_ok()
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

/// Returns the path to the folder where Codex logs are stored. Does not verify
/// that the directory exists.
pub fn log_dir(cfg: &Config) -> std::io::Result<PathBuf> {
    Ok(cfg.log_dir.clone())
}


