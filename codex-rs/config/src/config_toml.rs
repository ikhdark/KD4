//! Schema-heavy configuration TOML types used by Codex.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;

use crate::HooksToml;
use crate::permissions_toml::PermissionsToml;
use crate::types::AnalyticsConfigToml;
use crate::types::AppsConfigToml;
use crate::types::FeedbackConfigToml;
use crate::types::History;
use crate::types::MarketplaceConfig;
use crate::types::McpServerConfig;
use crate::types::Notice;
use crate::types::OtelConfigToml;
use crate::types::PluginConfig;
use crate::types::ShellEnvironmentPolicyToml;
use crate::types::SkillsConfig;
use crate::types::ToolSuggestConfig;
use crate::types::Tui;
use crate::types::UriBasedFileOpener;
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
use codex_protocol::validation::ValidationMode;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::normalize_for_native_workdir;
use codex_utils_absolute_path::normalize_for_path_comparison;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::de::Error as SerdeError;
use serde_json::Value as JsonValue;

pub const DEFAULT_CHATGPT_BASE_URL: &str = "https://chatgpt.com/backend-api";

/// Converts a configured ChatGPT URL into the one internal backend base URL
/// used by all runtime consumers.
pub fn canonicalize_chatgpt_base_url(value: &str) -> String {
    let value = value.trim();
    let Ok(mut url) = url::Url::parse(value) else {
        return value.trim_end_matches('/').to_string();
    };

    let path = url.path().trim_end_matches('/');
    let is_known_chatgpt_alias = url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && matches!(
            url.host_str(),
            Some("chatgpt.com" | "chat.openai.com" | "chatgpt-staging.com")
        )
        && matches!(path, "" | "/backend-api" | "/codex" | "/backend-api/codex");

    if is_known_chatgpt_alias {
        url.set_path("/backend-api");
    } else {
        let path = path.to_string();
        url.set_path(&path);
    }

    let mut canonical = url.to_string();
    if url.path() == "/" && url.query().is_none() && url.fragment().is_none() {
        canonical.pop();
    }
    canonical
}

