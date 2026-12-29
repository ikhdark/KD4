//! Owns reading the MCP servers a plugin declares.

use codex_config::McpServerConfig;
use serde_json::Value as JsonValue;
use std::collections::BTreeMap;
use std::path::Path;

/// One plugin MCP server that could not be normalized into runtime configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginMcpServerParseError {
    pub name: String,
    pub message: String,
}

/// Valid servers and per-server errors parsed from one plugin MCP file.
#[derive(Debug, Default, PartialEq)]
pub struct PluginMcpConfigParseOutcome {
    pub servers: BTreeMap<String, McpServerConfig>,
    pub errors: Vec<PluginMcpServerParseError>,
}

fn declares_command(value: &JsonValue) -> bool {
    value.get("command").is_some_and(JsonValue::is_string)
}

fn plugin_mcp_server_map(
    mut servers: BTreeMap<String, JsonValue>,
) -> Result<BTreeMap<String, JsonValue>, serde_json::Error> {
    let is_wrapper_candidate = |key: &str| {
        servers.get(key).is_some_and(|value| value.is_object() && !declares_command(value))
    };
    let wrapper = match (is_wrapper_candidate("mcpServers"), is_wrapper_candidate("mcp_servers")) {
        (true, true) => {
            return Err(<serde_json::Error as serde::de::Error>::custom(
                "plugin MCP config must not contain both mcpServers and mcp_servers wrappers",
            ));
        }
        (true, false) => "mcpServers",
        (false, true) => "mcp_servers",
        (false, false) => return Ok(servers),
    };
    // A sibling command is a bare server declaration, not wrapper metadata.
    // Keep it even if the alias-named bare server has malformed command fields.
    if servers.iter().any(|(key, value)| key != wrapper && declares_command(value)) {
        return Ok(servers);
    }
    let Some(JsonValue::Object(wrapped)) = servers.remove(wrapper) else {
        unreachable!("wrapper was classified as an object");
    };
    Ok(wrapped.into_iter().collect())
}

/// Parses camelCase/snake_case wrappers or a bare server map and normalizes each server.
///
/// Invalid individual servers are returned as errors without discarding valid
/// siblings. A malformed top-level document fails the whole parse.
pub fn parse_plugin_mcp_config(
    plugin_root: &Path,
    contents: &str,
) -> Result<PluginMcpConfigParseOutcome, serde_json::Error> {
    let parsed = serde_json::from_str::<BTreeMap<String, JsonValue>>(contents).map_err(|err| {
        // A top-level type mismatch can quote the entire offending string.
        if err.is_data() {
            <serde_json::Error as serde::de::Error>::custom("expected a plugin MCP config object")
        } else {
            err
        }
    })?;
    let mut outcome = PluginMcpConfigParseOutcome::default();

    for (name, config_value) in plugin_mcp_server_map(parsed)? {
        match normalize_plugin_mcp_server(config_value, plugin_root) {
            Ok(config) => {
                outcome.servers.insert(name, config);
            }
            Err(message) => {
                let name = if crate::rmcp_client::is_valid_mcp_server_name(&name) {
                    name
                } else {
                    "<invalid server name>".to_string()
                };
                outcome.errors.push(PluginMcpServerParseError { name, message });
            }
        }
    }

    Ok(outcome)
}

fn normalize_plugin_mcp_server(
    value: JsonValue,
    plugin_root: &Path,
) -> Result<McpServerConfig, String> {
    let JsonValue::Object(mut object) = value else {
        return Err("expected an MCP server object".to_string());
    };
    if let Some(JsonValue::String(cwd)) = object.get("cwd")
        && !Path::new(cwd).is_absolute()
    {
        object.insert(
            "cwd".to_string(),
            JsonValue::String(plugin_root.join(cwd).display().to_string()),
        );
    }

    McpServerConfig::from_plugin_json(object)
}
