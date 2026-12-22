//! Strict config validation built on top of serde's ignored-field tracking.

use crate::config_toml::AgentsToml;
use crate::config_toml::ConfigToml;
use crate::config_toml::LegacyAgentRoleToml;
use crate::diagnostics::ConfigDiagnosticSource;
use crate::diagnostics::ConfigError;
use crate::diagnostics::config_error_from_toml_for_source;
use crate::diagnostics::config_error_from_typed_toml_path;
use crate::diagnostics::default_range;
use crate::diagnostics::span_for_toml_key_path;
use crate::diagnostics::text_range_from_span;
use crate::types::RawMcpServerConfig;
use codex_features::is_known_feature_key;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::collections::BTreeMap;
use std::path::Path;
use toml::Value as TomlValue;

pub fn config_error_from_ignored_toml_fields<T: DeserializeOwned>(
    path: impl AsRef<Path>,
    contents: &str,
) -> Option<ConfigError> {
    let source = ConfigDiagnosticSource::Path(path.as_ref());
    match toml::from_str::<TomlValue>(contents) {
        Ok(value) => {
            config_error_from_ignored_toml_value_fields_for_source::<T>(source, contents, value)
        }
        Err(err) => Some(config_error_from_toml_for_source(source, contents, err)),
    }
}

pub(crate) fn config_error_from_ignored_config_layer_toml_value_fields_for_source_name(
    source_name: &str,
    contents: &str,
    value: TomlValue,
) -> Option<ConfigError> {
    ignored_fields_in_config_layer(ConfigDiagnosticSource::DisplayName(source_name), contents, value)
}

pub(crate) fn config_error_from_ignored_config_layer_toml_value_fields(
    path: impl AsRef<Path>,
    contents: &str,
    value: TomlValue,
) -> Option<ConfigError> {
    ignored_fields_in_config_layer(ConfigDiagnosticSource::Path(path.as_ref()), contents, value)
}

/// Check the layer before merging. Return its non-MCP settings for policy
/// enforcement; the complete transport is validated after inheritance.
pub fn validate_user_config_fragment(
    mut value: TomlValue,
    path: &Path,
    strict: bool,
) -> Result<ConfigToml, String> {
    if strict {
        let contents = toml::to_string(&value).map_err(|err| err.to_string())?;
        if let Some(error) = config_error_from_ignored_config_layer_toml_value_fields(
            path, &contents, value.clone(),
        ) {
            return Err(error.message);
        }
    }
    if let Some(servers) = value.as_table_mut().and_then(|table| table.remove("mcp_servers")) {
        servers.try_into::<BTreeMap<String, LayerMcpServer>>().map_err(|err| err.to_string())?;
    }
    // Keep plain decoding: RPC writes require absolute paths.
    value.try_into::<ConfigToml>().map_err(|err| err.to_string())
}

/// A fragment can inherit its MCP command from another layer. Validate the
/// raw input here; effective ConfigToml validation still requires a command.
fn ignored_fields_in_config_layer(
    source: ConfigDiagnosticSource<'_>,
    contents: &str,
    mut value: TomlValue,
) -> Option<ConfigError> {
    let mcp_servers = value
        .as_table_mut()
        .and_then(|table| table.remove("mcp_servers"));
    let config_error =
        config_error_from_ignored_toml_value_fields_for_source::<ConfigToml>(source, contents, value);
    if let Some(config_error) = config_error {
        return Some(config_error);
    }
    let mcp_servers = mcp_servers?;
    let mcp_value = TomlValue::Table(toml::map::Map::from_iter([(
        "mcp_servers".to_string(),
        mcp_servers,
    )]));
    config_error_from_ignored_toml_value_fields_for_source::<LayerMcpServers>(
        source, contents, mcp_value,
    )
}

#[derive(Deserialize)]
struct LayerMcpServers {
    #[serde(rename = "mcp_servers")]
    _servers: BTreeMap<String, LayerMcpServer>,
}

struct LayerMcpServer;

impl<'de> Deserialize<'de> for LayerMcpServer {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawMcpServerConfig::deserialize(deserializer)?;
        raw.validate_partial().map_err(serde::de::Error::custom)?;
        Ok(Self)
    }
}

// Ignore only a well-typed retired flag during strict validation. Preserve
// the raw configuration layers, and keep reporting unknown sibling keys.
fn strict_input<T>(mut value: TomlValue) -> TomlValue {
    if std::any::type_name::<T>() == std::any::type_name::<ConfigToml>()
        && let Some(granular) = value
            .get_mut("approval_policy")
            .and_then(|policy| policy.get_mut("granular"))
            .and_then(TomlValue::as_table_mut)
        && granular.get("skill_approval").is_some_and(TomlValue::is_bool)
    {
        granular.remove("skill_approval");
    }
    value
}