/// Validates `openai_base_url` and returns its canonical form. Only a loopback
/// IP address can stand in for the ChatGPT Codex service, so account
/// credentials are never sent to another host.
pub fn validate_openai_base_url(value: &str) -> Result<String, String> {
    let url = url::Url::parse(value.trim())
        .map_err(|err| format!("openai_base_url must be an absolute URL: {err}"))?;
    let loopback = match url.host() {
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        Some(url::Host::Domain(_)) | None => false,
    };
    if !matches!(url.scheme(), "http" | "https") || !loopback {
        return Err(
            "openai_base_url must be an http or https URL on a loopback IP address (127.0.0.0/8 or [::1])"
                .to_string(),
        );
    }
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(
            "openai_base_url must not contain user information, a query, or a fragment".to_string(),
        );
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

pub const DEFAULT_PROJECT_DOC_MAX_BYTES: usize = 32 * 1024;

const fn default_allow_login_shell() -> Option<bool> {
    Some(true)
}

fn default_history() -> Option<History> {
    Some(History::default())
}

const fn default_project_doc_max_bytes() -> Option<usize> {
    Some(DEFAULT_PROJECT_DOC_MAX_BYTES)
}

fn default_project_doc_fallback_filenames() -> Option<Vec<String>> {
    Some(Vec::new())
}

const fn default_hide_agent_reasoning() -> Option<bool> {
    Some(false)
}

const fn default_show_raw_agent_reasoning() -> Option<bool> {
    Some(true)
}

/// Backward-compatible shape for ChatGPT workspace login restrictions in config.toml.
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

/// Base config deserialized from ~/.codex/config.toml.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfigToml {
    /// Version of the persisted configuration shape. An absent value is the
    /// current version; any other value is rejected.
    #[serde(default)]
    pub config_version: ConfigVersion,

    /// Optional override of model selection.
    pub model: Option<String>,
    /// Review model override used by the `/review` feature.
    pub review_model: Option<String>,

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

    /// Default permissions profile to apply. Names starting with `:` refer to
    /// built-in profiles; other names are resolved from the `[permissions]`
    /// table.
    pub default_permissions: Option<String>,

    /// Named permissions profiles.
    #[serde(default)]
    pub permissions: Option<PermissionsToml>,

    /// System instructions.
    pub instructions: Option<String>,

    /// Developer instructions inserted as a `developer` role message.
    #[serde(default)]
    pub developer_instructions: Option<String>,

    /// Whether to inject the `<permissions instructions>` developer block.
    pub include_permissions_instructions: Option<bool>,

    /// Whether to inject the `<environment_context>` user block.
    pub include_environment_context: Option<bool>,

    /// Optional path to a file containing model instructions that will override
    /// the built-in instructions for the selected model. Users are STRONGLY
    /// DISCOURAGED from using this field, as deviating from the instructions
    /// sanctioned by Codex will likely degrade model performance.
    pub model_instructions_file: Option<AbsolutePathBuf>,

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

    /// Ordered list of fallback filenames to look for when AGENTS.md is missing.
    #[serde(default = "default_project_doc_fallback_filenames")]
    pub project_doc_fallback_filenames: Option<Vec<String>>,

    /// Token budget applied when storing tool/function outputs in the context manager.
    pub tool_output_token_limit: Option<usize>,

    /// Validation policy marker. Full .5 (`full.5`) is the only accepted value.
    pub validation_mode: Option<ValidationMode>,

    /// Maximum poll window for background terminal output (`manage_process/interact`), in milliseconds.
    /// Default: `300000` (5 minutes).
    pub background_terminal_max_timeout: Option<u64>,

    /// Compatibility settings for legacy command history. KD4 session rollouts are recorded separately.
    #[serde(default = "default_history")]
    pub history: Option<History>,

    /// Directory where Codex stores the SQLite state DB.
    /// Defaults to a nonblank `$CODEX_SQLITE_HOME` (relative to cwd if not
    /// absolute), otherwise `$CODEX_HOME`.
    pub sqlite_home: Option<AbsolutePathBuf>,

    /// Directory where Codex writes log files.
    /// Defaults to `$CODEX_HOME/log`.
    pub log_dir: Option<AbsolutePathBuf>,

    /// Debugging and reproducibility settings.
    pub debug: Option<DebugToml>,

    /// Optional URI-based file opener. If set, local Markdown links in model
    /// output will be hyperlinked using the specified URI scheme.
    pub file_opener: Option<UriBasedFileOpener>,

    /// Collection of settings that are specific to the TUI.
    pub tui: Option<Tui>,

    /// When set to `true`, `AgentReasoning` events will be hidden from the
    /// UI/output. Defaults to `false`.
    #[serde(default = "default_hide_agent_reasoning")]
    pub hide_agent_reasoning: Option<bool>,

    /// When set to `true`, `AgentReasoningRawContentEvent` events will be shown in the UI/output.
    /// Defaults to `true`.
    #[serde(default = "default_show_raw_agent_reasoning")]
    pub show_raw_agent_reasoning: Option<bool>,

    pub model_reasoning_effort: Option<ReasoningEffort>,
    pub model_reasoning_summary: Option<ReasoningSummary>,
    /// Optional verbosity control for GPT-5 models (Responses API `text.verbosity`).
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

    /// Experimental / do not use. When set, app-server fetches thread-scoped
    /// config from a remote service at this endpoint.
    pub experimental_thread_config_endpoint: Option<String>,

    pub projects: Option<HashMap<String, ProjectConfig>>,

    /// Nested tools section for feature toggles
    pub tools: Option<ToolsToml>,

    /// Additional discoverable tools that can be suggested for installation.
    pub tool_suggest: Option<ToolSuggestConfig>,

    /// Agent-related settings (thread limits, etc.).
    pub agents: Option<AgentsToml>,

    /// User-level skill configuration selected by skill name or local SKILL.md path.
    pub skills: Option<SkillsConfig>,

    /// Lifecycle hooks configured inline in TOML plus user-level overrides.
    pub hooks: Option<HooksToml>,

    /// User-level plugin config entries keyed by plugin name.
    #[serde(default)]
    pub plugins: HashMap<String, PluginConfig>,

    /// User-level marketplace entries keyed by marketplace name.
    #[serde(default)]
    pub marketplaces: HashMap<String, MarketplaceConfig>,

    /// Centralized feature flags (new). Prefer this over individual toggles.
    #[serde(default)]
    // Injects known feature keys into the schema and forbids unknown keys.
    #[schemars(schema_with = "crate::schema::features_schema")]
    pub features: Option<FeaturesToml>,

    /// Suppress warnings about unstable (under development) features.
    pub suppress_unstable_features_warning: Option<bool>,

    /// Markers used to detect the project root when searching parent
    /// directories for `.codex` folders. Defaults to [".git"] when unset.
    #[serde(default)]
    pub project_root_markers: Option<Vec<String>>,

    /// Startup update preference retained for compatibility (default `true`).
    /// KD4 CLI does not check at startup; doctor probes independently.
    pub check_for_update_on_startup: Option<bool>,

    /// When true, disables burst-paste detection for typed input entirely.
    /// All characters are inserted as they are received, and no buffering
    /// or placeholder replacement will occur for fast keypress bursts.
    pub disable_paste_burst: Option<bool>,

    /// Built-in analytics settings. Set `enabled = false` under `[analytics]` to
    /// disable built-in analytics (enabled by default). Explicitly configured OTLP
    /// metrics exporters are controlled separately.
    pub analytics: Option<AnalyticsConfigToml>,

    /// Feedback collection settings. Set `enabled = false` under `[feedback]` to
    /// disable feedback collection (enabled by default).
    pub feedback: Option<FeedbackConfigToml>,

    /// Settings for app-specific controls.
    #[serde(default)]
    pub apps: Option<AppsConfigToml>,

    /// Opaque desktop settings stored alongside the rest of config.toml.
    #[serde(default)]
    pub desktop: Option<HashMap<String, JsonValue>>,

    /// OTEL configuration.
    pub otel: Option<OtelConfigToml>,

    /// Empty Windows compatibility table; does not configure permissions.
    #[serde(default)]
    pub windows: Option<WindowsToml>,

    /// Collection of in-product notices (different from notifications)
    /// See [`crate::types::Notice`] for more details
    pub notice: Option<Notice>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct ConfigLockfileToml {
    pub version: u32,
    pub codex_version: String,

    /// Replayable effective config captured in the lockfile.
    pub config: ConfigToml,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct DebugToml {
    pub config_lockfile: Option<DebugConfigLockToml>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct DebugConfigLockToml {
    /// Directory where Codex writes effective session config lock files.
    pub export_dir: Option<AbsolutePathBuf>,

    /// Lockfile to replay as the authoritative effective config.
    pub load_path: Option<AbsolutePathBuf>,

    /// Allow replaying a lock generated by a different Codex version.
    pub allow_codex_version_mismatch: Option<bool>,

    /// Save fields resolved from the model catalog/session configuration.
    pub save_fields_resolved_from_model_catalog: Option<bool>,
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

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct AgentsToml {
    /// Whether to record a model-visible message when an agent turn is interrupted.
    /// Defaults to true.
    pub interrupt_message: Option<bool>,

    /// User-defined role declarations keyed by role name.
    ///
    /// Example:
    /// ```toml
    /// [agents.researcher]
    /// description = "Research-focused role."
    /// config_file = "./agents/researcher.toml"
    /// nickname_candidates = ["Herodotus", "Ibn Battuta"]
    /// ```
    #[serde(default, flatten)]
    pub roles: BTreeMap<String, AgentRoleToml>,
}

pub const DEFAULT_AGENT_ROLE_NAME: &str = "default";
pub const DEFAULT_AGENT_ROLE_DESCRIPTION: &str = "Default agent.";

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct AgentRoleToml {
    /// Human-facing role documentation.
    /// A new custom role must supply a non-blank description inline or in its
    /// referenced role file. Overrides may inherit it from a lower-precedence
    /// declaration or from the built-in default role.
    pub description: Option<String>,

    /// Path to a role-specific config layer.
    /// Relative paths are resolved relative to the `config.toml` that defines them.
    pub config_file: Option<AbsolutePathBuf>,

    /// Candidate nicknames for agents spawned with this role.
    pub nickname_candidates: Option<Vec<String>>,
}
impl ConfigToml {
    /// Resolves the cwd to an existing project, or returns None if ConfigToml
    /// does not contain a project corresponding to cwd or the resolved git repo
    /// root for cwd.
    pub fn get_active_project(
        &self,
        resolved_cwd: &Path,
        repo_root: Option<&Path>,
    ) -> Option<ProjectConfig> {
        let projects = self.active_project_map()?;
        let mut lookup_keys = normalized_project_lookup_keys(resolved_cwd);
        if let Some(project) = lookup_keys.first().and_then(|key| projects.get(key)) {
            return Some(project.clone());
        }
        if let Some(repo_root) = repo_root {
            lookup_keys.extend(normalized_project_lookup_keys(repo_root));
        }
        find_project_for_lookup_keys(projects, &lookup_keys).cloned()
    }

    /// Resolves an active project from path keys already normalized by config loading.
    pub fn get_active_project_for_lookup_keys(
        &self,
        lookup_keys: &[String],
    ) -> Option<ProjectConfig> {
        find_project_for_lookup_keys(self.active_project_map()?, lookup_keys).cloned()
    }

    fn active_project_map(&self) -> Option<&HashMap<String, ProjectConfig>> {
        self.projects.as_ref().filter(|projects| !projects.is_empty())
    }
}

fn find_project_for_lookup_keys<'a>(
    projects: &'a HashMap<String, ProjectConfig>,
    lookup_keys: &[String],
) -> Option<&'a ProjectConfig> {
    let (fallback_keys, exact) = lookup_keys
        .iter()
        .enumerate()
        .find_map(|(index, key)| projects.get(key).map(|project| (&lookup_keys[..index], project)))
        .map_or((lookup_keys, None), |(keys, project)| (keys, Some(project)));
    if fallback_keys.is_empty() {
        return exact;
    }

    // Only index the requested aliases. Canonicalize stored paths live rather
    // than retaining either positive or negative filesystem results across calls.
    let mut priority = HashMap::with_capacity(fallback_keys.len());
    for (index, key) in fallback_keys.iter().enumerate() {
        priority.entry(key.as_str()).or_insert(index);
    }
    let mut best = None::<(usize, &str, &ProjectConfig)>;
    for (key, project) in projects {
        let canonical = normalize_for_path_comparison(Path::new(key)).ok();
        let canonical_index = canonical.as_ref().and_then(|path| {
            priority
                .get(normalize_project_lookup_key(&path.to_string_lossy()).as_str())
                .copied()
        });
        let raw_index = priority
            .get(normalize_project_lookup_key(key).as_str())
            .copied();
        if let Some(index) = canonical_index.into_iter().chain(raw_index).min()
            && best.is_none_or(|(best_index, best_key, _)| (index, key.as_str()) < (best_index, best_key))
        {
            // Preserve per-query exact priority and the sorted stored-key tie break.
            best = Some((index, key.as_str(), project));
        }
    }
    best.map(|(_, _, project)| project).or(exact)
}

/// Canonicalize the path and convert it to a string to be used as a key in the
/// projects trust map. On Windows, strips UNC, when possible, to try to ensure
/// that different paths that point to the same location have the same key.
pub(crate) fn normalized_project_lookup_keys(path: &Path) -> Vec<String> {
    let normalized_path = normalize_project_lookup_key(&path.to_string_lossy());
    let normalized_canonical_path = normalize_project_lookup_key(
        &normalize_for_path_comparison(path)
            .unwrap_or_else(|_| path.to_path_buf())
            .to_string_lossy(),
    );
    if normalized_path == normalized_canonical_path {
        vec![normalized_canonical_path]
    } else {
        vec![normalized_canonical_path, normalized_path]
    }
}

/// Preserves path case and drops a Windows verbatim prefix wherever the ordinary
/// spelling names the same location. The canonical key therefore stays in the `C:\...` form users
/// write, and `\\?\` keys persisted by earlier builds still match.
pub(crate) fn normalize_project_lookup_key(key: &str) -> String {
    normalize_for_native_workdir(key)
        .to_string_lossy()
        .into_owned()
}

pub(crate) struct ProjectLookup<'a, T: Clone> {
    exact: Cow<'a, HashMap<String, T>>,
    normalized: OnceLock<BTreeMap<String, String>>,
}

impl<T: Clone> ProjectLookup<'static, T> {
    pub(crate) fn new(exact: HashMap<String, T>) -> Self {
        Self {
            exact: Cow::Owned(exact),
            normalized: OnceLock::new(),
        }
    }
}

impl<'a, T: Clone> ProjectLookup<'a, T> {
    pub(crate) fn get(&self, lookup_key: &str) -> Option<(&str, &T)> {
        if let Some((key, value)) = self.exact.get_key_value(lookup_key) {
            return Some((key.as_str(), value));
        }
        // Exact spelling has priority and needs no filesystem equivalence work.
        // Build the deterministic fallback only when a lookup actually needs it.
        let normalized = self.normalized.get_or_init(|| {
            let mut keys = self.exact.keys().cloned().collect::<Vec<_>>();
            keys.sort();
            let mut normalized = BTreeMap::new();
            for key in keys {
                // Do not case-fold: Windows supports case-sensitive directories.
                if let Ok(canonical) = normalize_for_path_comparison(Path::new(&key)) {
                    normalized
                        .entry(normalize_project_lookup_key(&canonical.to_string_lossy()))
                        .or_insert_with(|| key.clone());
                }
                normalized
                    .entry(normalize_project_lookup_key(&key))
                    .or_insert(key);
            }
            normalized
        });
        let key = normalized.get(lookup_key)?;
        self.exact
            .get_key_value(key)
            .map(|(key, value)| (key.as_str(), value))
    }
}

