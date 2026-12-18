//! MCP tool metadata, filtering, schema shaping, and name normalization.
//!
//! Raw MCP tool identities must be preserved for protocol calls, while
//! model-visible tool names must be sanitized, deduplicated, and kept within API
//! limits. This module owns that translation as well as the shared [`ToolInfo`]
//! type and helpers that adjust tool schemas before exposing them to the model.

use std::collections::HashMap;
use std::collections::HashSet;

use codex_config::McpServerConfig;
use codex_protocol::ToolName;
use codex_utils_string::sha1_hex;
use rmcp::model::Tool;
use serde::Serialize;
use serde_json::Value as JsonValue;
use tracing::warn;

/// Separator shared by model-name budgeting and legacy hook names.
pub const MCP_TOOL_NAME_DELIMITER: &str = "__";
/// Historical wire prefix retained for MCP hooks and prefixed model names.
pub const LEGACY_MCP_TOOL_NAME_PREFIX: &str = "mcp__";

const MCP_UI_META_KEY: &str = "ui";
const MCP_UI_VISIBILITY_META_KEY: &str = "visibility";
const MCP_UI_MODEL_VISIBILITY: &str = "model";

pub fn qualified_mcp_tool_name_prefix(server_name: &str) -> String {
    sanitize_responses_api_tool_name(&format!(
        "{LEGACY_MCP_TOOL_NAME_PREFIX}{server_name}{MCP_TOOL_NAME_DELIMITER}"
    ))
}

/// The Responses API requires tool names to match `^[a-zA-Z0-9_-]+$`.
/// MCP server/tool names are user-controlled, so sanitize the fully-qualified
/// name we expose to the model by replacing any disallowed character with `_`.
pub(crate) fn sanitize_responses_api_tool_name(name: &str) -> String {
    let mut sanitized = String::with_capacity(name.len());
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
            sanitized.push(c);
        } else {
            sanitized.push('_');
        }
    }

    if sanitized.is_empty() {
        "_".to_string()
    } else {
        sanitized
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ToolInfo {
    /// Raw MCP server name used for routing the tool call.
    pub server_name: String,
    /// Whether calls routed to this server may run in parallel.
    #[serde(default)]
    pub supports_parallel_tool_calls: bool,
    /// Model-visible tool name used in Responses API tool declarations.
    #[serde(rename = "tool_name")]
    pub callable_name: String,
    /// Model-visible namespace used for deferred tool loading.
    #[serde(rename = "tool_namespace")]
    pub callable_namespace: String,
    /// Model-visible namespace description.
    #[serde(default)]
    pub namespace_description: Option<String>,
    /// Raw MCP tool definition; `tool.name` is sent back to the MCP server.
    pub tool: Tool,
    #[serde(default)]
    pub plugin_display_names: Vec<String>,
}

impl ToolInfo {
    pub fn canonical_tool_name(&self) -> ToolName {
        ToolName::namespaced(self.callable_namespace.clone(), self.callable_name.clone())
    }
}

/// Returns whether a tool may be included in model-facing tool declarations.
///
/// Tools without visibility metadata remain visible.
/// Tools with visibility metadata are hidden unless they explicitly include `model`.
///
/// <https://github.com/modelcontextprotocol/ext-apps/blob/main/specification/2026-01-26/apps.mdx#resource-discovery>
pub fn tool_is_model_visible(tool: &ToolInfo) -> bool {
    let Some(visibility) = tool
        .tool
        .meta
        .as_deref()
        .and_then(|meta| meta.get(MCP_UI_META_KEY))
        .and_then(JsonValue::as_object)
        .and_then(|ui| ui.get(MCP_UI_VISIBILITY_META_KEY))
        .and_then(JsonValue::as_array)
    else {
        return true;
    };

    visibility
        .iter()
        .any(|target| target.as_str() == Some(MCP_UI_MODEL_VISIBILITY))
}

/// A tool is allowed to be used if both are true:
/// 1. enabled is None (no allowlist is set) or the tool is explicitly enabled.
/// 2. The tool is not explicitly disabled.
#[derive(Default, Clone)]
pub(crate) struct ToolFilter {
    pub(crate) enabled: Option<HashSet<String>>,
    pub(crate) disabled: HashSet<String>,
}

impl ToolFilter {
    pub(crate) fn from_config(cfg: &McpServerConfig) -> Self {
        let enabled = cfg
            .enabled_tools
            .as_ref()
            .map(|tools| tools.iter().cloned().collect::<HashSet<_>>());
        let disabled = cfg
            .disabled_tools
            .as_ref()
            .map(|tools| tools.iter().cloned().collect::<HashSet<_>>())
            .unwrap_or_default();

        Self { enabled, disabled }
    }

    pub(crate) fn allows(&self, tool_name: &str) -> bool {
        if let Some(enabled) = &self.enabled
            && !enabled.contains(tool_name)
        {
            return false;
        }

        !self.disabled.contains(tool_name)
    }
}

pub(crate) fn filter_tools(tools: Vec<ToolInfo>, filter: &ToolFilter) -> Vec<ToolInfo> {
    tools
        .into_iter()
        .filter(|tool| filter.allows(&tool.tool.name))
        .collect()
}

/// Returns MCP tools with model-visible names normalized.
///
/// Raw MCP server/tool names are kept on each [`ToolInfo`] for protocol calls, while
/// `callable_namespace` / `callable_name` are sanitized and, when necessary, hashed so
/// every model-visible name is unique and <= 64 bytes.
///
/// When `prefix_mcp_tool_names` is true, the historical `mcp__` namespace
/// prefix is added without restoring the old trailing `__` namespace suffix.
pub(crate) fn normalize_tools_for_model_with_prefix<I>(
    tools: I,
    prefix_mcp_tool_names: bool,
) -> Vec<ToolInfo>
where
    I: IntoIterator<Item = ToolInfo>,
{
    let mut raw = std::collections::BTreeMap::<String, Option<ToolInfo>>::new();
    for tool in tools {
        // Keep the retained stdio hash domain stable for existing callables.
        let identity = format!(
            "{}\0{}\0\0{}\0{}",
            tool.server_name,
            tool.callable_namespace,
            tool.callable_name,
            tool.tool.name
        );
        match raw.entry(identity) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(Some(tool));
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                if entry
                    .get()
                    .as_ref()
                    .is_some_and(|previous| previous != &tool)
                {
                    entry.insert(None);
                }
            }
        }
    }
    let mut candidates = Vec::new();
    for (raw_tool_identity, tool) in raw {
        let Some(mut tool) = tool else {
            warn!(identity = ?raw_tool_identity, "quarantining conflicting MCP tool definitions");
            continue;
        };
        let raw_namespace_identity = format!(
            "{}\0{}\0",
            tool.server_name,
            tool.callable_namespace
        );
        let sanitized_namespace = legacy_callable_identifier(&tool.callable_namespace);
        let mut namespace =
            callable_namespace_with_prefix(&sanitized_namespace, prefix_mcp_tool_names);
        // Hash lossy identities even in singleton catalogs. Adding another
        // server must never change an existing callable name.
        if sanitized_namespace != tool.callable_namespace
            || tool.callable_namespace != tool.server_name
        {
            namespace = append_namespace_hash_suffix(&namespace, &raw_namespace_identity);
        }
        let mut name = legacy_callable_identifier(&tool.callable_name);
        if name != tool.callable_name || tool.callable_name != tool.tool.name {
            name = append_hash_suffix(&name, &raw_tool_identity);
        }
        if namespace.len() + name.len() + MCP_TOOL_NAME_DELIMITER.len() > MAX_TOOL_NAME_LENGTH {
            (namespace, name) = fit_callable_parts_with_hash(
                &namespace,
                &name,
                &raw_tool_identity,
                MCP_TOOL_NAME_DELIMITER.len(),
            );
        }
        tool.callable_namespace = namespace;
        tool.callable_name = name;
        candidates.push(tool);
    }
    // A native identifier can deliberately equal a generated alias. Quarantine
    // the ambiguous identity instead of redirecting old code or reallocating it.
    let mut counts = HashMap::<ToolName, usize>::new();
    for tool in &candidates {
        *counts.entry(tool.canonical_tool_name()).or_default() += 1;
    }
    candidates.retain(|tool| {
        let valid = counts[&tool.canonical_tool_name()] == 1;
        if !valid {
            warn!(name = %tool.canonical_tool_name(), "quarantining ambiguous MCP callable name");
        }
        valid
    });
    candidates
}

