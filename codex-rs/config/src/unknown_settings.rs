//! Owns the settings this build does not know: which are ignored, which still refuse a load, and the nearest known name.

use std::sync::LazyLock;

use serde_json::Value as JsonValue;
use toml::Value as TomlValue;

use crate::CONFIG_TOML_FILE;
use crate::ConfigLayerEntry;
use crate::ConfigLayerSource;
use crate::ConfigLayerStack;
use crate::format_config_layer_source;
use crate::strict_config::ignored_nested_settings;

const UNKNOWN_SETTINGS: &str = "Settings that this build does not know, which have no effect";

/// Settings of other Codex versions that only concern comfort, output or the model. No other name
/// says by itself that it is harmless, so a file with one is refused, unless it is a misspelling
/// of a known harmless setting.
const HARMLESS_ELSEWHERE: &[&str] = &[
    "check_for_update_on_startup", "compact_prompt", "commit_attribution", "file_opener", "log_dir",
    "model_auto_compact_token_limit", "model_catalog_json", "model_context_window", "notice",
    "notify", "plan_mode_reasoning_effort", "project_doc_fallback_filenames", "review_model",
    "suppress_unstable_features_warning", "tool_output_token_limit", "tui",
];

/// Parts of names, in this or another version, whose settings restrict what may run or where data
/// goes. A misspelling of one could permit more than the user asked for, so the load is refused.
const RESTRICTIVE_NAME_PARTS: &[&str] = &[
    "access", "admin", "allow", "analytic", "approv", "auth", "block", "confirm", "cred", "deny",
    "disable", "elevat", "enable", "encrypt", "escalat", "exec", "forbid", "forced", "guard",
    "hook", "isolat", "managed", "network", "perm", "polic", "prevent", "privacy", "profile",
    "prohibit", "provider", "read_only", "readonly", "redact", "remote", "requir", "restrict",
    "rule", "safe", "sandbox", "search", "secret", "secur", "shell", "telemetry", "trust", "url",
    "web", "workspace", "writ",
];
/// Known settings of that kind whose own name does not say so.
const RESTRICTIVE_SETTINGS: &[&str] = &["config_version", "mcp_servers", "project_root_markers", "projects"];

static SCHEMA: LazyLock<JsonValue> =
    LazyLock::new(|| serde_json::to_value(crate::schema::config_schema()).unwrap_or_default());

impl ConfigLayerStack {
    /// Names the unknown settings of `-c`. Only for a stack without request overrides, which
    /// share the layer: a client is free to send settings of another version.
    pub fn unknown_command_line_settings_warning(&self) -> Option<String> {
        self.layers_high_to_low()
            .into_iter()
            .find(|layer| matches!(layer.name, ConfigLayerSource::SessionFlags))
            .and_then(unknown_settings_warning)
    }
}

/// Removes the unknown top-level settings that are safe to ignore, which decoding would refuse.
pub fn remove_ignored_top_level(config: &mut TomlValue) {
    if let Some(table) = config.as_table_mut() {
        table.retain(|name, _| known_top_level(name) || !may_be_ignored(name));
    }
}

pub(crate) fn unknown_top_level_setting(config: &TomlValue) -> Option<&str> {
    config.as_table()?.keys().map(String::as_str).find(|name| !known_top_level(name))
}

/// Every setting in `config` that has no effect in this build, as key paths. Settings that refuse
/// the load are not among them, and a layer with a wrong type only reports its other names.
pub fn ignored_settings(config: &TomlValue) -> Vec<Vec<String>> {
    let Some(table) = config.as_table().filter(|table| !table.is_empty()) else {
        return Vec::new();
    };
    let mut known = config.clone();
    remove_ignored_top_level(&mut known);
    // The desktop app keeps its own settings under `windows`.
    if let Some(table) = known.as_table_mut() {
        table.remove("windows");
    }
    let mut ignored = table
        .keys()
        .filter(|name| !known_top_level(name) && may_be_ignored(name))
        .map(|name| vec![name.clone()])
        .collect::<Vec<_>>();
    ignored.extend(ignored_nested_settings(known));
    ignored
}

