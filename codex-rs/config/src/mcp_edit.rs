use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;

use codex_file_system::acquire_resolved_atomic_write_lock;
use codex_file_system::write_atomically;
use serde::Deserialize;
use serde::de::IntoDeserializer;
use tokio::task;
use toml_edit::DocumentMut;
use toml_edit::InlineTable;
use toml_edit::Item as TomlItem;
use toml_edit::Table as TomlTable;
use toml_edit::TableLike;
use toml_edit::value;

use crate::AppToolApproval;
use crate::CONFIG_TOML_FILE;
use crate::McpServerAuth;
use crate::McpServerConfig;
use crate::McpServerEnvVar;
use crate::McpServerTransportConfig;
use crate::RawMcpServerConfig;
use crate::read_or_create_config_document;

/// Load the standalone servers in the user file. Partial entries are overlays
/// rather than independently runnable servers; the layered loader resolves them.
pub async fn load_global_mcp_servers(
    codex_home: &Path,
) -> std::io::Result<BTreeMap<String, McpServerConfig>> {
    let mut configs = BTreeMap::new();
    for (name, entry) in load_global_mcp_table(codex_home).await? {
        if let DecodedMcpServer::Complete(config) = decode_mcp_server(&name, entry)? {
            configs.insert(name, config);
        }
    }
    Ok(configs)
}