// Keep existing durable dispatch names and JS aliases stable. The raw
// identity is hashed separately whenever this stricter projection is lossy.
fn legacy_callable_identifier(name: &str) -> String {
    if name.is_empty() {
        return "_".into();
    }
    name.chars().map(|ch| {
        if ch.is_ascii_alphanumeric() || ch == '_' { ch } else { '_' }
    }).collect()
}

const MAX_TOOL_NAME_LENGTH: usize = 64;
const CALLABLE_NAME_HASH_LEN: usize = 12;
fn callable_namespace_with_prefix(namespace: &str, prefix_mcp_tool_names: bool) -> String {
    if !prefix_mcp_tool_names || namespace.starts_with(LEGACY_MCP_TOOL_NAME_PREFIX) {
        namespace.to_string()
    } else {
        format!("{LEGACY_MCP_TOOL_NAME_PREFIX}{namespace}")
    }
}

fn callable_name_hash_suffix(raw_identity: &str) -> String {
    let hash = sha1_hex(raw_identity.as_bytes());
    format!("_{}", &hash[..CALLABLE_NAME_HASH_LEN])
}

fn append_hash_suffix(value: &str, raw_identity: &str) -> String {
    format!("{value}{}", callable_name_hash_suffix(raw_identity))
}

fn append_namespace_hash_suffix(namespace: &str, raw_identity: &str) -> String {
    if let Some(namespace) = namespace.strip_suffix(MCP_TOOL_NAME_DELIMITER) {
        format!(
            "{}{}{}",
            namespace,
            callable_name_hash_suffix(raw_identity),
            MCP_TOOL_NAME_DELIMITER
        )
    } else {
        append_hash_suffix(namespace, raw_identity)
    }
}

fn truncate_name(value: &str, max_len: usize) -> String {
    value.chars().take(max_len).collect()
}

fn fit_callable_parts_with_hash(
    namespace: &str,
    tool_name: &str,
    raw_identity: &str,
    reserved_len: usize,
) -> (String, String) {
    let suffix = callable_name_hash_suffix(raw_identity);
    let max_tool_len = MAX_TOOL_NAME_LENGTH.saturating_sub(namespace.len() + reserved_len);
    if max_tool_len >= suffix.len() {
        let prefix_len = max_tool_len - suffix.len();
        return (
            namespace.to_string(),
            format!("{}{}", truncate_name(tool_name, prefix_len), suffix),
        );
    }

    let max_namespace_len = MAX_TOOL_NAME_LENGTH.saturating_sub(suffix.len() + reserved_len);
    (truncate_name(namespace, max_namespace_len), suffix)
}
