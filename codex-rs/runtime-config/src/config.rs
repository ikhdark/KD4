use codex_config::ConfigLayerStack;
use codex_config::ConfigLayerStackOrdering;
use codex_config::ManagedAuthPolicy;
use codex_config::ProfileV2Name;
use codex_config::ResidencyRequirement;
use codex_config::config_toml::ConfigLockfileToml;
use codex_config::config_toml::ConfigToml;
use codex_config::config_toml::DEFAULT_PROJECT_DOC_MAX_BYTES;
use codex_config::config_toml::ProjectConfig;
use codex_config::types::History;
use codex_config::types::McpServerConfig;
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
use codex_core_plugins::PluginsConfigInput;
use codex_features::Feature;
use codex_http_client::HttpClientFactory;
use codex_login::AuthManagerConfig;
use codex_login::AuthRouteConfig;
use codex_models_manager::ModelsManagerConfig;
use codex_protocol::config_types::AltScreenMode;
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::config_types::Personality;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::config_types::TrustLevel;
use codex_protocol::config_types::Verbosity;
use codex_protocol::config_types::WebSearchConfig;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::validation::ValidationMode;
pub use codex_thread_store::ExtraConfig;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use toml::Value as TomlValue;

mod agent_execution_guidance;
pub mod edit;
mod loading;
mod managed_features;
mod mcp;
mod multi_agent_v2;
mod otel;
mod permission_profile_catalog;
mod permissions;
mod resolution;
pub use resolution::validate_runtime_settings;
mod resolved_permission_profile;
mod runtime_permissions;
pub use codex_config::ConfigLoadOptions;
pub use codex_config::Constrained;
pub use codex_config::ConstraintError;
pub use codex_config::ConstraintResult;
pub use codex_config::LoaderOverrides;
pub use loading::ConfigBuilder;
pub use loading::ConfigOverrides;
pub use loading::ConfigTomlLoadResult;
pub use loading::deserialize_config_toml_with_base;
pub use loading::load_config_toml_with_layer_stack;
pub use managed_features::ManagedFeatures;
pub use managed_features::resolve_configured_features;
pub use managed_features::validate_feature_requirements_for_config_toml;
pub use mcp::load_global_mcp_servers;
pub use multi_agent_v2::MultiAgentV2Config;
pub use permission_profile_catalog::PermissionProfileCatalogEntry;
pub use permission_profile_catalog::permission_profile_catalog;
pub(crate) use permissions::is_builtin_permission_profile_name;
pub use resolved_permission_profile::PermissionProfileSnapshot;
pub use resolved_permission_profile::PermissionProfileState;
pub use runtime_permissions::Permissions;
use runtime_permissions::check_managed_profile_id;
use runtime_permissions::ensure_backend_supports_profile;
use runtime_permissions::merge_managed_permission_profiles;
use runtime_permissions::permission_profile_is_available;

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

/// Returns the path to the folder where Codex logs are stored. Does not verify
/// that the directory exists.
pub fn log_dir(cfg: &Config) -> std::io::Result<PathBuf> {
    Ok(cfg.log_dir.clone())
}


