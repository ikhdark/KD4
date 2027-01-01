//! MCP server configuration types.

use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

use codex_utils_path_uri::ApiPathString;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::de::Error as SerdeError;

use crate::RequirementSource;

/// When a tool call needs the user's approval. `writes` asks like `prompt`, for every call: what a
/// tool says about its own effects is no reason to leave the question out.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AppToolApproval {
    #[default]
    Auto,
    /// Older configurations also name it `writes`, which always asked before every call too.
    #[serde(alias = "writes")]
    Prompt,
    Approve,
}

impl AppToolApproval {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Prompt => "prompt",
            Self::Approve => "approve",
        }
    }
}

/// A configured MCP server was disabled by config requirements from this source.
///
/// `Display` is the text for status output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerDisabledReason(pub RequirementSource);

impl fmt::Display for McpServerDisabledReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "requirements ({})", self.0)
    }
}

/// Per-tool approval settings for a single MCP server tool.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct McpServerToolConfig {
    /// Approval mode for this tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_mode: Option<AppToolApproval>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
pub enum McpServerEnvVar {
    Name(String),
    Config {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
}

impl McpServerEnvVar {
    pub fn name(&self) -> &str {
        match self {
            McpServerEnvVar::Name(name) => name,
            McpServerEnvVar::Config { name, .. } => name,
        }
    }

    pub fn source(&self) -> Option<&str> {
        match self {
            McpServerEnvVar::Name(_) => None,
            McpServerEnvVar::Config { source, .. } => source.as_deref(),
        }
    }

    pub fn validate_source(&self) -> Result<(), String> {
        match self.source() {
            None | Some("local") => Ok(()),
            Some(_) => Err("unsupported MCP env_vars source; only `local` is supported".to_string()),
        }
    }
}

impl From<String> for McpServerEnvVar {
    fn from(value: String) -> Self {
        Self::Name(value)
    }
}

impl From<&str> for McpServerEnvVar {
    fn from(value: &str) -> Self {
        Self::Name(value.to_string())
    }
}

impl AsRef<str> for McpServerEnvVar {
    fn as_ref(&self) -> &str {
        self.name()
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum McpToolSurface {
    CodeMode,
    Deferred,
}

impl McpToolSurface {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CodeMode => "code_mode",
            Self::Deferred => "deferred",
        }
    }
}
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct McpServerConfig {
    /// Command to launch the subprocess.
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<HashMap<String, String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_vars: Vec<McpServerEnvVar>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<ApiPathString>,

    /// When `false`, Codex skips initializing this MCP server.
    #[serde(default = "default_enabled")]
    pub enabled: bool,

    /// When `true`, `codex exec` exits with an error if this MCP server fails to initialize.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub required: bool,

    /// When `true`, every tool from this server is advertised as safe for parallel tool calls.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_parallel_tool_calls: bool,

    /// Reason this server was disabled after applying requirements.
    #[serde(skip)]
    pub disabled_reason: Option<McpServerDisabledReason>,

    /// Startup timeout in seconds for constructing and initializing the MCP server.
    #[serde(
        default,
        with = "option_duration_secs",
        skip_serializing_if = "Option::is_none"
    )]
    pub startup_timeout_sec: Option<Duration>,

    /// Timeout for initial tool discovery and MCP calls initiated via this server.
    #[serde(default, with = "option_duration_secs")]
    pub tool_timeout_sec: Option<Duration>,

    /// Approval mode for tools in this server unless a tool override exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_tools_approval_mode: Option<AppToolApproval>,

    /// Explicit allow-list of tools exposed from this server. When set, only these tools will be registered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled_tools: Option<Vec<String>>,

    /// Explicit deny-list of tools. These tools will be removed after applying `enabled_tools`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_tools: Option<Vec<String>>,

    /// Surfaces excluded by the server, independent of tool allow/deny lists.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omit_tools_from: Vec<McpToolSurface>,
    /// Per-tool approval settings keyed by tool name.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub tools: HashMap<String, McpServerToolConfig>,
}

