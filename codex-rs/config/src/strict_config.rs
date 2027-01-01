//! Strict config validation built on top of serde's ignored-field tracking.

use crate::config_toml::ConfigToml;
use crate::diagnostics::ConfigDiagnosticSource;
use crate::diagnostics::ConfigError;
use crate::diagnostics::config_error_from_typed_toml_path;
use crate::diagnostics::default_range;
use crate::diagnostics::span_for_toml_key_path;
use crate::diagnostics::text_range_from_span;
use crate::types::RawMcpServerConfig;
use crate::unknown_settings::remove_ignored_top_level;
use codex_features::feature_for_key;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::collections::BTreeMap;
use std::path::Path;
use toml::Value as TomlValue;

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
    remove_ignored_top_level(&mut value);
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

// The desktop app writes `skill_approval` among the granular approval switches.
// KD4 has no such approval: ignore a well-typed value here and keep reporting
// other unknown keys.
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
    let unknown_feature_path = unknown_feature_paths(&value).into_iter().next();
    let unknown_flattened_path = unknown_flattened_config_paths(&value).into_iter().next();
    let mut first_ignored_path = None;
    let mut ignored_callback = |ignored_path: serde_ignored::Path<'_>| {
        if first_ignored_path.is_none() {
            first_ignored_path = Some(ignored_path_segments(&ignored_path)).filter(|path| !path.is_empty());
        }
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
    let flattened = unknown_flattened_config_paths(&value);
    let ignored = ignored_toml_value_paths::<ConfigToml>(value)?;
    Ok(ignored
        .into_iter()
        .chain(flattened)
        .find(|path| matches(path))
        .map(|path| path.join(".")))
}

/// Every setting below the top level that decoding ignores. A part with a wrong
/// type names none of its settings; loading reports that error itself.
pub(crate) fn ignored_nested_settings(mut value: TomlValue) -> Vec<Vec<String>> {
    let mut ignored = unknown_feature_paths(&value);
    ignored.extend(unknown_flattened_config_paths(&value));
    // An MCP server refuses unknown settings by itself, and a layer may leave out its command.
    if let Some(table) = value.as_table_mut() {
        table.remove("mcp_servers");
    }
    ignored.extend(ignored_toml_value_paths::<ConfigToml>(value).unwrap_or_default());
    ignored
}

fn ignored_toml_value_paths<T: DeserializeOwned>(value: TomlValue) -> Result<Vec<Vec<String>>, ()> {
    let mut ignored = Vec::new();
    let result: Result<T, _> = serde_ignored::deserialize(strict_input::<T>(value), |path| {
        ignored.push(ignored_path_segments(&path));
    });
    if result.is_err() {
        return Err(());
    }
    ignored.retain(|path| !path.is_empty());
    Ok(ignored)
}

// Serde replays flattened fields outside serde_ignored's wrapper. Validate
// those boundaries separately, using the owning types rather than duplicating
// their fixed field lists. Ordinary config deserialization remains permissive.
fn unknown_flattened_config_paths(value: &TomlValue) -> Vec<Vec<String>> {
    let mut unknown = Vec::new();
    for (app_id, app) in value.get("apps").and_then(TomlValue::as_table).into_iter().flatten() {
        if app_id == "_default" {
            continue;
        }
        let prefix = ["apps".to_string(), app_id.clone()];
        unknown.extend(ignored_under::<crate::types::AppConfig>(app, &prefix));
        for (tool_name, tool) in app.get("tools").and_then(TomlValue::as_table).into_iter().flatten() {
            let prefix = [&prefix[..], &["tools".to_string(), tool_name.clone()]].concat();
            unknown.extend(ignored_under::<crate::types::AppToolConfig>(tool, &prefix));
        }
    }
    unknown
}

fn ignored_under<T: DeserializeOwned>(value: &TomlValue, prefix: &[String]) -> Vec<Vec<String>> {
    ignored_toml_value_paths::<T>(value.clone())
        .unwrap_or_default()
        .into_iter()
        .map(|path| [prefix, &path].concat())
        .collect()
}

pub(crate) fn unknown_feature_toml_value_field(value: &TomlValue) -> Option<String> {
    unknown_feature_paths(value).into_iter().next().map(|path_segments| path_segments.join("."))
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

fn unknown_feature_paths(value: &TomlValue) -> Vec<Vec<String>> {
    value
        .get("features")
        .and_then(TomlValue::as_table)
        .into_iter()
        .flat_map(toml::map::Map::keys)
        .filter(|key| {
            key.as_str() != codex_features::MULTI_AGENT_V2_CONFIG_KEY && feature_for_key(key).is_none()
        })
        .map(|key| vec!["features".to_string(), key.clone()])
        .collect()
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
