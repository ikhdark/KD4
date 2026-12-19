//! Resolution, replay serialization and validation of multi-agent settings.

use codex_config::config_toml::ConfigToml;
use codex_features::MULTI_AGENT_DEFAULT_WAIT_TIMEOUT_MS;
use codex_features::MULTI_AGENT_MAX_WAIT_TIMEOUT_MS;
use codex_features::MULTI_AGENT_MIN_WAIT_TIMEOUT_MS;
use codex_features::MULTI_AGENT_V2_DEFAULT_MAX_CONCURRENT_THREADS_PER_SESSION;
use codex_features::MULTI_AGENT_V2_MIN_CONCURRENT_THREADS_PER_SESSION;
use serde::Serialize;

// Agent execution guidance is composed here. Shared base policy is owned by
// codex_protocol::models::BASE_INSTRUCTIONS_DEFAULT; tool contracts live in
// codex-rs/tools/src/builtin_specs/multi_agents_spec.rs, and dispatch,
// authorization and delivery in core's multi_agents_v2 handlers.
use super::agent_execution_guidance::ROOT as DEFAULT_MULTI_AGENT_V2_ROOT_AGENT_USAGE_HINT_TEXT;
use super::agent_execution_guidance::SHARED as DEFAULT_MULTI_AGENT_V2_SHARED_USAGE_HINT_TEXT;
use super::agent_execution_guidance::WORKER as DEFAULT_MULTI_AGENT_V2_SUBAGENT_USAGE_HINT_TEXT;

const DEFAULT_MULTI_AGENT_V2_TOOL_NAMESPACE: &str = "agents";
fn default_multi_agent_v2_usage_hint_text(usage_hint_text: &str) -> String {
    format!("{usage_hint_text}\n{DEFAULT_MULTI_AGENT_V2_SHARED_USAGE_HINT_TEXT}")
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
            .min(tokio::sync::Semaphore::MAX_PERMITS)
    }

    pub(super) fn validate(&self) -> std::io::Result<()> {
        if self.max_concurrent_threads_per_session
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
            self.min_wait_timeout_ms,
        )?;
        validate_multi_agent_v2_wait_timeout(
            "features.multi_agent_v2.max_wait_timeout_ms",
            self.max_wait_timeout_ms,
        )?;
        validate_multi_agent_v2_wait_timeout(
            "features.multi_agent_v2.default_wait_timeout_ms",
            self.default_wait_timeout_ms,
        )?;
        if self.min_wait_timeout_ms > self.max_wait_timeout_ms {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "features.multi_agent_v2.min_wait_timeout_ms must be at most features.multi_agent_v2.max_wait_timeout_ms",
            ));
        }
        if self.default_wait_timeout_ms < self.min_wait_timeout_ms {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "features.multi_agent_v2.default_wait_timeout_ms must be at least features.multi_agent_v2.min_wait_timeout_ms",
            ));
        }
        if self.default_wait_timeout_ms > self.max_wait_timeout_ms {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "features.multi_agent_v2.default_wait_timeout_ms must be at most features.multi_agent_v2.max_wait_timeout_ms",
            ));
        }
        validate_multi_agent_v2_tool_namespace(self.tool_namespace.as_deref())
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

pub(super) fn resolve_multi_agent_v2_config(config_toml: &ConfigToml) -> MultiAgentV2Config {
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