fn config_error_from_ignored_toml_value_fields_for_source<T: DeserializeOwned>(
    source: ConfigDiagnosticSource<'_>,
    contents: &str,
    value: TomlValue,
) -> Option<ConfigError> {
    let unknown_feature_path = unknown_feature_toml_value_path(&value);
    let unknown_flattened_path = unknown_flattened_toml_value_path::<T>(&value);
    let mut first_ignored_path = None;
    let mut ignored_callback = |ignored_path: serde_ignored::Path<'_>| {
        record_first_ignored_path(&mut first_ignored_path, &ignored_path, &|_| true);
    };
    let deserializer = serde_ignored::Deserializer::new(strict_input::<T>(value), &mut ignored_callback);
    let result: Result<T, _> = serde_path_to_error::deserialize(deserializer);

    match result {
        Ok(_) => unknown_field_error_from_path(source, contents, first_ignored_path)
            .or_else(|| unknown_field_error_from_path(source, contents, unknown_feature_path))
            .or_else(|| unknown_field_error_from_path(source, contents, unknown_flattened_path)),
        Err(err) => Some(config_error_from_typed_toml_path(source, contents, err)),
    }
}

/// Returns `Err` if a type error prevented a complete ignored-field scan.
pub(crate) fn ignored_config_toml_value_field(
    value: TomlValue,
    matches: impl Fn(&[String]) -> bool,
) -> Result<Option<String>, ()> {
    let flattened_path = unknown_flattened_config_path(&value, &matches);
    let ignored_path =
        first_ignored_toml_value_path::<crate::config_toml::ConfigToml>(value, &matches)?;
    Ok(ignored_path.or(flattened_path).map(|path| path.join(".")))
}

fn first_ignored_toml_value_path<T: DeserializeOwned>(
    value: TomlValue,
    matches: &impl Fn(&[String]) -> bool,
) -> Result<Option<Vec<String>>, ()> {
    let mut first_ignored_path = None;
    let result: Result<T, _> = serde_ignored::deserialize(strict_input::<T>(value), |ignored_path| {
        record_first_ignored_path(&mut first_ignored_path, &ignored_path, matches);
    });
    if result.is_err() {
        return Err(());
    }

    Ok(first_ignored_path)
}

// Serde replays flattened fields outside serde_ignored's wrapper. Validate
// those boundaries separately, using the owning types rather than duplicating
// their fixed field lists. Ordinary config deserialization remains permissive.
fn unknown_flattened_toml_value_path<T>(value: &TomlValue) -> Option<Vec<String>> {
    // The public helper is also used directly with these flattened owner types.
    // Route those through the same validator without adding a Serialize/Schema
    // bound to the existing generic deserialization API.
    let owner = std::any::type_name::<T>();
    if owner == std::any::type_name::<AgentsToml>() {
        return value
            .as_table()
            .and_then(|agents| unknown_legacy_agent_role_field(agents, &[], &|_| true));
    }
    let prefix: &[&str] = if owner == std::any::type_name::<crate::types::AppsConfigToml>() { &["apps"] }
        else if owner == std::any::type_name::<crate::types::AppConfig>() { &["apps", "_strict"] }
        else if owner == std::any::type_name::<crate::types::AppToolsConfig>() { &["apps", "_strict", "tools"] }
        else if owner == std::any::type_name::<crate::types::Tui>() { &["tui"] }
        else { return unknown_flattened_config_path(value, &|_| true); };
    let mut wrapped = value.clone();
    for component in prefix.iter().rev() {
        wrapped = TomlValue::Table(toml::map::Map::from_iter([(component.to_string(), wrapped)]));
    }
    unknown_flattened_config_path(&wrapped, &|_| true)
        .map(|path| path.into_iter().skip(prefix.len()).collect())
}

fn unknown_flattened_config_path(
    value: &TomlValue,
    matches: &impl Fn(&[String]) -> bool,
) -> Option<Vec<String>> {
    if let Some(apps) = value.get("apps").and_then(TomlValue::as_table) {
        for (app_id, app) in apps {
            if app_id == "_default" {
                continue;
            }
            let prefix = ["apps".to_string(), app_id.clone()];
            if let Some(path) = ignored_under::<crate::types::AppConfig>(app, &prefix, matches) {
                return Some(path);
            }
            if let Some(tools) = app.get("tools").and_then(TomlValue::as_table) {
                for (tool_name, tool) in tools {
                    let prefix = [&prefix[..], &["tools".to_string(), tool_name.clone()]].concat();
                    if let Some(path) =
                        ignored_under::<crate::types::AppToolConfig>(tool, &prefix, matches)
                    {
                        return Some(path);
                    }
                }
            }
        }
    }
    if let Some(agents) = value.get("agents").and_then(TomlValue::as_table)
        && let Some(path) = unknown_legacy_agent_role_field(agents, &["agents".to_string()], matches)
    {
        return Some(path);
    }
    if let Some(tui) = value.get("tui").and_then(TomlValue::as_table) {
        // Tui serializes every fixed field, including flattened notifications
        // and optional fields, so this stays aligned with its public contract.
        let known = serde_json::to_value(crate::types::Tui::default()).ok()?;
        let known = known.as_object()?;
        return tui
            .keys()
            .filter(|key| !known.contains_key(*key))
            .map(|key| vec!["tui".to_string(), key.clone()])
            .find(|path| matches(path));
    }
    None
}

