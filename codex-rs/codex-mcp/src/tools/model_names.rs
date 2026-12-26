//! Owns model-visible names for MCP tools.

use std::collections::HashMap;
use std::collections::HashSet;

use codex_protocol::ToolName;
use codex_utils_string::sha1_hex;
use tracing::warn;

use super::ToolInfo;

/// Separator included in the model-visible tool name budget.
const MCP_TOOL_NAME_DELIMITER: &str = "__";

const LEGACY_MCP_TOOL_NAME_PREFIX: &str = "mcp__";

/// Returns MCP tools with model-visible names normalized.
///
/// Raw MCP server/tool names are kept on each [`ToolInfo`] for protocol calls, while
/// `callable_namespace` / `callable_name` are sanitized and, when necessary, hashed so
/// every model-visible name is unique and <= 64 bytes. Servers whose
/// incompatible definitions are quarantined are returned alongside the tools.
///
/// When `prefix_mcp_tool_names` is true, the historical `mcp__` namespace
/// prefix is added without restoring the old trailing `__` namespace suffix.
pub(crate) fn normalize_tools_for_model_with_prefix<I>(
    tools: I,
    prefix_mcp_tool_names: bool,
) -> (Vec<ToolInfo>, HashSet<String>)
where
    I: IntoIterator<Item = ToolInfo>,
{
    let mut raw = std::collections::BTreeMap::<String, Option<ToolInfo>>::new();
    let mut partial_servers = HashSet::new();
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
                    partial_servers.insert(tool.server_name);
                    entry.insert(None);
                }
            }
        }
    }
    let mut candidates = Vec::new();
    for (raw_tool_identity, tool) in raw {
        let Some(mut tool) = tool else {
            warn!(target: super::LOG_TARGET, identity = ?raw_tool_identity, "quarantining conflicting MCP tool definitions");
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
            partial_servers.insert(tool.server_name.clone());
            warn!(target: super::LOG_TARGET, name = %tool.canonical_tool_name(), "quarantining ambiguous MCP callable name");
        }
        valid
    });
    (candidates, partial_servers)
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
