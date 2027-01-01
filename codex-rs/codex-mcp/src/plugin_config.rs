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

/// The folders of a plugin, named as its hooks know them. `data` is absent where the
/// servers are only listed and never started.
#[derive(Clone, Copy)]
pub struct PluginFolders<'a> {
    pub root: &'a Path,
    pub data: Option<&'a Path>,
}

impl PluginFolders<'_> {
    fn variables(self) -> Vec<(&'static str, String)> {
        let root = self.root.display().to_string();
        let mut variables = vec![("PLUGIN_ROOT", root.clone()), ("CLAUDE_PLUGIN_ROOT", root)];
        if let Some(data) = self.data {
            let data = data.display().to_string();
            variables.extend([("PLUGIN_DATA", data.clone()), ("CLAUDE_PLUGIN_DATA", data)]);
        }
        variables
    }
}

/// Parses camelCase/snake_case wrappers or a bare server map and normalizes each server.
///
/// Invalid individual servers are returned as errors without discarding valid
/// siblings. A malformed top-level document fails the whole parse.
pub fn parse_plugin_mcp_config(
    folders: PluginFolders<'_>,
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
        match normalize_plugin_mcp_server(config_value, folders) {
            Ok(config) => {
                outcome.servers.insert(name, config);
            }
            Err(message) => {
                // A key of a malformed file can be anything, also a credential.
                let is_plain = !name.is_empty()
                    && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'));
                let name = if is_plain { name } else { "<invalid server name>".to_string() };
                outcome.errors.push(PluginMcpServerParseError { name, message });
            }
        }
    }

    Ok(outcome)
}

fn normalize_plugin_mcp_server(
    value: JsonValue,
    folders: PluginFolders<'_>,
) -> Result<McpServerConfig, String> {
    let JsonValue::Object(mut object) = value else {
        return Err("expected an MCP server object".to_string());
    };
    let variables = folders.variables();
    for field in ["command", "args", "env", "cwd"] {
        if let Some(value) = object.get_mut(field) {
            expand_folders(value, &variables);
        }
    }
    if let Some(JsonValue::String(cwd)) = object.get("cwd")
        && !Path::new(cwd).is_absolute()
    {
        object.insert(
            "cwd".to_string(),
            JsonValue::String(folders.root.join(cwd).display().to_string()),
        );
    }

    let mut config = McpServerConfig::from_plugin_json(object)?;
    let env = config.env.get_or_insert_default();
    for (name, folder) in variables {
        env.entry(name.to_string()).or_insert(folder);
    }
    Ok(config)
}

fn expand_folders(value: &mut JsonValue, variables: &[(&str, String)]) {
    match value {
        JsonValue::String(text) => {
            for (name, folder) in variables {
                let reference = format!("${{{name}}}");
                if text.contains(&reference) {
                    *text = text.replace(&reference, folder);
                }
            }
        }
        JsonValue::Array(values) => {
            values.iter_mut().for_each(|value| expand_folders(value, variables));
        }
        JsonValue::Object(fields) => {
            fields.values_mut().for_each(|value| expand_folders(value, variables));
        }
        _ => {}
    }
}