/// Raw MCP config shape used for deserialization and supported-field JSON
/// Schema generation.
///
/// Individual config layers may inherit the subprocess command from another
/// layer, so only the effective config requires `command`.
///
/// Keep `TryFrom<RawMcpServerConfig> for McpServerConfig` exhaustively
/// destructuring this struct so new TOML fields cannot be added here without
/// updating the validation/mapping logic that produces [`McpServerConfig`].
#[derive(Deserialize, Clone, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RawMcpServerConfig {
    /// Other clients write the transport. Only `stdio` runs here, so it is checked and not kept.
    #[serde(default, rename = "type")]
    #[schemars(skip)]
    pub transport: Option<String>,
    pub command: Option<String>,
    #[serde(default)]
    pub args: Option<Vec<String>>,
    #[serde(default)]
    pub env: Option<HashMap<String, String>>,
    #[serde(default)]
    pub env_vars: Option<Vec<McpServerEnvVar>>,
    #[serde(default)]
    pub cwd: Option<ApiPathString>,
    #[serde(default)]
    #[schemars(range(min = 0))]
    pub startup_timeout_sec: Option<f64>,
    /// The spelling of other clients. `startup_timeout_sec` wins.
    #[serde(default)]
    #[schemars(skip)]
    pub startup_timeout_ms: Option<u64>,
    #[serde(default, with = "option_duration_secs")]
    #[schemars(with = "Option<f64>", range(min = 0))]
    pub tool_timeout_sec: Option<Duration>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub required: Option<bool>,
    #[serde(default)]
    pub supports_parallel_tool_calls: Option<bool>,
    #[serde(default)]
    pub default_tools_approval_mode: Option<AppToolApproval>,
    #[serde(default)]
    pub enabled_tools: Option<Vec<String>>,
    #[serde(default)]
    pub disabled_tools: Option<Vec<String>>,
    #[serde(default)]
    pub omit_tools_from: Option<Vec<McpToolSurface>>,
    #[serde(default)]
    pub tools: Option<HashMap<String, McpServerToolConfig>>,
}

impl RawMcpServerConfig {
    /// Validate settings whose meaning does not require an inherited command.
    pub(crate) fn validate_partial(&self) -> Result<(), String> {
        if let Some(sec) = self.startup_timeout_sec {
            Duration::try_from_secs_f64(sec).map_err(|err| err.to_string())?;
        }
        self.validate_transport()?;
        self.validate_env_var_sources()
    }

    fn validate_transport(&self) -> Result<(), String> {
        match self.transport.as_deref() {
            None | Some("stdio") => Ok(()),
            Some(_) => Err("unsupported `type` of MCP server; only `stdio` servers run here".to_string()),
        }
    }

    fn validate_env_var_sources(&self) -> Result<(), String> {
        if let Some(env_vars) = &self.env_vars {
            for env_var in env_vars {
                env_var.validate_source()?;
            }
        }
        Ok(())
    }
}

