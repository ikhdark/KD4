//! Schema-heavy configuration TOML types used by Codex.

mod endpoints;
mod project_lookup;

pub use self::endpoints::DEFAULT_CHATGPT_BASE_URL;
pub use self::endpoints::canonicalize_chatgpt_base_url;
pub use self::endpoints::validate_openai_base_url;
use std::collections::HashMap;

use crate::HooksToml;
use crate::types::AnalyticsConfigToml;
use crate::types::AppsConfigToml;
use crate::types::MarketplaceConfig;
use crate::types::McpServerConfig;
use crate::types::OtelConfigToml;
use crate::types::PluginConfig;
use crate::types::ShellEnvironmentPolicyToml;
use crate::types::WindowsToml;
use codex_features::FeaturesToml;
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::config_types::Personality;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::config_types::TrustLevel;
use codex_protocol::config_types::Verbosity;
use codex_protocol::config_types::WebSearchToolConfig;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::AskForApproval;
use codex_utils_absolute_path::AbsolutePathBuf;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::de::Error as SerdeError;
use serde_json::Value as JsonValue;
use toml::Value as TomlValue;
pub(crate) use project_lookup::ProjectLookup;
pub(crate) use project_lookup::normalize_project_lookup_key;
pub(crate) use project_lookup::normalized_project_lookup_keys;

// Decoded tables get these through serde; `ConfigToml::default()` leaves the
// fields empty, so resolution applies the same values.
pub const DEFAULT_PROJECT_DOC_MAX_BYTES: usize = 32 * 1024;
pub const DEFAULT_ALLOW_LOGIN_SHELL: bool = true;
pub const DEFAULT_HIDE_AGENT_REASONING: bool = false;
pub const DEFAULT_SHOW_RAW_AGENT_REASONING: bool = true;

const fn default_allow_login_shell() -> Option<bool> {
    Some(DEFAULT_ALLOW_LOGIN_SHELL)
}

const fn default_project_doc_max_bytes() -> Option<usize> {
    Some(DEFAULT_PROJECT_DOC_MAX_BYTES)
}

const fn default_hide_agent_reasoning() -> Option<bool> {
    Some(DEFAULT_HIDE_AGENT_REASONING)
}

const fn default_show_raw_agent_reasoning() -> Option<bool> {
    Some(DEFAULT_SHOW_RAW_AGENT_REASONING)
}

/// The ChatGPT workspaces that may log in: one workspace ID, or a list of them.
#[derive(Serialize, Debug, Clone, PartialEq, JsonSchema)]
#[serde(untagged)]
pub enum ForcedChatgptWorkspaceIds {
    Single(String),
    Multiple(Vec<String>),
}

impl ForcedChatgptWorkspaceIds {
    pub fn into_vec(self) -> Vec<String> {
        match self {
            Self::Single(value) => vec![value],
            Self::Multiple(values) => values,
        }
    }
}

impl<'de> Deserialize<'de> for ForcedChatgptWorkspaceIds {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Single(String),
            Multiple(Vec<String>),
        }

        match Repr::deserialize(deserializer)? {
            Repr::Single(value) if value.contains(',') => Err(D::Error::custom(
                "forced_chatgpt_workspace_id must be a single workspace ID string or a TOML list \
of strings; comma-separated strings are not supported. Use \
`forced_chatgpt_workspace_id = [\"123e4567-e89b-42d3-a456-426614174000\", \
\"123e4567-e89b-42d3-a456-426614174001\"]` instead.",
            )),
            Repr::Single(value) => Ok(Self::Single(value)),
            Repr::Multiple(values) => Ok(Self::Multiple(values)),
        }
    }
}

pub const CURRENT_CONFIG_VERSION: u32 = 1;

#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema)]
#[serde(transparent)]
pub struct ConfigVersion(pub u32);

impl Default for ConfigVersion {
    fn default() -> Self {
        Self(CURRENT_CONFIG_VERSION)
    }
}

impl<'de> Deserialize<'de> for ConfigVersion {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let version = u32::deserialize(deserializer)?;
        if version == CURRENT_CONFIG_VERSION {
            Ok(Self(version))
        } else {
            Err(D::Error::custom(format!(
                "unsupported config_version {version}; this build supports version {CURRENT_CONFIG_VERSION}"
            )))
        }
    }
}