/// The warning for a layer that belongs to the user or a project. Feature names are left out: each
/// session names them with their origin.
pub(crate) fn unknown_settings_warning(layer: &ConfigLayerEntry) -> Option<String> {
    if layer.is_disabled() {
        return None;
    }
    let names = ignored_settings(&layer.config)
        .iter()
        .filter(|path| path[0] != "features" || path.len() != 2)
        .map(|path| describe_unknown_setting(path))
        .collect::<Vec<_>>();
    if names.is_empty() {
        return None;
    }
    let source = match &layer.name {
        ConfigLayerSource::SessionFlags => "the command line".to_string(),
        source => format_config_layer_source(source, CONFIG_TOML_FILE),
    };
    Some(format!("{UNKNOWN_SETTINGS}, in {source}: {}.", names.join(", ")))
}

pub fn describe_unknown_setting(path: &[String]) -> String {
    let name = path.join(".");
    match path.split_last().and_then(|(last, parent)| nearest(last, &known_names(parent))) {
        Some(known) => format!("`{name}` (did you mean `{known}`?)"),
        None => format!("`{name}`"),
    }
}

fn known_top_level(name: &str) -> bool {
    // The schema leaves out `permissions`, which decoding accepts and then refuses by itself.
    name == "permissions" || SCHEMA["properties"].get(name).is_some()
}

fn may_be_ignored(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    if HARMLESS_ELSEWHERE.contains(&name.as_str()) {
        return true;
    }
    !RESTRICTIVE_NAME_PARTS.iter().any(|part| name.contains(part))
        && nearest(&name, &known_names(&[])).is_some_and(|known| {
            !RESTRICTIVE_SETTINGS.contains(&known.as_str())
                && !RESTRICTIVE_NAME_PARTS.iter().any(|part| known.contains(part))
        })
}

/// The names that the schema allows in the table at `path`.
fn known_names(path: &[String]) -> Vec<String> {
    let mut nodes = alternatives(&SCHEMA);
    for segment in path {
        nodes = nodes
            .iter()
            .filter_map(|node| {
                node["properties"]
                    .get(segment.as_str())
                    .or_else(|| node.get("additionalProperties"))
                    .or_else(|| node.get("items"))
            })
            .flat_map(alternatives)
            .collect();
    }
    nodes
        .iter()
        .filter_map(|node| node["properties"].as_object())
        .flat_map(|properties| properties.keys().cloned())
        .collect()
}

/// The schema node itself, or the nodes it refers to.
fn alternatives(node: &'static JsonValue) -> Vec<&'static JsonValue> {
    if let Some(name) = node["$ref"].as_str().and_then(|target| target.strip_prefix("#/definitions/")) {
        return alternatives(&SCHEMA["definitions"][name]);
    }
    let nested = ["allOf", "anyOf", "oneOf"]
        .iter()
        .filter_map(|kind| node[*kind].as_array())
        .flatten()
        .flat_map(alternatives)
        .collect::<Vec<_>>();
    if nested.is_empty() { vec![node] } else { nested }
}

fn nearest(name: &str, known: &[String]) -> Option<String> {
    let limit = (name.len() / 4).clamp(1, 3);
    known
        .iter()
        .map(|candidate| (edit_distance(name, candidate), candidate))
        .filter(|(distance, _)| *distance <= limit)
        .min()
        .map(|(_, candidate)| candidate.clone())
}

/// Two neighbouring letters in the wrong order count as one mistake.
fn edit_distance(left: &str, right: &str) -> usize {
    let (left, right) = (left.chars().collect::<Vec<_>>(), right.chars().collect::<Vec<_>>());
    let mut before = vec![0; right.len() + 1];
    let mut previous = (0..=right.len()).collect::<Vec<_>>();
    for row in 0..left.len() {
        let mut current = vec![row + 1; right.len() + 1];
        for column in 0..right.len() {
            let substitution = previous[column] + usize::from(left[row] != right[column]);
            let mut distance = substitution.min(previous[column + 1] + 1).min(current[column] + 1);
            if row > 0 && column > 0 && left[row] == right[column - 1] && left[row - 1] == right[column] {
                distance = distance.min(before[column - 1] + 1);
            }
            current[column + 1] = distance;
        }
        before = std::mem::replace(&mut previous, current);
    }
    previous[right.len()]
}