/// List user-file entries, including overlays that inherit their transport.
pub async fn load_global_mcp_server_names(codex_home: &Path) -> std::io::Result<Vec<String>> {
    let mut names = Vec::new();
    for (name, entry) in load_global_mcp_table(codex_home).await? {
        decode_mcp_server(&name, entry)?;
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

pub struct ConfigEditsBuilder {
    codex_home: PathBuf,
    mcp_servers: Option<BTreeMap<String, McpServerConfig>>,
    mcp_servers_to_merge: Option<BTreeMap<String, McpServerConfig>>,
}

impl ConfigEditsBuilder {
    pub fn new(codex_home: &Path) -> Self {
        Self {
            codex_home: codex_home.to_path_buf(),
            mcp_servers: None,
            mcp_servers_to_merge: None,
        }
    }

    /// Merge these entries into the latest on-disk configuration while holding
    /// the config lock. Existing names win so an interactive dependency install
    /// cannot overwrite a concurrent user edit.
    pub fn merge_mcp_servers(mut self, servers: &BTreeMap<String, McpServerConfig>) -> Self {
        self.mcp_servers_to_merge = Some(servers.clone());
        self
    }

    /// Refuses to overwrite or remove an undecodable server entry. Repair it before retrying.
    pub fn replace_mcp_servers(mut self, servers: &BTreeMap<String, McpServerConfig>) -> Self {
        self.mcp_servers = Some(servers.clone());
        self
    }

    pub async fn apply(self) -> std::io::Result<()> {
        self.apply_with_write_status().await.0
    }

    /// The second result reports whether config.toml may have been written.
    /// With success it distinguishes a completed write from a no-op; on error
    /// it is conservative because the atomic writer can fail after publication.
    pub async fn apply_with_write_status(self) -> (std::io::Result<()>, bool) {
        match task::spawn_blocking(move || {
            let mut write_attempted = false;
            let result = self.apply_blocking(&mut write_attempted);
            (result, write_attempted)
        })
        .await
        {
            Ok(outcome) => outcome,
            Err(err) => (
                Err(std::io::Error::other(format!(
                    "config persistence task panicked: {err}"
                ))),
                true,
            ),
        }
    }

    fn apply_blocking(self, write_attempted: &mut bool) -> std::io::Result<()> {
        fs::create_dir_all(&self.codex_home)?;
        let config_path = self.codex_home.join(CONFIG_TOML_FILE);
        let (write_paths, _lock) = acquire_resolved_atomic_write_lock(&config_path)?;
        let mut doc = read_or_create_config_document(write_paths.read_path.as_deref())?;
        let mut mutated = false;
        if let Some(servers) = self.mcp_servers.as_ref() {
            mutated |= replace_mcp_servers(&mut doc, servers)?;
        }
        if let Some(servers) = self.mcp_servers_to_merge.as_ref() {
            mutated |= merge_mcp_servers(&mut doc, servers, self.mcp_servers.is_none())?;
        }
        if !mutated {
            return Ok(());
        }
        let contents = doc.to_string();
        *write_attempted = true;
        write_atomically(&write_paths.write_path, &contents)
    }
}

fn mcp_servers_table(doc: &DocumentMut) -> std::io::Result<Option<&dyn TableLike>> {
    doc.get("mcp_servers")
        .map(|section| section.as_table_like().ok_or_else(invalid_mcp_servers_table))
        .transpose()
}

fn invalid_mcp_servers_table() -> std::io::Error {
    std::io::Error::new(ErrorKind::InvalidData, "mcp_servers must be a table")
}

fn merge_mcp_servers(
    doc: &mut DocumentMut,
    servers: &BTreeMap<String, McpServerConfig>,
    validate_existing: bool,
) -> std::io::Result<bool> {
    let current = mcp_servers_table(doc)?;
    // Even an empty merge rejects malformed existing entries. Read only this
    // section, never round-trip the rest of the document while holding the lock.
    if validate_existing && let Some(table) = current {
        for (name, entry) in table.iter() {
            decode_mcp_server(name, entry.clone())?;
        }
    }

    let mut additions = Vec::new();
    for (name, config) in servers {
        if current.is_some_and(|table| table.contains_key(name)) {
            continue;
        }
        let entry = serialize_mcp_server(config);
        validate_complete_mcp_server(name, &entry)?;
        additions.push((name, entry));
    }
    if additions.is_empty() {
        return Ok(false);
    }
    let table = mcp_servers_table_for_write(doc);
    for (name, entry) in additions {
        table.insert(name, entry);
    }
    Ok(true)
}

/// Whole-table replacement can remove entries as well as update them. Refuse
/// before either operation if it would discard a configuration we cannot decode.
pub fn validate_mcp_replacement(doc: &DocumentMut) -> std::io::Result<()> {
    if let Some(table) = mcp_servers_table(doc)? {
        for (name, entry) in table.iter() {
            decode_mcp_server(name, entry.clone())?;
        }
    }
    Ok(())
}

/// Replace the MCP server map, preserving untouched syntax, unknown fields and
/// explicit defaults. Return whether the document changed. Reject malformed
/// existing entries and invalid replacements before making any document edits.
pub fn replace_mcp_servers(
    doc: &mut DocumentMut,
    servers: &BTreeMap<String, McpServerConfig>,
) -> std::io::Result<bool> {
    let mut changes = Vec::new();
    let existing = mcp_servers_table(doc)?;
    if let Some(table) = existing {
        for (name, entry) in table.iter() {
            let previous = decode_mcp_server(name, entry.clone())?;
            match servers.get(name) {
                Some(config) => {
                    let edited = edit_mcp_server(config, entry, previous)
                        .map_err(|()| invalid_edited_mcp_server(name))?;
                    if let Some(edited) = edited {
                        validate_complete_mcp_server(name, &edited)?;
                        changes.push((name.to_owned(), Some(edited)));
                    }
                }
                None => changes.push((name.to_owned(), None)),
            }
        }
    }
    if servers.is_empty() {
        return Ok(doc.as_table_mut().remove("mcp_servers").is_some());
    }

    for (name, config) in servers {
        if !existing.is_some_and(|table| table.contains_key(name)) {
            let entry = serialize_mcp_server(config);
            validate_complete_mcp_server(name, &entry)?;
            changes.push((name.clone(), Some(entry)));
        }
    }
    if changes.is_empty() {
        return Ok(false);
    }

    let table = mcp_servers_table_for_write(doc);
    for (name, replacement) in changes {
        match replacement {
            Some(entry) => {
                if let Some(existing) = table.get_mut(&name) {
                    *existing = entry;
                } else {
                    table.insert(&name, entry);
                }
            }
            None => {
                table.remove(&name);
            }
        }
    }
    Ok(true)
}

/// The callers preflight the section's shape before requesting mutable access.
fn mcp_servers_table_for_write(doc: &mut DocumentMut) -> &mut dyn TableLike {
    let item = &mut doc["mcp_servers"];
    if item.is_none() {
        let mut table = TomlTable::new();
        table.set_implicit(true);
        *item = TomlItem::Table(table);
    }
    item.as_table_like_mut().expect("preflighted MCP server table")
}

fn serialize_mcp_server_table(config: &McpServerConfig) -> TomlTable {
    let mut entry = TomlTable::new();
    entry.set_implicit(false);

    match &config.transport {
        McpServerTransportConfig::Stdio {
            command,
            args,
            env,
            env_vars,
            cwd,
        } => {
            entry["command"] = value(command.clone());
            if !args.is_empty() {
                entry["args"] = array_from_strings(args);
            }
            if let Some(env) = env
                && !env.is_empty()
            {
                entry["env"] = table_from_pairs(env.iter());
            }
            if !env_vars.is_empty() {
                entry["env_vars"] = array_from_env_vars(env_vars);
            }
            if let Some(cwd) = cwd {
                entry["cwd"] = value(cwd.as_str());
            }
        }
        McpServerTransportConfig::StreamableHttp {
            url,
            bearer_token_env_var,
            http_headers,
            env_http_headers,
        } => {
            entry["url"] = value(url.clone());
            if let Some(env_var) = bearer_token_env_var {
                entry["bearer_token_env_var"] = value(env_var.clone());
            }
            if let Some(headers) = http_headers
                && !headers.is_empty()
            {
                entry["http_headers"] = table_from_pairs(headers.iter());
            }
            if let Some(headers) = env_http_headers
                && !headers.is_empty()
            {
                entry["env_http_headers"] = table_from_pairs(headers.iter());
            }
        }
    }

    if matches!(&config.auth, McpServerAuth::ChatGpt) {
        entry["auth"] = value("chatgpt");
    }
    if !config.enabled {
        entry["enabled"] = value(false);
    }
    if !config.is_local_environment() {
        entry["environment_id"] = value(config.environment_id.clone());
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
        entry["default_tools_approval_mode"] = value(match approval_mode {
            AppToolApproval::Auto => "auto",
            AppToolApproval::Prompt => "prompt",
            AppToolApproval::Writes => "writes",
            AppToolApproval::Approve => "approve",
        });
    }
    if let Some(enabled_tools) = &config.enabled_tools {
        entry["enabled_tools"] = array_from_strings(enabled_tools);
    }
    if let Some(disabled_tools) = &config.disabled_tools {
        entry["disabled_tools"] = array_from_strings(disabled_tools);
    }
    // An explicit empty list suppresses OAuth scope discovery; it is not unset.
    if let Some(scopes) = &config.scopes {
        entry["scopes"] = array_from_strings(scopes);
    }
    if let Some(oauth) = &config.oauth {
        let mut oauth_table = TomlTable::new();
        oauth_table.set_implicit(false);
        if let Some(client_id) = &oauth.client_id {
            oauth_table["client_id"] = value(client_id.clone());
        }
        entry["oauth"] = TomlItem::Table(oauth_table);
    }
    if let Some(resource) = &config.oauth_resource {
        entry["oauth_resource"] = value(resource.clone());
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
                tool_entry["approval_mode"] = value(match approval_mode {
                    AppToolApproval::Auto => "auto",
                    AppToolApproval::Prompt => "prompt",
                    AppToolApproval::Writes => "writes",
                    AppToolApproval::Approve => "approve",
                });
            }
            tools.insert(name, TomlItem::Table(tool_entry));
        }
        entry.insert("tools", TomlItem::Table(tools));
    }

    entry
}