fn ignored_under<T: DeserializeOwned>(
    value: &TomlValue,
    prefix: &[String],
    matches: &impl Fn(&[String]) -> bool,
) -> Option<Vec<String>> {
    let qualify = |path: &[String]| [prefix, path].concat();
    first_ignored_toml_value_path::<T>(value.clone(), &|path| matches(&qualify(path)))
        .ok()
        .flatten()
        .map(|path| qualify(&path))
}

fn unknown_legacy_agent_role_field(
    agents: &toml::map::Map<String, TomlValue>,
    prefix: &[String],
    matches: &impl Fn(&[String]) -> bool,
) -> Option<Vec<String>> {
    agents
        .iter()
        // The fixed AgentsToml fields are scalars, not role tables. Their
        // types are validated by the owning deserializer.
        .filter(|(_, role)| role.is_table())
        .find_map(|(name, role)| {
            let prefix = [prefix, std::slice::from_ref(name)].concat();
            ignored_under::<LegacyAgentRoleToml>(role, &prefix, matches)
        })
}

pub(crate) fn unknown_feature_toml_value_field(value: &TomlValue) -> Option<String> {
    unknown_feature_toml_value_path(value).map(|path_segments| path_segments.join("."))
}

fn record_first_ignored_path(
    first: &mut Option<Vec<String>>,
    path: &serde_ignored::Path<'_>,
    matches: &impl Fn(&[String]) -> bool,
) {
    if first.is_none() {
        let segments = ignored_path_segments(path);
        if !segments.is_empty() && matches(&segments) {
            *first = Some(segments);
        }
    }
}

fn unknown_field_error_from_path(
    source: ConfigDiagnosticSource<'_>,
    contents: &str,
    ignored_path: Option<Vec<String>>,
) -> Option<ConfigError> {
    let path_segments = ignored_path?;
    let ignored_path = path_segments.join(".");
    let range = span_for_toml_key_path(contents, &path_segments)
        .map(|span| text_range_from_span(contents, span))
        .unwrap_or_else(default_range);
    Some(
        ConfigError::new(
            source.to_path_buf(),
            range,
            format!("unknown configuration field `{ignored_path}`"),
        )
        .with_source(contents),
    )
}

fn unknown_feature_toml_value_path(value: &TomlValue) -> Option<Vec<String>> {
    let root = value.as_table()?;
    if let Some(path) = first_unknown_feature_path(&["features"], root.get("features")) {
        return Some(path);
    }

    if let Some(profiles) = root.get("profiles").and_then(TomlValue::as_table) {
        for (profile_name, profile) in profiles {
            let prefix = ["profiles", profile_name.as_str(), "features"];
            let features = profile
                .as_table()
                .and_then(|profile| profile.get("features"));
            if let Some(path) = first_unknown_feature_path(&prefix, features) {
                return Some(path);
            }
        }
    }

    None
}

fn first_unknown_feature_path(
    prefix: &[&str],
    features: Option<&TomlValue>,
) -> Option<Vec<String>> {
    let features = features.and_then(TomlValue::as_table)?;
    let feature_key = features
        .keys()
        .map(String::as_str)
        .find(|key| {
            *key != codex_features::MULTI_AGENT_V2_CONFIG_KEY && !is_known_feature_key(key)
        })?;
    let mut path = prefix
        .iter()
        .map(|segment| (*segment).to_string())
        .collect::<Vec<_>>();
    path.push(feature_key.to_string());
    Some(path)
}

fn ignored_path_segments(path: &serde_ignored::Path<'_>) -> Vec<String> {
    let mut segments = Vec::new();
    push_ignored_path_segments(path, &mut segments);
    segments
}

fn push_ignored_path_segments(path: &serde_ignored::Path<'_>, segments: &mut Vec<String>) {
    match path {
        serde_ignored::Path::Root => {}
        serde_ignored::Path::Seq { parent, index } => {
            push_ignored_path_segments(parent, segments);
            segments.push(index.to_string());
        }
        serde_ignored::Path::Map { parent, key } => {
            push_ignored_path_segments(parent, segments);
            segments.push(key.clone());
        }
        serde_ignored::Path::Some { parent } | serde_ignored::Path::NewtypeStruct { parent } => {
            push_ignored_path_segments(parent, segments);
        }
        serde_ignored::Path::NewtypeVariant { parent } => {
            push_ignored_path_segments(parent, segments);
            // serde_ignored omits the variant key. Granular is the only
            // data-bearing approval policy; merged overrides need the full path.
            if segments.as_slice() == ["approval_policy"] {
                segments.push("granular".to_string());
            }
        }
    }
}