/// Base config deserialized from $CODEX_HOME/config.toml.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfigToml {
    /// Version of the persisted configuration shape. An absent value is the
    /// current version; any other value is rejected.
    #[serde(default)]
    #[schemars(schema_with = "crate::schema::config_version_schema")]
    pub config_version: ConfigVersion,

    /// Optional override of model selection.
    pub model: Option<String>,

    /// Controls whether the model's auto-compaction limit applies to the full
    /// context or only to tokens after the carried prefix in the current window.
    pub model_auto_compact_token_limit_scope: Option<AutoCompactTokenLimitScope>,

    /// Default approval policy for executing commands.
    pub approval_policy: Option<AskForApproval>,

    #[serde(default)]
    pub shell_environment_policy: ShellEnvironmentPolicyToml,

    /// Whether the model may request a login shell for shell-based tools.
    /// Default to `true`
    ///
    /// If `true`, the model may request a login shell (`login = true`), and
    /// omitting `login` defaults to using a login shell.
    /// If `false`, the model can never use a login shell: `login = true`
    /// requests are rejected, and omitting `login` defaults to a non-login
    /// shell.
    #[serde(default = "default_allow_login_shell")]
    pub allow_login_shell: Option<bool>,

    /// Built-in permissions profile to apply. Only `:danger-full-access` can
    /// run.
    pub default_permissions: Option<String>,

    /// Permissions profiles defined in the settings. Loading refuses them.
    #[serde(default)]
    #[schemars(skip)]
    pub permissions: Option<toml::Table>,

    /// Replaces the built-in instructions of the selected model. To add
    /// instructions and keep the built-in ones, use `developer_instructions`.
    pub instructions: Option<String>,

    /// Developer instructions inserted as a `developer` role message.
    #[serde(default)]
    pub developer_instructions: Option<String>,

    /// Whether to inject the `<permissions instructions>` developer block.
    pub include_permissions_instructions: Option<bool>,

    /// Whether to inject the `<environment_context>` user block.
    pub include_environment_context: Option<bool>,

    /// When set, restricts ChatGPT login to one or more workspace identifiers.
    #[serde(default)]
    pub forced_chatgpt_workspace_id: Option<ForcedChatgptWorkspaceIds>,

    /// Definition for MCP servers that Codex can reach out to for tool calls.
    #[serde(default)]
    // Uses the raw MCP input shape (custom deserialization) rather than `McpServerConfig`.
    #[schemars(schema_with = "crate::schema::mcp_servers_schema")]
    pub mcp_servers: HashMap<String, McpServerConfig>,

    /// Maximum combined source bytes to retain from AGENTS.md project docs.
    /// The rendered project-doc payload, including generated provenance and
    /// notices, is separately capped at this value plus 4 KiB.
    #[serde(default = "default_project_doc_max_bytes")]
    pub project_doc_max_bytes: Option<usize>,

    /// Directory where Codex stores the SQLite state DB.
    /// Defaults to a nonblank `$CODEX_SQLITE_HOME` (relative to cwd if not
    /// absolute), otherwise `$CODEX_HOME`.
    pub sqlite_home: Option<AbsolutePathBuf>,

    /// When `true`, the text output of `codex exec` leaves out reasoning. Defaults to `false`.
    #[serde(default = "default_hide_agent_reasoning")]
    pub hide_agent_reasoning: Option<bool>,

    /// When `true`, raw reasoning is sent to clients as it streams, and `codex exec`
    /// prints it instead of the summary. Defaults to `true`.
    #[serde(default = "default_show_raw_agent_reasoning")]
    pub show_raw_agent_reasoning: Option<bool>,

    pub model_reasoning_effort: Option<ReasoningEffort>,
    pub model_reasoning_summary: Option<ReasoningSummary>,
    /// Length of the model's answers (`text.verbosity`). Ignored for models without verbosity support.
    pub model_verbosity: Option<Verbosity>,

    /// Optionally specify a personality for the model
    pub personality: Option<Personality>,

    /// Optional explicit service tier request id for new turns (for example
    /// `default`, `priority`, or `flex`).
    pub service_tier: Option<String>,

    /// Base URL for ChatGPT backend services other than model inference.
    pub chatgpt_base_url: Option<String>,

    /// Loopback endpoint (for example a local scripted test server) that serves
    /// the Codex Responses contract in place of ChatGPT: the `responses`
    /// WebSocket and the `models` catalog under this base. Only `http` or
    /// `https` URLs whose host is a loopback IP address are accepted.
    pub openai_base_url: Option<String>,

    pub projects: Option<HashMap<String, ProjectConfig>>,

    /// Settings for individual tools.
    pub tools: Option<ToolsToml>,

    /// Lifecycle hooks configured inline in TOML plus user-level overrides.
    pub hooks: Option<HooksToml>,

    /// User-level plugin config entries keyed by plugin name.
    #[serde(default)]
    pub plugins: HashMap<String, PluginConfig>,

    /// User-level marketplace entries keyed by marketplace name.
    #[serde(default)]
    pub marketplaces: HashMap<String, MarketplaceConfig>,

    /// Feature switches by name, and the `multi_agent_v2` settings.
    #[serde(default)]
    // Injects known feature keys into the schema and forbids unknown keys.
    #[schemars(schema_with = "crate::schema::features_schema")]
    pub features: Option<FeaturesToml>,

    /// Markers used to detect the project root when searching parent
    /// directories for `.codex` folders. Defaults to [".git"] when unset.
    #[serde(default)]
    pub project_root_markers: Option<Vec<String>>,

    /// Built-in analytics settings. App-server event collection defaults off;
    /// built-in metrics follow the launcher's default. Set `enabled = false` to
    /// disable both. Explicit OTLP metrics exporters are controlled separately.
    pub analytics: Option<AnalyticsConfigToml>,

    /// App (connector) settings. KD4 stores them and returns them to clients; it
    /// does not enforce them.
    #[serde(default)]
    pub apps: Option<AppsConfigToml>,

    /// Opaque desktop settings stored alongside the rest of config.toml.
    // TOML values, because resolving a layer's paths writes this struct back as
    // TOML and a JSON number does not survive that.
    #[serde(default)]
    #[schemars(with = "Option<HashMap<String, JsonValue>>")]
    pub desktop: Option<HashMap<String, TomlValue>>,

    /// OTEL configuration.
    pub otel: Option<OtelConfigToml>,

    /// Settings of the desktop app for Windows. KD4 stores them and does not act on them.
    #[serde(default)]
    pub windows: Option<WindowsToml>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct ProjectConfig {
    pub trust_level: Option<TrustLevel>,
}

impl ProjectConfig {
    pub fn is_trusted(&self) -> bool {
        matches!(self.trust_level, Some(TrustLevel::Trusted))
    }

    pub fn is_untrusted(&self) -> bool {
        matches!(self.trust_level, Some(TrustLevel::Untrusted))
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct ToolsToml {
    /// Operation parameters for `web.run`.
    pub web_search: Option<WebSearchToolConfig>,
}