pub fn serialize_mcp_server(config: &McpServerConfig) -> TomlItem {
    TomlItem::Table(serialize_mcp_server_table(config))
}

pub fn serialize_mcp_server_inline(config: &McpServerConfig) -> InlineTable {
    serialize_mcp_server_table(config).into_inline_table()
}

// Used only for comparing semantic fields during an edit, never as a new layer.
fn complete_mcp_server_table(config: &McpServerConfig) -> TomlTable {
    let mut table = serialize_mcp_server_table(config);
    if matches!(&config.transport, McpServerTransportConfig::StreamableHttp { .. }) {
        table["auth"] = value(match config.auth {
            McpServerAuth::OAuth => "oauth",
            McpServerAuth::ChatGpt => "chatgpt",
        });
    }
    table["enabled"] = value(config.enabled);
    table["required"] = value(config.required);
    table["environment_id"] = value(config.environment_id.clone());
    table["supports_parallel_tool_calls"] = value(config.supports_parallel_tool_calls);
    match &config.transport {
        McpServerTransportConfig::Stdio { args, env, env_vars, .. } => {
            table["args"] = array_from_strings(args);
            table["env_vars"] = array_from_env_vars(env_vars);
            if let Some(env) = env {
                table["env"] = table_from_pairs(env.iter());
            }
        }
        McpServerTransportConfig::StreamableHttp { http_headers, env_http_headers, .. } => {
            if let Some(headers) = http_headers {
                table["http_headers"] = table_from_pairs(headers.iter());
            }
            if let Some(headers) = env_http_headers {
                table["env_http_headers"] = table_from_pairs(headers.iter());
            }
        }
    }
    table
}