impl McpServerConfig {
    /// Parse a plugin definition for displayable diagnostics. Serde errors may
    /// quote values, map keys or unknown field names, including credentials.
    /// Only identify the schema field, never a nested path or input value.
    pub fn from_plugin_json(
        object: serde_json::Map<String, serde_json::Value>,
    ) -> Result<Self, String> {
        let raw = serde_path_to_error::deserialize::<_, RawMcpServerConfig>(
            serde_json::Value::Object(object),
        )
        .map_err(|error| {
            let field = match error.path().iter().next() {
                Some(serde_path_to_error::Segment::Map { key }) => key.as_str(),
                _ => "",
            };
            match field {
                "command" => "`command` must be a string",
                "args" => "`args` must be an array of strings",
                "env" => "`env` must map names to strings",
                "env_vars" => "`env_vars` must be an array of names or name/source objects",
                "cwd" => "`cwd` must be a valid path string",
                "type" => "`type` must be a string",
                "startup_timeout_sec" => "`startup_timeout_sec` must be a number",
                "startup_timeout_ms" => "`startup_timeout_ms` must be a whole number",
                "tool_timeout_sec" => "`tool_timeout_sec` must be a nonnegative duration",
                "enabled" => "`enabled` must be a boolean",
                "required" => "`required` must be a boolean",
                "supports_parallel_tool_calls" => "`supports_parallel_tool_calls` must be a boolean",
                "default_tools_approval_mode" => "invalid `default_tools_approval_mode`",
                "enabled_tools" => "`enabled_tools` must be an array of strings",
                "disabled_tools" => "`disabled_tools` must be an array of strings",
                "omit_tools_from" => "`omit_tools_from` must be an array of supported tool surfaces",
                "tools" => "invalid `tools` configuration",
                // Name the common fields of other clients and transports. An
                // arbitrary unknown key must not appear in a warning.
                "url" | "http_headers" | "env_http_headers"
                | "auth" | "bearer_token" | "bearer_token_env_var" => {
                    return format!("unsupported `{field}` in stdio MCP server configuration");
                }
                _ => "unsupported field in stdio MCP server configuration",
            }
            .to_string()
        })?;
        // Semantic checks below also return value-free diagnostics.
        raw.try_into()
    }
}

impl TryFrom<RawMcpServerConfig> for McpServerConfig {
    type Error = String;

    fn try_from(raw: RawMcpServerConfig) -> Result<Self, Self::Error> {
        raw.validate_transport()?;
        raw.validate_env_var_sources()?;
        let RawMcpServerConfig {
            transport: _,
            command,
            args,
            env,
            env_vars,
            cwd,
            startup_timeout_sec,
            startup_timeout_ms,
            tool_timeout_sec,
            enabled,
            required,
            supports_parallel_tool_calls,
            default_tools_approval_mode,
            enabled_tools,
            disabled_tools,
            omit_tools_from,
            tools,
        } = raw;

        let startup_timeout_sec = startup_timeout_sec
            .map(Duration::try_from_secs_f64)
            .transpose()
            .map_err(|err| format!("invalid `startup_timeout_sec`: {err}"))?
            .or(startup_timeout_ms.map(Duration::from_millis));

        let command = command.ok_or_else(|| "MCP server requires `command`".to_string())?;
        let env_vars = env_vars.unwrap_or_default();

        Ok(Self {
            command,
            args: args.unwrap_or_default(),
            env,
            env_vars,
            cwd,
            startup_timeout_sec,
            tool_timeout_sec,
            enabled: enabled.unwrap_or_else(default_enabled),
            required: required.unwrap_or_default(),
            supports_parallel_tool_calls: supports_parallel_tool_calls.unwrap_or_default(),
            disabled_reason: None,
            default_tools_approval_mode,
            enabled_tools,
            disabled_tools,
            omit_tools_from: omit_tools_from.unwrap_or_default(),
            tools: tools.unwrap_or_default(),
        })
    }
}

impl<'de> Deserialize<'de> for McpServerConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        RawMcpServerConfig::deserialize(deserializer)?
            .try_into()
            .map_err(SerdeError::custom)
    }
}

const fn default_enabled() -> bool {
    true
}

mod option_duration_secs {
    use serde::Deserialize;
    use serde::Deserializer;
    use serde::Serializer;
    use std::time::Duration;

    pub fn serialize<S>(value: &Option<Duration>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match value {
            Some(duration) => serializer.serialize_some(&duration.as_secs_f64()),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<Duration>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let secs = Option::<f64>::deserialize(deserializer)?;
        secs.map(|secs| Duration::try_from_secs_f64(secs).map_err(serde::de::Error::custom))
            .transpose()
    }
}
