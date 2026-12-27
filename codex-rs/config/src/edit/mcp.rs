//! Owns reading the names of the MCP servers in the user file and rendering one server entry.

use std::io::ErrorKind;
use std::path::Path;

use serde::Deserialize;
use serde::de::IntoDeserializer;
use toml_edit::DocumentMut;
use toml_edit::Item as TomlItem;
use toml_edit::Table as TomlTable;
use toml_edit::value;

use crate::CONFIG_TOML_FILE;
use crate::McpServerConfig;
use crate::McpServerEnvVar;
use crate::RawMcpServerConfig;

/// List user-file entries, including overlays that inherit their command.
pub async fn load_global_mcp_server_names(codex_home: &Path) -> std::io::Result<Vec<String>> {
    let mut names = Vec::new();
    for (name, entry) in load_global_mcp_table(codex_home).await? {
        validate_mcp_server(&name, entry)?;
        names.push(name);
    }
    Ok(names)
}

async fn load_global_mcp_table(codex_home: &Path) -> std::io::Result<TomlTable> {
    let mut doc: DocumentMut =
        match tokio::fs::read_to_string(codex_home.join(CONFIG_TOML_FILE)).await {
            Ok(raw) => raw
                .parse()
                .map_err(|err| std::io::Error::new(ErrorKind::InvalidData, err))?,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(TomlTable::new()),
            Err(err) => return Err(err),
        };
    doc.as_table_mut()
        .remove("mcp_servers")
        .map(|section| section.into_table().map_err(|_| invalid_mcp_servers_table()))
        .transpose()
        .map(Option::unwrap_or_default)
}

fn invalid_mcp_servers_table() -> std::io::Error {
    std::io::Error::new(ErrorKind::InvalidData, "mcp_servers must be a table")
}

pub fn serialize_mcp_server(config: &McpServerConfig) -> TomlItem {
    let mut entry = TomlTable::new();
    entry.set_implicit(false);

    entry["command"] = value(config.command.clone());
    if !config.args.is_empty() {
        entry["args"] = array_from_strings(&config.args);
    }
    if let Some(env) = &config.env
        && !env.is_empty()
    {
        entry["env"] = table_from_pairs(env.iter());
    }
    if !config.env_vars.is_empty() {
        entry["env_vars"] = array_from_env_vars(&config.env_vars);
    }
    if let Some(cwd) = &config.cwd {
        entry["cwd"] = value(cwd.as_str());
    }
    if !config.enabled {
        entry["enabled"] = value(false);
    }
    if config.required {
        entry["required"] = value(true);
    }
    if config.supports_parallel_tool_calls {
        entry["supports_parallel_tool_calls"] = value(true);
    }
    if let Some(timeout) = config.startup_timeout_sec {
        entry["startup_timeout_sec"] = value(timeout.as_secs_f64());
    }
    if let Some(timeout) = config.tool_timeout_sec {
        entry["tool_timeout_sec"] = value(timeout.as_secs_f64());
    }
    if let Some(approval_mode) = config.default_tools_approval_mode {
        entry["default_tools_approval_mode"] = value(approval_mode.as_str());
    }
    if let Some(enabled_tools) = &config.enabled_tools {
        entry["enabled_tools"] = array_from_strings(enabled_tools);
    }
    if let Some(disabled_tools) = &config.disabled_tools {
        entry["disabled_tools"] = array_from_strings(disabled_tools);
    }
    if !config.omit_tools_from.is_empty() {
        let mut surfaces = toml_edit::Array::new();
        for surface in &config.omit_tools_from {
            surfaces.push(surface.as_str());
        }
        entry["omit_tools_from"] = TomlItem::Value(surfaces.into());
    }
    if !config.tools.is_empty() {
        let mut tools = TomlTable::new();
        tools.set_implicit(false);
        let mut tool_entries: Vec<_> = config.tools.iter().collect();
        tool_entries.sort_by_key(|(name, _)| *name);
        for (name, tool_config) in tool_entries {
            let mut tool_entry = TomlTable::new();
            tool_entry.set_implicit(false);
            if let Some(approval_mode) = tool_config.approval_mode {
                tool_entry["approval_mode"] = value(approval_mode.as_str());
            }
            tools.insert(name, TomlItem::Table(tool_entry));
        }
        entry.insert("tools", TomlItem::Table(tools));
    }

    TomlItem::Table(entry)
}

fn validate_mcp_server(name: &str, entry: TomlItem) -> std::io::Result<()> {
    validate_mcp_server_entry(entry).ok_or_else(|| {
        // A TOML decoder error can quote credentials. Identify only the entry.
        std::io::Error::new(
            ErrorKind::InvalidData,
            format!("malformed MCP server {name:?}; repair its configuration before retrying"),
        )
    })
}

fn validate_mcp_server_entry(entry: TomlItem) -> Option<()> {
    // Decode the parsed table directly, without printing and reparsing it.
    let raw: RawMcpServerConfig = match entry {
        TomlItem::Table(table) => toml_edit::de::from_document(DocumentMut::from(table)),
        TomlItem::Value(value) if value.is_inline_table() => {
            RawMcpServerConfig::deserialize(value.into_deserializer())
        }
        _ => return None,
    }
    .ok()?;
    if raw.command.is_none() {
        raw.validate_partial().ok()?;
    } else {
        McpServerConfig::try_from(raw).ok()?;
    }
    Some(())
}

fn array_from_strings(values: &[String]) -> TomlItem {
    let mut array = toml_edit::Array::new();
    for value in values {
        array.push(value.clone());
    }
    TomlItem::Value(array.into())
}

fn array_from_env_vars(env_vars: &[McpServerEnvVar]) -> TomlItem {
    let mut array = toml_edit::Array::new();
    for env_var in env_vars {
        match env_var {
            McpServerEnvVar::Name(name) => array.push(name.clone()),
            McpServerEnvVar::Config { name, source } => {
                let mut table = toml_edit::InlineTable::new();
                table.insert("name", name.clone().into());
                if let Some(source) = source {
                    table.insert("source", source.clone().into());
                }
                array.push(table);
            }
        }
    }
    TomlItem::Value(array.into())
}

fn table_from_pairs<'a, I>(pairs: I) -> TomlItem
where
    I: IntoIterator<Item = (&'a String, &'a String)>,
{
    let mut entries: Vec<_> = pairs.into_iter().collect();
    entries.sort_by_key(|(key, _)| *key);
    let mut table = TomlTable::new();
    table.set_implicit(false);
    for (key, value_str) in entries {
        table.insert(key, value(value_str.clone()));
    }
    TomlItem::Table(table)
}