enum DecodedMcpServer {
    Complete(McpServerConfig),
    Partial(RawMcpServerConfig),
}

fn decode_mcp_server(name: &str, entry: TomlItem) -> std::io::Result<DecodedMcpServer> {
    decode_mcp_server_entry(entry).ok_or_else(|| {
        // A TOML decoder error can quote credentials. Identify only the entry.
        std::io::Error::new(
            ErrorKind::InvalidData,
            format!("malformed MCP server {name:?}; repair its configuration before retrying"),
        )
    })
}

fn decode_mcp_server_entry(entry: TomlItem) -> Option<DecodedMcpServer> {
    // Decode the parsed table directly, without printing and reparsing it.
    let raw: RawMcpServerConfig = match entry {
        TomlItem::Table(table) => toml_edit::de::from_document(DocumentMut::from(table)),
        TomlItem::Value(value) if value.is_inline_table() => {
            RawMcpServerConfig::deserialize(value.into_deserializer())
        }
        _ => return None,
    }
    .ok()?;
    if raw.command.is_none() && raw.url.is_none() {
        raw.validate_partial().ok()?;
        Some(DecodedMcpServer::Partial(raw))
    } else {
        raw.try_into().ok().map(DecodedMcpServer::Complete)
    }
}

fn invalid_edited_mcp_server(name: &str) -> std::io::Error {
    std::io::Error::new(
        ErrorKind::InvalidData,
        format!("replacement for MCP server {name:?} is not a valid complete server"),
    )
}

fn validate_complete_mcp_server(name: &str, entry: &TomlItem) -> std::io::Result<()> {
    if matches!(
        decode_mcp_server_entry(entry.clone()),
        Some(DecodedMcpServer::Complete(_))
    ) {
        Ok(())
    } else {
        Err(invalid_edited_mcp_server(name))
    }
}

/// Preserve absent versus explicit fields in an existing configuration layer.
/// Only fields whose typed values changed are rewritten; unknown fields and
/// explicit defaults on untouched fields remain in the original document.
pub fn serialize_mcp_server_for_edit(config: &McpServerConfig, existing: Option<&TomlItem>) -> TomlItem {
    let Some(existing) = existing else {
        return serialize_mcp_server(config);
    };
    // Preserve undecodable entries for legacy callers of this infallible helper.
    // The replacement API also checks the desired entry and reports errors.
    let edited = decode_mcp_server_entry(existing.clone())
        .and_then(|previous| edit_mcp_server(config, existing, previous).ok().flatten())
        .filter(|entry| {
            matches!(
                decode_mcp_server_entry(entry.clone()),
                Some(DecodedMcpServer::Complete(_))
            )
        });
    edited.unwrap_or_else(|| existing.clone())
}

fn edit_mcp_server(
    config: &McpServerConfig,
    existing: &TomlItem,
    previous: DecodedMcpServer,
) -> Result<Option<TomlItem>, ()> {
    // Clear the same incompatible keys from the semantic baseline and the
    // emitted overlay. The old partial entry has already been validated on its
    // own; it does not have to be valid under the newly requested transport.
    macro_rules! clear_transport_fields {
        ($raw:ident, $($field:ident),+ $(,)?) => {{
            $($raw.$field = None;)+
            &[$(stringify!($field)),+]
        }};
    }

    let mut edited = None;
    let (previous, inherited_transport_key) = match previous {
        DecodedMcpServer::Complete(previous) if previous == *config => return Ok(None),
        DecodedMcpServer::Complete(previous) => (previous, None),
        DecodedMcpServer::Partial(mut raw) => {
            let (key, incompatible): (&str, &[&str]) = match &config.transport {
                McpServerTransportConfig::Stdio { command, .. } => {
                    raw.command = Some(command.clone());
                    (
                        "command",
                        clear_transport_fields!(
                            raw,
                            bearer_token_env_var,
                            http_headers,
                            env_http_headers,
                            oauth,
                            oauth_resource,
                            auth,
                        ),
                    )
                }
                McpServerTransportConfig::StreamableHttp { url, .. } => {
                    raw.url = Some(url.clone());
                    ("url", clear_transport_fields!(raw, args, env, env_vars, cwd))
                }
            };
            let mut item = existing.clone();
            let table = item.as_table_like_mut().ok_or(())?;
            for key in incompatible {
                table.remove(key);
            }
            edited = Some(item);
            (McpServerConfig::try_from(raw).map_err(|_| ())?, Some(key))
        }
    };
    let before = complete_mcp_server_table(&previous);
    let mut after = complete_mcp_server_table(config);
    if matches!(&previous.transport, McpServerTransportConfig::Stdio { .. })
        && config.auth == McpServerAuth::OAuth
    {
        // Changing transport does not request an explicit default auth field.
        // HTTP-to-stdio still removes the old HTTP-only key.
        after.remove("auth");
    }
    let keys = before
        .iter()
        .chain(after.iter())
        .map(|(key, _)| key)
        .collect::<std::collections::BTreeSet<_>>();
    for key in keys {
        if Some(key) != inherited_transport_key && same_mcp_field(before.get(key), after.get(key)) {
            continue;
        }
        let item = edited.get_or_insert_with(|| existing.clone());
        let inline = item.is_inline_table();
        let table = item.as_table_like_mut().ok_or(())?;
        if key == "startup_timeout_sec" {
            table.remove("startup_timeout_ms");
        }
        edit_mcp_field(table, inline, key, before.get(key), after.get(key))?;
    }
    Ok(edited)
}

fn same_mcp_field(before: Option<&TomlItem>, after: Option<&TomlItem>) -> bool {
    match (before, after) {
        (Some(before), Some(after)) => match (before.as_table_like(), after.as_table_like()) {
            (Some(before), Some(after)) => {
                before.len() == after.len()
                    && before
                        .iter()
                        .all(|(key, value)| same_mcp_field(Some(value), after.get(key)))
            }
            (None, None) => before.to_string() == after.to_string(),
            _ => false,
        },
        (None, None) => true,
        _ => false,
    }
}

fn edit_mcp_field(
    table: &mut dyn TableLike,
    inline: bool,
    key: &str,
    before: Option<&TomlItem>,
    after: Option<&TomlItem>,
) -> Result<(), ()> {
    let Some(after) = after else {
        table.remove(key);
        return Ok(());
    };
    let Some(existing) = table.get_mut(key) else {
        table.insert(key, after.clone());
        return Ok(());
    };

    let existing_inline = existing.is_inline_table();
    if let Some(previous) = before.and_then(TomlItem::as_table_like)
        && let Some(next) = after.as_table_like()
        && let Some(children) = existing.as_table_like_mut()
    {
        // Edit recognized child settings without replacing unknown children
        // or decorations on the existing table (notably the OAuth table).
        let keys = previous
            .iter()
            .chain(next.iter())
            .map(|(key, _)| key)
            .collect::<std::collections::BTreeSet<_>>();
        for key in keys {
            let previous = previous.get(key);
            let next = next.get(key);
            if !same_mcp_field(previous, next) {
                edit_mcp_field(children, existing_inline, key, previous, next)?;
            }
        }
        if children.is_empty() {
            // An empty dotted/implicit table otherwise vanishes when printed.
            // Some(empty) is a real value, not an absent setting.
            if let Some(table) = existing.as_table_mut() {
                table.set_dotted(false);
                table.set_implicit(false);
            } else if let Some(table) = existing.as_inline_table_mut() {
                table.set_dotted(false);
            }
        }
        return Ok(());
    }

    let mut replacement = after.clone();
    if inline {
        replacement = TomlItem::Value(replacement.into_value().map_err(|_| ())?);
    }
    if let (Some(previous), Some(next)) = (existing.as_value(), replacement.as_value_mut()) {
        next.decor_mut().clone_from(previous.decor());
    }
    *existing = replacement;
    Ok(())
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
